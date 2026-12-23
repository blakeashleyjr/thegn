#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
version="$(cd "$root" && python3 -c 'import pathlib, tomllib; print(tomllib.loads(pathlib.Path("Cargo.toml").read_text())["workspace"]["package"]["version"])')"
image="thegn-server:$version"
container="thegn-server-smoke-$$"
failure_container="thegn-server-failure-$$"
fresh_container="thegn-server-fresh-volume-$$"
owned_container="thegn-server-owned-volume-$$"
data="$(mktemp -d)"
fresh_data="$(mktemp -d)"
owned_data="$(mktemp -d)"
logs="$(mktemp)"
image_loaded=false

cleanup() {
  podman rm -f "$container" "$failure_container" "$fresh_container" \
    "$owned_container" >/dev/null 2>&1 || true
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

wait_ready() { # $1 = container name
  local name="$1" ready=false state
  for _ in $(seq 1 30); do
    podman logs "$name" >"$logs" 2>&1 || true
    if grep -q 'thegn control backend listening on' "$logs"; then
      ready=true
      break
    fi
    state="$(podman inspect --format '{{.State.Status}}' "$name")"
    if [ "$state" != running ]; then
      cat "$logs" >&2
      echo "server image ($name) exited before printing its endpoint" >&2
      exit 1
    fi
    sleep 1
  done
  if [ "$ready" != true ]; then
    cat "$logs" >&2
    echo "server image ($name) did not print its endpoint before the timeout" >&2
    exit 1
  fi
}

cd "$root"
nix build .#thegn-server-image
podman load --input ./result
image_loaded=true
podman run --detach --name "$container" \
  --userns=keep-id:uid=1000,gid=1000 \
  --mount "type=bind,src=$data,dst=/data" "$image" --bind 127.0.0.1:0 >/dev/null

wait_ready "$container"
if grep -Eqi 'thegn://|pairing (url|credential)|pair-url' "$logs"; then
  echo "server image printed a startup pairing credential" >&2
  exit 1
fi

# The image ships coreutils but no awk or sed, so parse /proc with the shell.
# Run as the server's uid: container root lacks CAP_SYS_PTRACE to read environ.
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
        name="" uid="" state_home="" runtime_dir="" bridge=""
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
          esac
        done <<ENVIRONMENT
$environment
ENVIRONMENT
        [ "$state_home" = /data ]
        [ "$bridge" = /bin/thegn-musl ]
        [ -n "$runtime_dir" ]
        [ "$(stat -c %a "$runtime_dir")" = 700 ]
        [ "$(stat -c %u "$runtime_dir")" = 1000 ]
        found=true
        ;;
    esac
  done
  [ "$found" = true ]
  [ -x /bin/thegn ]
  [ -x /bin/thegn-musl ]
  /bin/thegn-musl --version >/dev/null
'

# stop waits for the supervisor to forward SIGTERM and reap the server cleanly.
podman stop --time 10 "$container" >/dev/null
status="$(podman wait "$container")"
[ "$status" = 0 ] || {
  echo "server image returned $status after SIGTERM, expected 0" >&2
  exit 1
}

# Model a root-owned fresh volume. Fly's exact initial ownership and mode are
# not verified by this local fixture. Without keep-id, the host user is
# container root, so the entrypoint must hand this mount to uid 1000.
chmod 0755 "$fresh_data"
podman unshare chown 0:0 "$fresh_data"
podman run --detach --name "$fresh_container" \
  --userns=host \
  --mount "type=bind,src=$fresh_data,dst=/data" "$image" --bind 127.0.0.1:0 >/dev/null
wait_ready "$fresh_container"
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
wait_ready "$owned_container"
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
