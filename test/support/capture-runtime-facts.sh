#!/usr/bin/env bash
# Capture read-only container runtime facts for WS02-P3-08.
set -euo pipefail
set -m
umask 077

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

while [ "$out" != "/" ] && [ "${out%/}" != "$out" ]; do
  out="${out%/}"
done
if [ -L "$out" ]; then
  printf 'refusing symlink output directory: %s\n' "$out" >&2
  exit 2
fi
mkdir -p -- "$out"
out="$(CDPATH= cd -- "$out" && pwd -P)"
capture_root="$out/runtimes"
if [ -e "$capture_root" ] || [ -L "$capture_root" ]; then
  printf 'refusing existing capture destination: %s\n' "$capture_root" >&2
  exit 2
fi
work_root="$(mktemp -d "$out/.runtime-capture.XXXXXX")"
capture_root="$work_root/runtimes"
mkdir "$capture_root"
contexts_file="$work_root/contexts"
raw_file="$work_root/raw"
stderr_file="$work_root/stderr"
capture_raw="$work_root/capture.raw"
events_raw="$work_root/events.raw"
events_stderr="$work_root/events.stderr"
machine_list_raw="$work_root/machine-list.raw"
owned_pid_dir="$work_root/owned-pids"
mkdir "$owned_pid_dir"
owner_pid="$BASHPID"
owned_pids=()
events_context_active=""
events_label=""
events_container_id=""
context_index=0

redact() {
  local home user os_user host line
  home="${HOME:-/nonexistent-home}"
  user="${USER:-$(id -un)}"
  os_user="$(id -un)"
  host="$(hostname 2>/dev/null || true)"
  while IFS= read -r line || [ -n "$line" ]; do
    line="${line//"$home"/<HOME>}"
    [ -z "$user" ] || line="${line//"$user"/<USER>}"
    [ -z "$os_user" ] || line="${line//"$os_user"/<USER>}"
    [ -z "$host" ] || line="${line//"$host"/<HOST>}"
    line="$(printf '%s\n' "$line" | sed -E \
      's/("RemoteUsername"[[:space:]]*:[[:space:]]*")[^"]*(")/\1<USER>\2/g; s#(ssh://)[^/@]+@[^/:]+#\1<USER>@<HOST>#g; s#([[:space:]]|^)[^/@[:space:]]+@[^/:[:space:]]+#\1<USER>@<HOST>#g')"
    printf '%s\n' "$line"
  done
}

track_pid() {
  owned_pids+=("$1")
  : >"$owned_pid_dir/$1"
}

untrack_pid() {
  local pid="$1" next
  local -a remaining
  remaining=()
  for next in "${owned_pids[@]}"; do
    [ "$next" = "$pid" ] || remaining+=("$next")
  done
  owned_pids=("${remaining[@]}")
  rm -f -- "$owned_pid_dir/$pid"
}

kill_group() {
  local pid="$1"
  kill -TERM -- "-$pid" 2>/dev/null || true
  sleep 1
  kill -KILL -- "-$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
  untrack_pid "$pid"
}

event_owned_ids() {
  [ -n "$events_context_active" ] || return 0
  timed --stdout-only "$timeout_secs" docker --context "$events_context_active" ps -aq \
    --filter "label=$events_label" 2>/dev/null
}

cleanup() {
  local pid id ids pid_file cleanup_failed=0
  [ "$BASHPID" = "$owner_pid" ] || return 0
  trap - EXIT HUP INT TERM
  for pid_file in "$owned_pid_dir"/*; do
    [ -f "$pid_file" ] || continue
    pid="${pid_file##*/}"
    kill_group "$pid"
  done
  if [ -n "$events_context_active" ]; then
    if [ -n "$events_container_id" ]; then
      if ! timed "$timeout_secs" docker --context "$events_context_active" \
        rm -f "$events_container_id" >/dev/null 2>&1; then
        cleanup_failed=1
      fi
    else
      ids="$(event_owned_ids)" || cleanup_failed=1
      while IFS= read -r id; do
        [ -n "$id" ] || continue
        if ! timed "$timeout_secs" docker --context "$events_context_active" rm -f "$id" \
          >/dev/null 2>&1; then
          cleanup_failed=1
        fi
      done <<<"$ids"
    fi
    if [ "$cleanup_failed" -ne 0 ]; then
      printf 'ERROR: failed to remove one or more labelled scratch containers\n' >&2
    fi
  fi
  rm -rf -- "$work_root"
  if [ "$cleanup_failed" -ne 0 ]; then
    exit 1
  fi
}

trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

timed() {
  local mode=combined seconds pid timer timeout_flag rc=0
  if [ "$1" = --stdout-only ]; then
    mode=stdout
    shift
  elif [ "$1" = --split-output ]; then
    mode=split
    shift
  fi
  seconds="$1"
  shift
  set -m
  if [ "$mode" = stdout ] || [ "$mode" = split ]; then
    "$@" >"$raw_file" 2>"$stderr_file" </dev/null &
  else
    "$@" >"$raw_file" 2>&1 </dev/null &
  fi
  pid=$!
  timeout_flag="$work_root/timeout-$pid"
  track_pid "$pid"
  (
    sleep "$seconds"
    : >"$timeout_flag"
    kill -TERM -- "-$pid" 2>/dev/null || exit 0
    sleep 2
    kill -KILL -- "-$pid" 2>/dev/null || true
  ) &
  timer=$!
  track_pid "$timer"
  if wait "$pid"; then
    rc=0
  else
    rc=$?
  fi
  kill -TERM -- "-$timer" 2>/dev/null || true
  wait "$timer" 2>/dev/null || true
  untrack_pid "$timer"
  if [ -e "$timeout_flag" ]; then
    kill_group "$pid"
    rm -f -- "$timeout_flag"
    return 124
  fi
  kill -TERM -- "-$pid" 2>/dev/null || true
  sleep 0.1
  kill -KILL -- "-$pid" 2>/dev/null || true
  untrack_pid "$pid"
  rm -f -- "$timeout_flag"
  case "$rc" in 137 | 143) rc=124 ;; esac
  cat "$raw_file"
  if [ "$mode" = split ] && [ -s "$stderr_file" ]; then
    printf '\n[stderr]\n'
    cat "$stderr_file"
  fi
  return "$rc"
}

capture() {
  local dir="$1" name="$2" rc=0
  shift 2
  mkdir -p -- "$dir"
  {
    printf '$'
    printf ' %q' "$@"
    printf '\n'
    timed --split-output "$timeout_secs" "$@" || rc=$?
    printf '\n[rc=%s]\n' "$rc"
  } >"$capture_raw"
  redact <"$capture_raw" >"$dir/$name.txt"
  : >"$capture_raw"
  : >"$raw_file"
}

capture_podman_machine_inspect() {
  local dir="$1" machine="$2" provider="$3" rc=0 valid=0
  mkdir -p -- "$dir"
  timed --stdout-only "$timeout_secs" podman machine inspect "$machine" >/dev/null || rc=$?
  if [ "$rc" -eq 0 ] && python3 - "$raw_file" <<'PY'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as source:
    data = json.load(source)
if not isinstance(data, list) or len(data) != 1 or not isinstance(data[0], dict):
    raise SystemExit(1)
machine = data[0]
connection = machine.get("ConnectionInfo")
if not all(key in machine for key in ("Name", "State", "Rootful")):
    raise SystemExit(1)
if not isinstance(connection, dict) or not any(
    connection.get(key) for key in ("PodmanSocket", "PodmanPipe")
):
    raise SystemExit(1)
PY
  then
    valid=1
  fi
  {
    printf '$ podman machine inspect %q\n' "$machine"
    printf 'provider: %s\n' "${provider:-unknown}"
    cat "$raw_file"
    printf '\n[rc=%s json-object=%s]\n' "$rc" "$valid"
  } >"$capture_raw"
  redact <"$capture_raw" >"$dir/machine-inspect-$((machine_index+=1)).txt"
  if [ "$rc" -ne 0 ] || [ "$valid" -ne 1 ]; then
    printf 'ERROR: named Podman machine inspect did not produce a JSON object with state, rootful, and connection info\n' >&2
  fi
  : >"$capture_raw"
  : >"$raw_file"
}

version_dir() {
  local product="$1" version="$2"
  version="${version:-unknown}"
  version="$(printf '%s' "$version" | tr -c '[:alnum:]._+-' '_')"
  case "$version" in . | [.][.])
    printf 'refusing unsafe version component\n' >&2
    return 2
    ;;
  esac
  mkdir -p -- "$capture_root/$product/$version"
  printf '%s' "$capture_root/$product/$version"
}

socket_capture() {
  local dir="$1" path
  : >"$raw_file"
  for path in /var/run/docker.sock "${XDG_RUNTIME_DIR:-/nonexistent}/docker.sock" \
    "$HOME/.docker/desktop/docker.sock" "$HOME/.docker/run/docker.sock" \
    "$HOME/.colima/default/docker.sock" "$HOME/.orbstack/run/docker.sock" \
    "$HOME/.rd/docker.sock" "$HOME/.lima/docker/sock/docker.sock"; do
    ls -l "$path" >>"$raw_file" 2>&1 || true
  done
  redact <"$raw_file" >"$dir/sockets.txt"
  : >"$raw_file"
}

capture_event_stream() {
  local context="$1" dir="$2" image name create_id create_rc=0 remove_rc=0 \
    stream_rc=0 stream_pid owned_ids
  image="${SPIKE_IMAGE:-alpine:3}"
  name="tgspike-${run_id}"
  events_label="thegn.spike=ws02-p3-08-${run_id}"
  events_context_active="$context"
  if ! timed --stdout-only "$timeout_secs" docker --context "$context" image inspect "$image" \
    >/dev/null 2>&1; then
    printf 'events capture skipped: image %s is not already available locally\n' \
      "$image" | redact >"$dir/docker-events.txt"
    events_context_active=""
    return 0
  fi

  docker --context "$context" events --since 30s --filter "label=$events_label" \
    --format '{{json .}}' >"$events_raw" 2>"$events_stderr" &
  stream_pid=$!
  track_pid "$stream_pid"
  sleep 2
  if ! kill -0 "$stream_pid" 2>/dev/null; then
    wait "$stream_pid" || stream_rc=$?
    untrack_pid "$stream_pid"
    {
      cat "$events_raw"
      if [ -s "$events_stderr" ]; then
        printf '\n[stderr]\n'
        cat "$events_stderr"
      fi
    } >"$capture_raw"
    redact <"$capture_raw" >"$dir/docker-events.txt"
    printf '\n[events stream failed rc=%s]\n' "$stream_rc" >>"$dir/docker-events.txt"
    events_context_active=""
    return 1
  fi

  create_id="$(timed "$timeout_secs" docker --context "$context" create --pull=never \
    --label "$events_label" --name "$name" "$image" true 2>/dev/null)" || create_rc=$?
  if [ "$create_rc" -eq 0 ] && [ -n "$create_id" ]; then
    events_container_id="$create_id"
    timed "$timeout_secs" docker --context "$context" rm -f "$create_id" \
      >/dev/null 2>&1 || remove_rc=$?
    if [ "$remove_rc" -eq 0 ]; then
      events_container_id=""
    fi
  else
    printf 'ERROR: scratch container create failed (rc=%s); recovering by unique label\n' \
      "$create_rc" >&2
    owned_ids="$(event_owned_ids)" || {
      printf 'ERROR: failed to look up labelled scratch containers after create failure\n' >&2
      owned_ids=""
    }
    while IFS= read -r create_id; do
      [ -n "$create_id" ] || continue
      if ! timed "$timeout_secs" docker --context "$context" rm -f "$create_id" \
        >/dev/null 2>&1; then
        printf 'ERROR: failed to remove labelled scratch container %s\n' "$create_id" >&2
      fi
    done <<<"$owned_ids"
  fi

  kill -TERM -- "-$stream_pid" 2>/dev/null || true
  wait "$stream_pid" || stream_rc=$?
  untrack_pid "$stream_pid"
  {
    cat "$events_raw"
    if [ -s "$events_stderr" ]; then
      printf '\n[stderr]\n'
      cat "$events_stderr"
    fi
  } >"$capture_raw"
  redact <"$capture_raw" >"$dir/docker-events.txt"
  if [ "$stream_rc" -ne 0 ] && [ "$stream_rc" -ne 143 ] && [ "$stream_rc" -ne 130 ]; then
    printf '\n[events stream failed rc=%s]\n' "$stream_rc" >>"$dir/docker-events.txt"
    printf 'ERROR: docker events stream failed (rc=%s)\n' "$stream_rc" >&2
  fi
  : >"$events_raw"
  : >"$events_stderr"
  : >"$capture_raw"
  if [ "$create_rc" -ne 0 ] || [ "$remove_rc" -ne 0 ] || \
    { [ "$stream_rc" -ne 0 ] && [ "$stream_rc" -ne 143 ] && [ "$stream_rc" -ne 130 ]; }; then
    return 1
  fi
  if ! grep -F "$events_label" "$dir/docker-events.txt" |
    grep -E '"Action"[[:space:]]*:[[:space:]]*"create"' >/dev/null ||
    ! grep -F "$events_label" "$dir/docker-events.txt" |
    grep -E '"Action"[[:space:]]*:[[:space:]]*"destroy"' >/dev/null; then
    printf 'ERROR: successful event capture is missing labelled create or destroy records\n' >&2
    return 1
  fi
}

run_id="$(date +%s)-$$-${RANDOM:-0}"

if command -v docker >/dev/null 2>&1; then
  client_output="$(timed --stdout-only "$timeout_secs" docker --version 2>/dev/null)" || \
    client_output=""
  client_version="$(printf '%s\n' "$client_output" | awk '{print $3}' | tr -d ',')"
  : >"$contexts_file"
  timed --stdout-only "$timeout_secs" docker context ls --format '{{.Name}}' \
    >"$contexts_file" 2>/dev/null || true
  if [ ! -s "$contexts_file" ]; then printf 'default\n' >"$contexts_file"; fi
  while IFS= read -r context; do
    [ -n "$context" ] || continue
    server_version="$(timed --stdout-only "$timeout_secs" docker --context "$context" version \
      --format '{{.Server.Version}}' 2>/dev/null)" || server_version=""
    dir="$(version_dir docker-context "${server_version:-unreachable-$client_version}")"
    context_index=$((context_index + 1))
    dir="$dir/context-$context_index"
    mkdir -p -- "$dir"
    {
      printf 'context: %s\n' "$context"
      printf 'docker CLI version: %s\n' "${client_version:-unknown}"
      printf 'server version: %s\n' "${server_version:-unreachable}"
      printf 'product identity: unverified; context names and daemon versions do not identify a product\n'
    } | redact >"$dir/identity.txt"
    capture "$dir" docker-version docker --context "$context" version
    capture "$dir" docker-info docker --context "$context" info --format '{{json .}}'
    capture "$dir" docker-context-ls docker context ls --format json
    capture "$dir" docker-context-inspect docker context inspect "$context"
    socket_capture "$dir"
    if [ -n "$events_context" ] && [ "$context" = "$events_context" ]; then
      capture_event_stream "$context" "$dir"
    fi
  done <"$contexts_file"
fi

if command -v podman >/dev/null 2>&1; then
  podman_output="$(timed --stdout-only "$timeout_secs" podman --version 2>/dev/null)" || \
    podman_output=""
  podman_version="$(printf '%s\n' "$podman_output" | awk '{print $3}')"
  rootless="$(timed --stdout-only "$timeout_secs" podman info --format '{{.Host.Security.Rootless}}' \
    2>/dev/null)" || rootless=""
  product=podman-cli
  case "$rootless" in
  true) product=podman-rootless ;;
  false) product=podman-rootful ;;
  esac
  dir="$(version_dir "$product" "$podman_version")"
  capture "$dir" podman-version podman version
  capture "$dir" podman-info podman info --format json
  if [ "${SPIKE_PODMAN_MACHINE_DIRS_SAFE:-}" = yes ] && command -v python3 >/dev/null 2>&1; then
    capture "$dir" machine-list podman machine list --format json
    if timed --stdout-only "$timeout_secs" podman machine list --format json \
      >"$machine_list_raw" 2>/dev/null; then
      python3 - "$machine_list_raw" "$work_root/machine-names" <<'PY'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as source:
    machines = json.load(source)
with open(sys.argv[2], "w", encoding="utf-8") as output:
    for machine in machines:
        name = machine.get("Name")
        provider = machine.get("VMType")
        if isinstance(name, str) and name:
            output.write(name + "\t" + str(provider or "unknown") + "\n")
PY
      machine_index=0
      while IFS="$(printf '\t')" read -r machine provider; do
        [ -n "$machine" ] || continue
        capture_podman_machine_inspect "$dir" "$machine" "$provider"
      done <"$work_root/machine-names"
    else
      printf 'machine inspect skipped: machine list failed\n' | redact >"$dir/machine-inspect.txt"
    fi
  else
    printf '%s\n' 'machine list and inspect skipped: Podman may create runtime, config, and image-cache directories; set SPIKE_PODMAN_MACHINE_DIRS_SAFE=yes only after confirming all such directories for every supported provider already exist.' \
      | redact >"$dir/machine-probes-skipped.txt"
  fi
  socket_capture "$dir"
fi

if command -v nerdctl >/dev/null 2>&1; then
  nerdctl_output="$(timed --stdout-only "$timeout_secs" nerdctl --version 2>/dev/null)" || \
    nerdctl_output=""
  nerdctl_version="$(printf '%s\n' "$nerdctl_output" | awk '{print $3}')"
  dir="$(version_dir nerdctl "$nerdctl_version")"
  capture "$dir" nerdctl-version nerdctl version
  capture "$dir" nerdctl-info nerdctl info
fi

if command -v finch >/dev/null 2>&1; then
  finch_output="$(timed --stdout-only "$timeout_secs" finch --version 2>/dev/null)" || \
    finch_output=""
  finch_version="$(printf '%s\n' "$finch_output" | awk '{print $NF}')"
  dir="$(version_dir finch "$finch_version")"
  capture "$dir" finch-version finch --version
  capture "$dir" finch-vm-status finch vm status
fi

mv -- "$capture_root" "$out/runtimes"
