#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
version="$(cd "$root" && python3 -c 'import pathlib, tomllib; print(tomllib.loads(pathlib.Path("Cargo.toml").read_text())["workspace"]["package"]["version"])')"
image="thegn-server:$version"
container="thegn-server-smoke-$$"
data="$(mktemp -d)"
logs="$(mktemp)"

cleanup() {
  podman rm -f "$container" >/dev/null 2>&1 || true
  rm -rf "$data" "$logs"
}
trap cleanup EXIT

cd "$root"
nix build .#thegn-server-image
./result | podman load
podman run --detach --name "$container" \
  --mount "type=bind,src=$data,dst=/data" "$image" >/dev/null

ready=false
for _ in $(seq 1 30); do
  podman logs "$container" >"$logs" 2>&1 || true
  if grep -q 'thegn control backend listening on' "$logs"; then
    ready=true
    break
  fi
  state="$(podman inspect --format '{{.State.Status}}' "$container")"
  if [ "$state" != running ]; then
    cat "$logs" >&2
    echo "server image exited before printing its endpoint" >&2
    exit 1
  fi
  sleep 1
done

if [ "$ready" != true ]; then
  cat "$logs" >&2
  echo "server image did not print its endpoint before the timeout" >&2
  exit 1
fi

podman exec "$container" /bin/sh -c '
  [ "$(stat -c %a /tmp/thegn-runtime)" = 700 ]
  [ "$(stat -c %u /data)" = 1000 ]
'
cat "$logs"
