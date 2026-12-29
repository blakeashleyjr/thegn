#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
version="$(cd "$root" && python3 -c 'import pathlib, tomllib; print(tomllib.loads(pathlib.Path("Cargo.toml").read_text())["workspace"]["package"]["version"])')"
image="thegn-server:$version"
container="thegn-server-smoke-$$"
failure_container="thegn-server-failure-$$"
second_container="thegn-server-second-$$"
fresh_container="thegn-server-fresh-volume-$$"
owned_container="thegn-server-owned-volume-$$"
data="$(mktemp -d)"
fresh_data="$(mktemp -d)"
owned_data="$(mktemp -d)"
logs="$(mktemp)"
image_loaded=false

cleanup() {
  podman rm -f "$container" "$failure_container" "$second_container" \
    "$fresh_container" "$owned_container" >/dev/null 2>&1 || true
  if [ "$image_loaded" = true ]; then
    podman run --rm --userns=keep-id:uid=1000,gid=1000 --user 1000:1000 \
      --entrypoint /bin/sh --mount "type=bind,src=$data,dst=/data" "$image" \
      -c 'chmod 0777 /data; for path in /data/* /data/.[!.]* /data/..?*; do [ -e "$path" ] || [ -L "$path" ] || continue; rm -rf -- "$path"; done'
  fi
  # The fixtures are changed to container ownership, which only the user
  # namespace can remove.
  podman unshare rm -rf -- "$fresh_data" >/dev/null 2>&1 || true
  podman unshare rm -rf -- "$owned_data" >/dev/null 2>&1 || true
  rm -rf -- "$data" "$fresh_data" "$owned_data" "$logs"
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

podman run --detach --name "$container" \
  --userns=keep-id:uid=1000,gid=1000 \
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

podman exec --user 1000:1000 "$container" /bin/sh -c '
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

podman exec "$container" thegn-admin session list --json >/dev/null || {
  echo "thegn-admin session list did not reach the serve daemon" >&2; exit 1; }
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
  echo "admin command started another thegn daemon" >&2; exit 1; }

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
  echo "thegn-admin session list did not reach the serve daemon" >&2; exit 1; }

# A second boot over the same /data must not overlap the first daemon.
podman stop --time 10 "$container" >/dev/null
status="$(podman wait "$container")"
[ "$status" = 0 ] || {
  echo "server image returned $status after SIGTERM, expected 0" >&2
  exit 1
}

podman run --detach --name "$second_container" \
  --userns=keep-id:uid=1000,gid=1000 \
  --mount "type=bind,src=$data,dst=/data" "$image" --bind 127.0.0.1:0 >/dev/null
wait_ready "$second_container" "server image did not start over existing /data"
podman stop --time 10 "$second_container" >/dev/null
status="$(podman wait "$second_container")"
[ "$status" = 0 ] || {
  echo "second server image returned $status after SIGTERM, expected 0" >&2
  exit 1
}

# Model a root-owned fresh volume. Fly's exact initial ownership and mode are
# not verified by this local fixture. Without keep-id, the host user is
# container root, so the entrypoint must hand this mount to uid 1000. There is
# no --bind here: it would win over the serve.bind the runbook sets below.
chmod 0755 "$fresh_data"
podman unshare chown 0:0 "$fresh_data"
podman run --detach --name "$fresh_container" \
  --userns=host \
  --mount "type=bind,src=$fresh_data,dst=/data" "$image" >/dev/null
wait_ready "$fresh_container" "fresh-volume server did not print its endpoint before the timeout"
podman exec "$fresh_container" /bin/sh -c '
  set -eu
  [ "$(stat -c %u /data)" = 1000 ]
  [ "$(stat -c %g /data)" = 1000 ]
  [ "$(stat -c %a /data)" = 700 ]
  [ -e /data/thegn ]
' || {
  cat "$logs" >&2
  echo "server image did not take ownership of a root-owned /data" >&2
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
  thegn-admin doctor >/dev/null
  thegn-admin-shell -c "git init -q -b main /tmp/origin &&
    git -C /tmp/origin -c user.name=smoke -c user.email=smoke@example.com \
      commit -q --allow-empty -m init"
  thegn-admin-shell -c "gh config set git_protocol https"
  thegn-admin-shell -c "mkdir -p /data/repos && git clone -q /tmp/origin /data/repos/smoke"
  thegn-admin config set projects_dir /data/repos
  thegn-admin config set worktrees_dir /data/worktrees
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
# The image has no find, so look from the same user namespace on the host.
foreign="$(podman unshare find "$fresh_data" ! -uid 1000 -print)"
[ -z "$foreign" ] || {
  printf 'the runbook left files the server does not own:\n%s\n' "$foreign" >&2
  exit 1
}
podman stop --time 10 "$fresh_container" >/dev/null

# An already-owned volume with a different group must keep its group and mode.
# The server owner still has write access through the existing mode.
chmod 0750 "$owned_data"
podman run --rm --userns=keep-id:uid=1000,gid=1000 \
  --entrypoint /bin/sh --mount "type=bind,src=$owned_data,dst=/data" "$image" \
  -c 'chown 1000:1001 /data'
podman run --detach --name "$owned_container" \
  --userns=keep-id:uid=1000,gid=1000 \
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
podman stop --time 10 "$owned_container" >/dev/null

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
