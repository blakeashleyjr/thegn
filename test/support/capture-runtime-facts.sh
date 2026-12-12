#!/usr/bin/env bash
# Capture read-only container runtime facts for WS02-P3-08.
set -euo pipefail

usage() {
  printf 'usage: %s --out DIR [--timeout SECONDS] [--events-context NAME]\n' "$0" >&2
  exit 2
}

out=""
timeout_secs=20
events_context=""
while [ "$#" -gt 0 ]; do
  case "$1" in
  --out)
    [ "$#" -ge 2 ] || usage
    out="$2"
    shift 2
    ;;
  --timeout)
    [ "$#" -ge 2 ] || usage
    timeout_secs="$2"
    shift 2
    ;;
  --events-context)
    [ "$#" -ge 2 ] || usage
    events_context="$2"
    shift 2
    ;;
  *) usage ;;
  esac
done
[ -n "$out" ] || usage
case "$timeout_secs" in '' | *[!0-9]*) usage ;; esac
[ "$timeout_secs" -gt 0 ] || usage

mkdir -p "$out"
out="$(cd "$out" && pwd -P)"
capture_root="$out/runtimes"
mkdir -p "$capture_root"

redact() {
  local home user host
  local -a expressions
  home="${HOME:-/nonexistent-home}"
  user="${USER:-$(id -un)}"
  host="$(hostname 2>/dev/null || true)"
  home="${home//\\/\\\\}"
  home="${home//#/\\#}"
  expressions=(-e "s#$home#<HOME>#g" -e "s#/Users/$user#/Users/<USER>#g" \
    -e "s#/home/$user#/home/<USER>#g")
  [ -z "$host" ] || expressions+=(-e "s#$host#<HOST>#g")
  sed "${expressions[@]}"
}

timed() {
  local seconds="$1" pid killer rc
  shift
  "$@" &
  pid=$!
  (
    sleep_pid=""
    cleanup_timer() {
      [ -z "$sleep_pid" ] || kill "$sleep_pid" 2>/dev/null || true
      [ -z "$sleep_pid" ] || wait "$sleep_pid" 2>/dev/null || true
      exit 0
    }
    trap cleanup_timer TERM INT
    sleep "$seconds" &
    sleep_pid=$!
    wait "$sleep_pid"
    kill -TERM "$pid" 2>/dev/null || exit 0
    sleep 2
    kill -KILL "$pid" 2>/dev/null || true
  ) >/dev/null 2>&1 &
  killer=$!
  rc=0
  wait "$pid" 2>/dev/null || rc=$?
  kill "$killer" 2>/dev/null || true
  wait "$killer" 2>/dev/null || true
  case "$rc" in 137 | 143) rc=124 ;; esac
  return "$rc"
}

capture() {
  local dir="$1" name="$2" rc=0
  shift 2
  mkdir -p "$dir"
  {
    printf '$'
    printf ' %q' "$@"
    printf '\n'
    timed "$timeout_secs" "$@" 2>&1 </dev/null || rc=$?
    printf '\n[rc=%s]\n' "$rc"
  } | redact >"$dir/$name.txt"
}

version_dir() {
  local product="$1" version="$2"
  version="${version:-unknown}"
  version="$(printf '%s' "$version" | tr -c '[:alnum:]._+-' '_')"
  mkdir -p "$capture_root/$product/$version"
  printf '%s' "$capture_root/$product/$version"
}

socket_capture() {
  local dir="$1" path
  : >"$dir/sockets.txt"
  for path in /var/run/docker.sock "${XDG_RUNTIME_DIR:-/nonexistent}/docker.sock" \
    "$HOME/.docker/desktop/docker.sock" "$HOME/.docker/run/docker.sock" \
    "$HOME/.colima/default/docker.sock" "$HOME/.orbstack/run/docker.sock" \
    "$HOME/.rd/docker.sock" "$HOME/.lima/docker/sock/docker.sock"; do
    { ls -l "$path" 2>&1 || true; } | redact >>"$dir/sockets.txt"
  done
}

context_product() {
  case "$1" in
  desktop-linux | desktop-windows) printf docker-desktop ;;
  colima*) printf colima ;;
  orbstack*) printf orbstack ;;
  rancher-desktop*) printf rancher-desktop ;;
  rootless*) printf docker-rootless ;;
  lima*) printf lima-docker ;;
  default) printf docker-engine ;;
  *) printf 'docker-context-%s' "$1" ;;
  esac
}

if command -v docker >/dev/null 2>&1; then
  client_version="$(timed "$timeout_secs" docker --version 2>/dev/null | awk '{print $3}' | tr -d ',' || true)"
  contexts_file="$out/.runtime-contexts.$$"
  timed "$timeout_secs" docker context ls --format '{{.Name}}' >"$contexts_file" 2>/dev/null || true
  if [ ! -s "$contexts_file" ]; then printf 'default\n' >"$contexts_file"; fi
  while IFS= read -r context; do
    [ -n "$context" ] || continue
    product="$(context_product "$context")"
    server_version="$(timed "$timeout_secs" docker --context "$context" version --format '{{.Server.Version}}' 2>/dev/null || true)"
    if [ -n "$server_version" ]; then
      version="$server_version"
    else
      product=docker-cli
      version="unreachable-$client_version"
    fi
    dir="$(version_dir "$product" "$version")"
    capture "$dir" docker-version docker --context "$context" version
    capture "$dir" docker-info docker --context "$context" info --format '{{json .}}'
    capture "$dir" docker-context-ls docker context ls --format json
    capture "$dir" docker-context-inspect docker context inspect "$context" --format json
    socket_capture "$dir"
    if [ -n "$events_context" ] && [ "$context" = "$events_context" ]; then
      image="${SPIKE_IMAGE:-alpine:3}"
      label="thegn.spike=ws02-p3-08-$$"
      name="tgspike-$$"
      timed "$timeout_secs" docker --context "$context" image inspect "$image" >/dev/null 2>&1 || {
        printf 'events capture skipped: image %s is not already available locally\n' "$image" >"$dir/docker-events.txt"
        continue
      }
      cleanup_events() {
        timed "$timeout_secs" docker --context "$context" rm -f "$name" >/dev/null 2>&1 || true
        if [ -n "$events_pid" ]; then
          wait "$events_pid" 2>/dev/null || true
          events_pid=""
        fi
      }
      trap cleanup_events EXIT HUP INT TERM
      events_pid=""
      timed 30 docker --context "$context" events --since 1s --until 12s --format '{{json .}}' \
        >"$dir/docker-events.txt" 2>&1 &
      events_pid=$!
      sleep 2
      timed "$timeout_secs" docker --context "$context" create --label "$label" --name "$name" "$image" true >/dev/null 2>&1 || true
      cleanup_events
      wait "$events_pid" 2>/dev/null || true
      redact <"$dir/docker-events.txt" >"$dir/docker-events.redacted.txt"
      mv "$dir/docker-events.redacted.txt" "$dir/docker-events.txt"
      trap - EXIT HUP INT TERM
    fi
  done <"$contexts_file"
  rm -f "$contexts_file"
fi

if command -v podman >/dev/null 2>&1; then
  podman_version="$(timed "$timeout_secs" podman --version 2>/dev/null | awk '{print $3}' || true)"
  rootless="$(timed "$timeout_secs" podman info --format '{{.Host.Security.Rootless}}' 2>/dev/null || true)"
  product=podman-cli
  case "$rootless" in
  true) product=podman-rootless ;;
  false) product=podman-rootful ;;
  esac
  dir="$(version_dir "$product" "$podman_version")"
  capture "$dir" podman-version podman version
  capture "$dir" podman-info podman info --format json
  capture "$dir" machine-list podman machine list --format json
  capture "$dir" machine-inspect podman machine inspect --format json
  socket_capture "$dir"
fi

if command -v nerdctl >/dev/null 2>&1; then
  nerdctl_version="$(timed "$timeout_secs" nerdctl --version 2>/dev/null | awk '{print $3}' || true)"
  dir="$(version_dir nerdctl "$nerdctl_version")"
  capture "$dir" nerdctl-version nerdctl version
  capture "$dir" nerdctl-info nerdctl info
fi

if command -v finch >/dev/null 2>&1; then
  finch_version="$(timed "$timeout_secs" finch --version 2>/dev/null | awk '{print $NF}' || true)"
  dir="$(version_dir finch "$finch_version")"
  capture "$dir" finch-version finch --version
  capture "$dir" finch-vm-status finch vm status
fi
