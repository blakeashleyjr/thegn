#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
version="$(cd "$root" && python3 -c 'import pathlib, tomllib; print(tomllib.loads(pathlib.Path("Cargo.toml").read_text())["workspace"]["package"]["version"])')"
image="thegn-server:$version"
container="thegn-server-smoke-$$"
seal_sentinel="smoke-seal-sentinel-$$"
token_sentinel="smoke-token-sentinel-$$"
failure_container="thegn-server-failure-$$"
second_container="thegn-server-second-$$"
fresh_container="thegn-server-fresh-volume-$$"
owned_container="thegn-server-owned-volume-$$"
seed_container="thegn-server-seed-$$"
data="$(mktemp -d)"
fresh_data="$(mktemp -d)"
owned_data="$(mktemp -d)"
seed_data="$(mktemp -d)"
logs="$(mktemp)"
seed="$(mktemp)"
image_loaded=false

cleanup() {
  podman rm -f "$container" "$failure_container" "$second_container" \
    "$fresh_container" "$owned_container" "$seed_container" >/dev/null 2>&1 || true
  if [ "$image_loaded" = true ]; then
    podman run --rm --userns=keep-id:uid=1000,gid=1000 --user 1000:1000 \
      --entrypoint /bin/sh --mount "type=bind,src=$data,dst=/data" "$image" \
      -c 'chmod 0777 /data; for path in /data/* /data/.[!.]* /data/..?*; do [ -e "$path" ] || [ -L "$path" ] || continue; rm -rf -- "$path"; done'
  fi
  # The fixtures are changed to container ownership, which only the user
  # namespace can remove.
  podman unshare rm -rf -- "$fresh_data" >/dev/null 2>&1 || true
  podman unshare rm -rf -- "$owned_data" >/dev/null 2>&1 || true
  podman unshare rm -rf -- "$seed_data" >/dev/null 2>&1 || true
  rm -rf -- "$data" "$fresh_data" "$owned_data" "$seed_data" "$logs" "$seed"
}
trap cleanup EXIT

cd "$root"
nix build .#thegn-server-image
podman load --input ./result
image_loaded=true

# A TTY in the VM must be able to run the TUI and mosh. The locale and terminfo
# paths come from the image environment, so nothing is set here.
podman run --rm --userns=keep-id:uid=1000,gid=1000 --user 1000:1000 \
  --entrypoint /bin/sh "$image" -c '
  set -eu
  [ "$LANG" = C.UTF-8 ]
  [ -f "$LOCALE_ARCHIVE" ]
  [ -f /etc/thegn/fly-server.toml ]
  mosh-server --version >/dev/null
  infocmp xterm-ghostty >/dev/null
  infocmp xterm-256color >/dev/null
  thegn --version >/dev/null
  sqlite3 --version >/dev/null
  ps -o pid= -p 1 >/dev/null
' || {
    echo "server image is missing interactive tooling (mosh, terminfo, locale, procps, sqlite)" >&2
    exit 1
  }

# The entrypoint selects /data as a non-default state root, and thegn refuses
# such a layout unless its three roots carry the same instance marker. Seed them
# so that this run reaches the secret check. The fresh and owned volumes below
# stay unmarked: whether a new volume starts is a separate question.
for instance_root in thegn .config/thegn .thegn; do
  mkdir -p "$data/$instance_root"
  echo "stable 00000000-0000-4000-8000-000000004634" >"$data/$instance_root/instance"
done
printf '[secrets]\nkey_source = "env:THEGN_SEAL_KEY"\n' >"$data/.config/thegn/config.toml"

podman run --detach --name "$container" \
  --userns=keep-id:uid=1000,gid=1000 --env THEGN_INSTANCE=stable \
  --env "THEGN_SEAL_KEY=$seal_sentinel" --env "SPRITES_TOKEN=$token_sentinel" \
  --mount "type=bind,src=$data,dst=/data" "$image" --bind 127.0.0.1:0 >/dev/null

wait_ready() {
  target="$1"
  timeout_message="$2"
  previous="${3:-0}"
  for _ in $(seq 1 30); do
    podman logs "$target" >"$logs" 2>&1 || true
    count="$(grep -c 'thegn control backend listening on' "$logs" || true)"
    if [ "$count" -gt "$previous" ]; then return 0; fi
    state="$(podman inspect --format '{{.State.Status}}' "$target")"
    if [ "$state" != running ]; then
      cat "$logs" >&2
      echo "server image exited before printing its endpoint" >&2
      exit 1
    fi
    sleep 1
  done
  cat "$logs" >&2
  echo "$timeout_message" >&2
  exit 1
}

wait_ready "$container" "server image did not print its endpoint before the timeout"
if grep -Eqi 'thegn://|pairing (url|credential)|pair-url' "$logs"; then
  echo "server image printed a startup pairing credential" >&2
  exit 1
fi

# podman gives an exec session the container's own environment, which a pane
# never gets. Every uid-1000 session therefore starts with the secrets blanked.
no_secrets=(--env THEGN_SEAL_KEY= --env SPRITES_TOKEN=)

podman exec --user 1000:1000 "${no_secrets[@]}" "$container" /bin/sh -c '
  set -eu
  [ "$(stat -c %a /data)" = 700 ]
  [ "$(stat -c %u /data)" = 1000 ]
  found=false
  for status in /proc/[0-9]*/status; do
    pid="${status#/proc/}"
    pid="${pid%/status}"
    command="$(tr "\\000" " " <"/proc/$pid/cmdline" 2>/dev/null || true)"
    case "$command" in
      *"thegn serve"*"--bind 127.0.0.1:0"*)
        name="" uid="" state_home="" runtime_dir="" bridge="" wrapper=""
        while read -r key value _; do
          case "$key" in
            Name:) name="$value" ;;
            Uid:) uid="$value" ;;
          esac
        done <"$status"
        # tini carries the same text in its arguments. The Nix wrapper leaves
        # the real binary named .thegn-wrapped.
        case "$name" in
          thegn | .thegn-wrapped) ;;
          *) continue ;;
        esac
        [ "$uid" = 1000 ]
        environment="$(tr "\\000" "\\n" <"/proc/$pid/environ")"
        while IFS="=" read -r key value; do
          case "$key" in
            XDG_STATE_HOME) state_home="$value" ;;
            XDG_RUNTIME_DIR) runtime_dir="$value" ;;
            THEGN_BRIDGE_BINARY) bridge="$value" ;;
            THEGN_ADMIN_WRAPPER) wrapper="$value" ;;
          esac
        done <<ENVIRONMENT
$environment
ENVIRONMENT
        [ "$state_home" = /data ]
        [ "$bridge" = /bin/thegn-musl ]
        [ "$runtime_dir" = /run/user/1000 ]
        [ "$wrapper" = /bin/thegn-admin ]
        [ "$(stat -c %a "$runtime_dir")" = 700 ]
        [ "$(stat -c %u "$runtime_dir")" = 1000 ]
        found=true
        ;;
    esac
  done
  [ "$found" = true ]
  [ -x /bin/thegn ]
  [ -x /bin/thegn-musl ]
  [ -x /bin/thegn-admin ]
  set -- /run/user/1000/thegn/*/daemon.sock
  [ "$#" = 1 ] && [ -S "$1" ]
  [ "$(stat -c %u "$1")" = 1000 ]
  /bin/thegn-musl --version >/dev/null
'

# Panes share the server's uid, so nothing that uid can read may show the
# container's secrets. The probe gets the sentinels on stdin to keep them out
# of its argv and environment.
printf '%s\n' "$seal_sentinel" "$token_sentinel" |
  podman exec --interactive --user 1000:1000 "${no_secrets[@]}" "$container" /bin/sh -c '
  set -eu
  read -r seal
  read -r token
  server=false
  for environ in /proc/[0-9]*/environ; do
    environment="$(tr "\\000" "\\n" <"$environ" 2>/dev/null || true)"
    case "$environment" in
      *"$seal"* | *"$token"*)
        echo "secret visible in $environ" >&2
        exit 1
        ;;
      *THEGN_ENV_HANDOFF_FD=*) server=true ;;
    esac
  done
  # Prove the scan read the server and did not pass on unreadable files.
  [ "$server" = true ]
' || {
    echo "a uid-1000 process can read the server secrets from /proc" >&2
    exit 1
  }

# Admin commands enter as root, where the wrapper can still hide the secrets. As
# uid 1000 it works without them and refuses to run with them.
podman exec --user 1000:1000 "${no_secrets[@]}" "$container" \
  thegn-admin session list --json >/dev/null || {
    echo "thegn-admin did not work as uid 1000 without secrets" >&2; exit 1
  }
if podman exec --user 1000:1000 "$container" thegn-admin session list >/dev/null 2>&1; then
  echo "thegn-admin accepted an exposed secret as uid 1000" >&2
  exit 1
fi
podman exec "$container" thegn-admin session list --json >/dev/null || {
  echo "thegn-admin session list did not reach the serve daemon" >&2; exit 1
}
if podman exec "$container" thegn-admin info 2>&1 | grep -q 'no daemon?'; then
  echo "thegn-admin info did not reach the serve daemon" >&2
  exit 1
fi
count="$(podman exec "$container" /bin/sh -c '
  count=0
  for status in /proc/[0-9]*/status; do
    pid="${status#/proc/}"
    pid="${pid%/status}"
    name=""
    while read -r key value _; do
      [ "$key" = Name: ] && name="$value"
    done <"$status"
    case "$name" in thegn | .thegn-wrapped) ;; *) continue ;; esac
    command="$(tr "\\000" " " <"/proc/$pid/cmdline" 2>/dev/null || true)"
    case "$command" in
      *"thegn serve "*|*"thegn daemon "*) count=$((count + 1)) ;;
    esac
  done
  echo "$count"
')"
[ "$count" = 1 ] || {
  echo "admin command started another thegn daemon" >&2; exit 1
}

# Run the runbook's own backup block against the live server while another
# connection keeps committing. A pinned reader keeps every new row in the WAL,
# so a copy of the main file alone misses them. Every commit adds one row to
# both tables, so a copy that is not one snapshot has unequal counts.
backup_block="$(awk '
  /<!-- server-backup:begin/ { inside = 1; next }
  /<!-- server-backup:end/ { exit }
  inside && /^```/ { fenced = !fenced; next }
  inside && fenced { print }
' docs/nix-packages.md)"
[ -n "$backup_block" ] || {
  echo "docs/nix-packages.md has no server-backup block" >&2
  exit 1
}
server_sql() {
  podman exec --user 1000:1000 "$container" sqlite3 -cmd '.timeout 5000' "$@"
}
live_db=/data/thegn/thegn.db
podman exec --user 1000:1000 "$container" /bin/sh -c '
  set -eu
  mkdir -p /data/.config/thegn
  printf "[daemon]\nidle_exit_secs = 0\n" >/data/.config/thegn/config.toml
'
server_sql "$live_db" 'CREATE TABLE smoke_backup_a(i INTEGER PRIMARY KEY);
  CREATE TABLE smoke_backup_b(i INTEGER PRIMARY KEY);'
podman exec --user 1000:1000 "$container" /bin/sh -c '
  {
    echo "BEGIN; SELECT count(*) FROM smoke_backup_a;"
    echo ".shell touch /tmp/smoke-backup-pinned"
    n=0
    while [ ! -e /tmp/smoke-backup-stop ] && [ "$n" -lt 1200 ]; do
      n=$((n + 1))
      sleep 0.1
    done
  } | sqlite3 -bail /data/thegn/thegn.db >/dev/null
' &
reader=$!
pinned=false
for _ in $(seq 1 50); do
  if podman exec "$container" /bin/sh -c '[ -e /tmp/smoke-backup-pinned ]'; then
    pinned=true
    break
  fi
  sleep 0.1
done
[ "$pinned" = true ] || {
  echo "backup smoke reader did not start" >&2
  exit 1
}
# The loop count bounds the writer if the smoke fails before stopping it.
podman exec --user 1000:1000 "$container" /bin/sh -c '
  n=0
  while [ ! -e /tmp/smoke-backup-stop ] && [ "$n" -lt 3000000 ]; do
    n=$((n + 1))
    echo "BEGIN IMMEDIATE; INSERT INTO smoke_backup_a DEFAULT VALUES;
      INSERT INTO smoke_backup_b DEFAULT VALUES; COMMIT;"
  done | sqlite3 -bail -cmd ".timeout 5000" /data/thegn/thegn.db
' &
writer=$!
before=0
for _ in $(seq 1 50); do
  before="$(server_sql "$live_db" 'SELECT count(*) FROM smoke_backup_a')"
  [ "$before" -gt 0 ] && break
  sleep 0.1
done
[ "$before" -gt 0 ] || {
  echo "backup smoke writer committed nothing" >&2
  exit 1
}
# Commit from inside the backup's read transaction, between its first read and
# the copy, so a commit inside the backup window is certain and not a race.
hooked_block="$(printf '%s\n' "$backup_block" |
  sed 's|"\.backup |".shell /bin/sh /tmp/smoke-backup-hook" &|')"
[ "$hooked_block" != "$backup_block" ] || {
  echo "server-backup block has no .backup command to synchronize with" >&2
  exit 1
}
podman exec --user 1000:1000 "$container" /bin/sh -c '
  echo "sqlite3 -bail -cmd \".timeout 30000\" /data/thegn/thegn.db \
    \"CREATE TABLE smoke_backup_window(i)\"" >/tmp/smoke-backup-hook
'
printf '%s\n' "$hooked_block" |
  timeout 60 podman exec --interactive "$container" /bin/sh || {
    echo "documented server backup failed during writes" >&2
    exit 1
  }
podman exec "$container" /bin/sh -c ': >/tmp/smoke-backup-stop'
wait "$writer" || {
  echo "backup smoke writer failed" >&2
  exit 1
}
wait "$reader" || {
  echo "backup smoke reader failed" >&2
  exit 1
}
backup_dir="$(podman exec "$container" /bin/sh -c '
  set -- /data/backups/pre-upgrade-*
  [ "$#" = 1 ] && [ -f "$1/thegn.db" ] && [ -f "$1/config.toml" ] &&
    [ "$(stat -c %a:%u "$1/thegn.db")" = 600:1000 ] && echo "$1"
')" || {
  echo "documented server backup did not leave one private backup" >&2
  exit 1
}
integrity="$(server_sql "$backup_dir/thegn.db" 'PRAGMA integrity_check')"
[ "$integrity" = ok ] || {
  echo "documented server backup is corrupt: $integrity" >&2
  exit 1
}
copied_a="$(server_sql "$backup_dir/thegn.db" 'SELECT count(*) FROM smoke_backup_a')"
copied_b="$(server_sql "$backup_dir/thegn.db" 'SELECT count(*) FROM smoke_backup_b')"
if [ "$copied_a" != "$copied_b" ] || [ "$copied_a" -lt "$before" ]; then
  echo "documented server backup is not one snapshot taken during writes:" \
    "$copied_a/$copied_b rows, $before before the backup" >&2
  exit 1
fi
window_sql="SELECT count(*) FROM sqlite_master WHERE name = 'smoke_backup_window'"
committed="$(server_sql "$live_db" "$window_sql")"
copied="$(server_sql "$backup_dir/thegn.db" "$window_sql")"
if [ "$committed" != 1 ] || [ "$copied" != 0 ]; then
  echo "no commit landed inside the backup window, or the backup saw it:" \
    "live $committed, backup $copied" >&2
  exit 1
fi
server_sql "$live_db" 'DROP TABLE smoke_backup_a; DROP TABLE smoke_backup_b;
  DROP TABLE smoke_backup_window;'

# stop waits for the supervisor to forward SIGTERM and reap the server cleanly.
podman stop --time 10 "$container" >/dev/null
status="$(podman wait "$container")"
[ "$status" = 0 ] || {
  echo "server image returned $status after SIGTERM, expected 0" >&2
  exit 1
}

podman start "$container" >/dev/null
wait_ready "$container" "server image did not print its endpoint after restart" 1
podman kill --signal KILL "$container" >/dev/null
podman start "$container" >/dev/null
wait_ready "$container" "server image did not restart over a leftover control socket" 2
podman exec "$container" thegn-admin session list --json >/dev/null || {
  echo "thegn-admin session list did not reach the serve daemon" >&2; exit 1
}

# A second boot over the same /data must not overlap the first daemon.
podman stop --time 10 "$container" >/dev/null
status="$(podman wait "$container")"
[ "$status" = 0 ] || {
  echo "server image returned $status after SIGTERM, expected 0" >&2
  exit 1
}

podman run --detach --name "$second_container" \
  --userns=keep-id:uid=1000,gid=1000 --env THEGN_INSTANCE=stable \
  --mount "type=bind,src=$data,dst=/data" "$image" --bind 127.0.0.1:0 >/dev/null
wait_ready "$second_container" "server image did not start over existing /data"
podman stop --time 10 "$second_container" >/dev/null
status="$(podman wait "$second_container")"
[ "$status" = 0 ] || {
  echo "second server image returned $status after SIGTERM, expected 0" >&2
  exit 1
}

# First-boot seeding, with a local seed so the smoke test never dials a relay.
# World-readable because the service user reads it through the bind mount.
printf '[daemon]\nidle_exit_secs = 0\n' >"$seed"
chmod 0644 "$seed"

# Model a root-owned fresh volume. Fly's exact initial ownership and mode are
# not verified by this local fixture. Without keep-id, the host user is
# container root, so the entrypoint must hand this mount to uid 1000. There is
# no --bind here: it would win over the serve.bind the runbook sets below.
chmod 0755 "$fresh_data"
podman unshare chown 0:0 "$fresh_data"
podman run --detach --name "$fresh_container" \
  --userns=host \
  --env THEGN_SERVER_SEED_CONFIG=/tmp/seed.toml \
  --mount "type=bind,src=$seed,dst=/tmp/seed.toml,ro" \
  --mount "type=bind,src=$fresh_data,dst=/data" "$image" >/dev/null
wait_ready "$fresh_container" "fresh-volume server did not print its endpoint before the timeout"
podman exec "$fresh_container" /bin/sh -c '
  set -eu
  [ "$(stat -c %u /data)" = 1000 ]
  [ "$(stat -c %g /data)" = 1000 ]
  [ "$(stat -c %a /data)" = 700 ]
  [ -e /data/thegn ]
  config=/data/.config/thegn/config.toml
  [ "$(cat "$config")" = "$(cat /tmp/seed.toml)" ]
  [ "$(stat -c %u "$config")" = 1000 ]
  [ "$(stat -c %a "$config")" = 600 ]
' || {
  cat "$logs" >&2
  echo "server image did not take ownership of a root-owned /data and seed it" >&2
  exit 1
}

# Run the first-boot runbook (docs/nix-packages.md) from a root shell. It must
# leave nothing on the volume that the server user cannot write. A local
# repository stands in for the clone URL and `gh config set` for the interactive
# `gh auth login`; both write the same places. `serve.health_bind` is Fly-only.
podman exec --user 0:0 "$fresh_container" /bin/sh -c '
  set -eu
  [ "$(id -u)" = 0 ]
  [ "$(thegn-admin-shell -c "id -u")" = 1000 ]
  thegn-admin config set daemon.idle_exit_secs 0
  thegn-admin config set serve.bind 127.0.0.1:5380
  thegn-admin config validate
  # A fresh server must say that it cannot run agents itself, and why.
  report="$(thegn-admin doctor)"
  case "$report" in
    *"local agents  no "*"no usable sandbox backend, and the host is ruled out by [sandbox] on_missing = \"fail\""*) ;;
    *) echo "doctor does not say why local agents cannot run" >&2; exit 1 ;;
  esac
  thegn-admin-shell -c "git init -q -b main /tmp/origin &&
    git -C /tmp/origin -c user.name=smoke -c user.email=smoke@example.com \
      commit -q --allow-empty -m init"
  thegn-admin-shell -c "gh config set git_protocol https"
  thegn-admin-shell -c "mkdir -p /data/repos && git clone -q /tmp/origin /data/repos/smoke"
  thegn-admin config set projects_dir /data/repos
  thegn-admin config set worktrees_dir /data/worktrees
  # Not in the runbook: allow every host fallback except on_missing, so the
  # launch below proves that the image default alone refuses it.
  printf "%s\n" "" "[sandbox]" "backend_chain = [\"host\"]" "isolation_floor = \"off\"" \
    "[[agents]]" "name = \"smoke-agent\"" "command = \"touch /data/smoke-agent-ran\"" |
    thegn-admin-shell -c "cat >>/data/.config/thegn/config.toml"
  thegn-admin config validate
  thegn-admin env create sprites --provider sprites --token-env SPRITES_TOKEN
  # Without the token the check must stop before any request to Sprites, and
  # name the reference it could not resolve. THEGN_LOG puts the cause on stderr.
  unset SPRITES_TOKEN
  if result="$(THEGN_LOG=error thegn-admin env test sprites 2>&1)"; then
    echo "env test passed without SPRITES_TOKEN: $result" >&2
    exit 1
  fi
  case "$result" in
    *"env "?sprites?": API token env:SPRITES_TOKEN could not be resolved"*) ;;
    *) echo "env test failed for another reason: $result" >&2; exit 1 ;;
  esac
' || {
  echo "the first-boot runbook failed from a root shell" >&2
  exit 1
}
# The server reads its [serve] settings at start.
podman restart --time 10 "$fresh_container" >/dev/null
wait_ready "$fresh_container" "server image did not restart after the first-boot runbook" 1
podman exec --user 0:0 "$fresh_container" thegn-admin session list --json >/dev/null || {
  echo "the documented readiness check failed after the restart" >&2
  exit 1
}
# The server must listen where the runbook says, and the pairing URL must send
# clients there. The URL holds a credential, so never print it.
endpoint="$(grep 'thegn control backend listening on' "$logs" | tail -n 1)"
case "$endpoint" in
*"listening on 127.0.0.1:5380 "*) ;;
*)
  echo "the server ignored the runbook's serve.bind: $endpoint" >&2
  exit 1
  ;;
esac
pairing="$(podman exec --user 0:0 "$fresh_container" thegn-admin pair new --scope read,write)"
case "$pairing" in
*"thegn://pair?host=127.0.0.1&port=5380&t="*) ;;
*)
  echo "the pairing URL does not name the server's endpoint 127.0.0.1:5380" >&2
  exit 1
  ;;
esac
podman exec --user 0:0 "$fresh_container" /bin/sh -c '
  set -eu
  # The API call makes the running server, not the caller, create the worktree.
  thegn-admin api call worktrees.create \
    --params "{\"repo\":\"/data/repos/smoke\",\"branch\":\"smoke-worktree\"}" >/dev/null
  thegn-admin-shell -c "git -C /data/repos/smoke worktree list --porcelain" |
    while read -r key value; do
      [ "$key" = worktree ] || continue
      case "$value" in /data/worktrees/*) echo found ;; esac
    done | { read -r found && [ "$found" = found ]; }
' || {
  podman logs "$fresh_container" >&2 || true
  echo "the server could not create a worktree in the runbook clone" >&2
  exit 1
}
# Without a sandbox backend a local agent is refused, never run as the server
# user, which owns the state database and credentials.
podman exec --user 0:0 "$fresh_container" /bin/sh -c '
  set -eu
  worktree="$(thegn-admin-shell -c "git -C /data/repos/smoke worktree list --porcelain" |
    while read -r key value; do
      [ "$key" = worktree ] || continue
      case "$value" in (/data/worktrees/*) echo "$value" ;; esac
    done)"
  [ -n "$worktree" ]
  if result="$(thegn-admin agent run --agent smoke-agent --worktree "$worktree" \
    --prompt smoke --wait --timeout 60 2>&1)"; then
    echo "a local agent launch was accepted: $result" >&2
    exit 1
  fi
  [ ! -e /data/smoke-agent-ran ] || { echo "a local agent ran on the host" >&2; exit 1; }
  case "$result" in
    *"local launch refused: no sandbox backend is usable"*) ;;
    *) echo "the local agent launch failed for another reason: $result" >&2; exit 1 ;;
  esac
' || {
  podman logs "$fresh_container" >&2 || true
  echo "the server did not refuse an unsandboxed local agent" >&2
  exit 1
}
# The image has no find, so look from the same user namespace on the host.
foreign="$(podman unshare find "$fresh_data" ! -uid 1000 -print)"
[ -z "$foreign" ] || {
  printf 'the runbook left files the server does not own:\n%s\n' "$foreign" >&2
  exit 1
}
podman stop --time 10 "$fresh_container" >/dev/null

# An already-owned volume with a different group must keep its group and mode.
# The server owner still has write access through the existing mode.
# Its existing config must survive a boot that names a seed.
existing_config='# operator-owned'
mkdir -p "$owned_data/.config/thegn"
printf '%s\n' "$existing_config" >"$owned_data/.config/thegn/config.toml"
chmod 0750 "$owned_data"
podman run --rm --userns=keep-id:uid=1000,gid=1000 \
  --entrypoint /bin/sh --mount "type=bind,src=$owned_data,dst=/data" "$image" \
  -c 'chown 1000:1001 /data'
podman run --detach --name "$owned_container" \
  --userns=keep-id:uid=1000,gid=1000 \
  --env THEGN_SERVER_SEED_CONFIG=/tmp/seed.toml \
  --mount "type=bind,src=$seed,dst=/tmp/seed.toml,ro" \
  --mount "type=bind,src=$owned_data,dst=/data" "$image" --bind 127.0.0.1:0 >/dev/null
wait_ready "$owned_container" "owned-volume server did not print its endpoint before the timeout"
podman exec "$owned_container" /bin/sh -c '
  set -eu
  [ "$(stat -c %u /data)" = 1000 ]
  [ "$(stat -c %g /data)" = 1001 ]
  [ "$(stat -c %a /data)" = 750 ]
  [ -e /data/thegn ]
' || {
  cat "$logs" >&2
  echo "server image changed the group or mode of an already-owned /data" >&2
  exit 1
}
[ "$(cat "$owned_data/.config/thegn/config.toml")" = "$existing_config" ] || {
  echo "server image overwrote an existing config with the seed" >&2
  exit 1
}
podman stop --time 10 "$owned_container" >/dev/null

# The Fly recipe's seed on an empty volume must give its health checks and its
# clients a listener, and must never replace a config that already exists. The
# smoke gates releases, so it must not depend on public relays: it boots the seed
# with the direct listener in place of the relay one. The recipe test asserts the
# relay settings, and the live Fly acceptance run covers the relay itself.
fly_channel="$(python3 -c 'import pathlib, tomllib; print(tomllib.loads(pathlib.Path("packaging/fly-server/fly.toml").read_text())["env"]["THEGN_CHANNEL"])')"
seed="$(python3 -c '
import pathlib, sys, tomllib
seed = tomllib.loads(pathlib.Path("packaging/fly-server/fly.toml").read_text())["env"]["THEGN_CONFIG_SEED"]
relay = "listen = \"relay\""
if seed.count(relay) != 1:
    sys.exit("the Fly seed no longer selects the relay listener")
print(seed.replace(relay, "listen = \"direct\""), end="")
')"
seed_config="$seed_data/.config/thegn/config.toml"

wait_probes() {
  address="$(podman port "$seed_container" 8080/tcp | head -n 1)"
  for path in /health /ready; do
    code=000
    for _ in $(seq 1 30); do
      code="$(curl --silent --max-time 5 --output /dev/null --write-out '%{http_code}' "http://$address$path" || true)"
      [ "$code" = 200 ] && break
      sleep 1
    done
    if [ "$code" != 200 ]; then
      podman logs "$seed_container" >&2 || true
      echo "seeded server answered $code for $path, expected 200" >&2
      exit 1
    fi
  done
}

podman run --detach --name "$seed_container" \
  --userns=keep-id:uid=1000,gid=1000 \
  --publish 127.0.0.1::8080 \
  --env "THEGN_CHANNEL=$fly_channel" \
  --env "THEGN_CONFIG_SEED=$seed" \
  --env THEGN_SEAL_KEY=smoke-only-seal-key \
  --mount "type=bind,src=$seed_data,dst=/data" "$image" --bind 127.0.0.1:0 >/dev/null
wait_ready "$seed_container" "seeded server did not print its endpoint before the timeout"
wait_probes
podman logs "$seed_container" >"$logs" 2>&1
grep -q 'direct Iroh control peer: ' "$logs" || {
  cat "$logs" >&2
  echo "seeded server did not start its Iroh listener" >&2
  exit 1
}
podman exec "$seed_container" thegn-admin session list --json >/dev/null || {
  echo "thegn-admin cannot reach the seeded server" >&2
  exit 1
}
printf '%s\n' "$seed" | cmp - "$seed_config" || {
  echo "server image did not write the config seed verbatim" >&2
  exit 1
}
podman exec "$seed_container" /bin/sh -c '
  set -eu
  [ "$(stat -c %u /data/.config/thegn/config.toml)" = 1000 ]
  [ "$(stat -c %a /data/.config/thegn/config.toml)" = 600 ]
' || {
  echo "seeded config has the wrong owner or mode" >&2
  exit 1
}

podman stop --time 10 "$seed_container" >/dev/null
printf '# operator edit\n' >>"$seed_config"
edited="$(cat "$seed_config")"
podman start "$seed_container" >/dev/null
wait_ready "$seed_container" "seeded server did not print its endpoint after restart" 1
wait_probes
[ "$(cat "$seed_config")" = "$edited" ] || {
  echo "server image overwrote an edited config" >&2
  exit 1
}
podman stop --time 10 "$seed_container" >/dev/null

# A bad serve option reaches the supervised server command and must retain its
# non-zero CLI exit status through tini and the entrypoint.
if podman run --rm --name "$failure_container" \
  --userns=keep-id:uid=1000,gid=1000 \
  --mount "type=bind,src=$data,dst=/data" "$image" --thegn-smoke-invalid-option; then
  echo "server image accepted an invalid serve option" >&2
  exit 1
else
  status=$?
  [ "$status" -ne 0 ] || exit 1
fi

cat "$logs"
