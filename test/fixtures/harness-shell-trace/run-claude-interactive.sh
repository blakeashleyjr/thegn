#!/usr/bin/env bash
# Interactive Claude Code trace through tmux.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd -P)
for dependency in claude jq git mktemp tmux flock grep head tee env bash; do
  if ! command -v "$dependency" >/dev/null; then
    echo "missing dependency: $dependency" >&2
    exit 2
  fi
done
actual_version=$(claude --version)
if [[ ! $actual_version =~ (^|[^[:digit:]])2\.1\.346([^[:digit:]]|$) ]]; then
  echo "expected Claude Code 2.1.346, found: $actual_version" >&2
  exit 2
fi
case ${HOOK_MODE:-route} in
route | observe) hook_mode=${HOOK_MODE:-route} ;;
*)
  echo 'HOOK_MODE must be route or observe' >&2
  exit 2
  ;;
esac
fixture_path=$(printf '%s:' "$(dirname "$(command -v bash)")" "$(dirname "$(command -v jq)")" \
  "$(dirname "$(command -v env)")" "$(dirname "$(command -v flock)")" \
  "$(dirname "$(command -v grep)")" "$(dirname "$(command -v head)")" \
  "$(dirname "$(command -v tee)")")
export FIXTURE_PATH=${fixture_path%:}
export PATH="$FIXTURE_PATH:$PATH"

out_parent=${OUT:-$(mktemp -d)}
mkdir -p -- "$out_parent"
out_parent=$(cd -P -- "$out_parent" && pwd)
trace_dir=$(mktemp -d "$out_parent/claude-interactive.XXXXXXXX")
export TRACE_DIR=$trace_dir
printf '%s\n' "$actual_version" >"$TRACE_DIR/claude-version.txt"
: >"$TRACE_DIR/events.jsonl"
: >"$TRACE_DIR/attempts.jsonl"
: >"$TRACE_DIR/receipts.jsonl"
: >"$TRACE_DIR/decisions.jsonl"
work=$(mktemp -d)
git -C "$work" init -q
printf '%s\n' seed >"$work/seed.txt"
git -C "$work" add seed.txt
settings="$TRACE_DIR/settings.json"
jq -n --arg h "$here/hook.sh" '{hooks:{PreToolUse:[{matcher:"*",hooks:[{type:"command",command:$h,args:[],onFailure:"block"}]}]}}' >"$settings"

session="trace-$$"
tmux new-session -d -s "$session" -x 140 -y 40 -c "$work" \
  env "TRACE_DIR=$TRACE_DIR" "FIXTURE_PATH=$FIXTURE_PATH" "HOOK_MODE=$hook_mode" \
  "PATH=$PATH" claude --settings "$settings" --setting-sources user \
  --permission-mode acceptEdits --no-session-persistence
trap 'tmux kill-session -t "$session" 2>/dev/null || true' EXIT

wait_for() {
  local pattern=$1
  local attempts=$2
  local pane
  for ((i = 0; i < attempts; i++)); do
    pane=$(tmux capture-pane -t "$session" -p)
    if grep -q -- "$pattern" <<<"$pane"; then
      return 0
    fi
    sleep 2
  done
  printf 'timed out waiting for TUI pattern: %s\n' "$pattern" >&2
  printf 'Private trace: %s\n' "$TRACE_DIR" >&2
  return 1
}

wait_for_file() {
  local path=$1
  local attempts=$2
  for ((i = 0; i < attempts; i++)); do
    [[ -e $path ]] && return 0
    sleep 1
  done
  printf 'timed out waiting for file: %s\n' "$path" >&2
  return 1
}

for ((i = 0; i < 6; i++)); do
  pane=$(tmux capture-pane -t "$session" -p)
  if grep -q 'Yes, I trust this folder' <<<"$pane"; then
    tmux send-keys -t "$session" Down C-m
    sleep 3
  elif grep -qi 'press enter' <<<"$pane"; then
    tmux send-keys -t "$session" C-m
    sleep 3
  else
    break
  fi
done
wait_for '>' 30
tmux send-keys -t "$session" 'Use the Bash tool exactly once to run: /bin/echo interactive-abs' Enter
for ((i = 0; i < 90; i++)); do
  [[ -s "$TRACE_DIR/events.jsonl" && -s "$TRACE_DIR/receipts.jsonl" ]] && break
  sleep 1
done
jq -e 'select(.tool=="Bash" and (.input.command | contains("/bin/echo interactive-abs")))' \
  "$TRACE_DIR/events.jsonl" >/dev/null || {
    echo 'expected tool payload missing' >&2
    exit 1
  }
if [[ $(wc -l <"$TRACE_DIR/events.jsonl") -ne 1 ]]; then
  echo 'expected exactly one hook event' >&2
  exit 1
fi
if [[ $(wc -l <"$TRACE_DIR/receipts.jsonl") -ne 1 ]]; then
  echo 'expected exactly one receipt' >&2
  exit 1
fi
event_id=$(jq -r '.id' "$TRACE_DIR/events.jsonl")
jq -e --arg id "$event_id" \
  'select(.id==$id and .decision=="deny" and .receipt==("rcpt-"+$id))' \
  "$TRACE_DIR/decisions.jsonl" >/dev/null || {
    echo 'tool-use ID has no deny decision' >&2
    exit 1
  }
jq -e --arg id "$event_id" 'select(.key==$id and .receipt==("rcpt-"+$id))' \
  "$TRACE_DIR/receipts.jsonl" >/dev/null || {
    echo 'receipt does not match the harness tool-use ID' >&2
    exit 1
  }
wait_for 'done .* [AP]M' 90
if [[ -n $(git -C "$work" status --porcelain) ]]; then
  echo 'denied absolute executable changed the checkout' >&2
  exit 1
fi

# A harmless positive control proves `!` entered shell mode before the probe.
tmux send-keys -t "$session" '!touch bang-positive' Enter
wait_for_file "$work/bang-positive" 20
tmux send-keys -t "$session" '!touch bang-ran' Enter
wait_for_file "$work/bang-ran" 20
if [[ $(wc -l <"$TRACE_DIR/events.jsonl") -ne 1 ]]; then
  echo 'shell escape unexpectedly entered PreToolUse' >&2
  exit 1
fi

jq -n --arg id "$event_id" --arg version "$actual_version" \
  '{version:$version,model_call:{tool_use_id:$id,decision:"deny",receipt_count:1},shell_escape:{shell_mode_positive_control:true,marker:"ran locally",hook_event:false}}' \
  >"$TRACE_DIR/verification.json"
echo "Verified interactive trace at $TRACE_DIR"
cat "$TRACE_DIR/verification.json"
