#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
version="$(cd "$root" && python3 -c 'import pathlib, tomllib; print(tomllib.loads(pathlib.Path("Cargo.toml").read_text())["workspace"]["package"]["version"])')"
image="thegn-server:$version"
container="thegn-server-smoke-$$"
failure_container="thegn-server-failure-$$"
second_container="thegn-server-second-$$"
data="$(mktemp -d)"
logs="$(mktemp)"
image_loaded=false

cleanup() {
  podman rm -f "$container" "$failure_container" "$second_container" >/dev/null 2>&1 || true
  if [ "$image_loaded" = true ]; then
    podman run --rm --userns=keep-id:uid=1000,gid=1000 --user 1000:1000 \
      --entrypoint /bin/sh --mount "type=bind,src=$data,dst=/data" "$image" \
      -c 'chmod 0777 /data; for path in /data/* /data/.[!.]* /data/..?*; do [ -e "$path" ] || [ -L "$path" ] || continue; rm -rf -- "$path"; done'
  fi
  rm -rf -- "$data" "$logs"
}
trap cleanup EXIT

cd "$root"
nix build .#thegn-server-image
podman load --input ./result
image_loaded=true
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

podman exec "$container" /bin/sh -c '
  set -eu
  [ "$(stat -c %a /data)" = 700 ]
  [ "$(stat -c %u /data)" = 1000 ]
  found=false
  for status in /proc/[0-9]*/status; do
    pid="${status#/proc/}"
    pid="${pid%/status}"
    name="$(awk "/^Name:/{print \$2}" "$status")"
    [ "$name" = thegn ] || continue
    command="$(tr "\\000" " " <"/proc/$pid/cmdline" 2>/dev/null || true)"
    case "$command" in
      *"thegn serve"*"--bind 127.0.0.1:0"*)
        uid="$(awk "/^Uid:/{print \$2}" "$status")"
        [ "$uid" = 1000 ]
        environment="$(tr "\\000" "\\n" <"/proc/$pid/environ")"
        state_home="$(printf "%s\\n" "$environment" | sed -n "s/^XDG_STATE_HOME=//p")"
        runtime_dir="$(printf "%s\\n" "$environment" | sed -n "s/^XDG_RUNTIME_DIR=//p")"
        bridge="$(printf "%s\\n" "$environment" | sed -n "s/^THEGN_BRIDGE_BINARY=//p")"
        [ "$state_home" = /data ]
        [ "$bridge" = /bin/thegn-musl ]
        [ "$runtime_dir" = /run/user/1000 ]
        wrapper="$(printf "%s\\n" "$environment" | sed -n "s/^THEGN_ADMIN_WRAPPER=//p")"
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
    [ "$(awk "/^Name:/{print \$2}" "$status")" = thegn ] || continue
    pid="${status#/proc/}"
    pid="${pid%/status}"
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
