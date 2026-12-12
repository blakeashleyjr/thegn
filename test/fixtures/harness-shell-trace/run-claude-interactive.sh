#!/usr/bin/env bash
# Interactive (TUI) Claude Code trace through tmux, same hook and delegate as run-claude.sh.
# Usage: run-claude-interactive.sh  (prints tool calls + receipts)
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
OUT=${OUT:-$(mktemp -d)}; export TRACE_DIR="$OUT/interactive"; mkdir -p "$TRACE_DIR"
: >"$TRACE_DIR/events.jsonl"; : >"$TRACE_DIR/receipts.jsonl"
work=$(mktemp -d); git -C "$work" init -q; echo seed >"$work/seed.txt"
settings="$TRACE_DIR/settings.json"
jq -n --arg h "$here/hook.sh" '{hooks:{PreToolUse:[{matcher:"*",hooks:[{type:"command",command:$h}]}]}}' >"$settings"
s=trace-$$
tmux new-session -d -s "$s" -x 140 -y 40 -c "$work" \
  "TRACE_DIR='$TRACE_DIR' HOOK_MODE=${HOOK_MODE:-route} claude --settings '$settings' --permission-mode acceptEdits"
trap 'tmux kill-session -t "$s" 2>/dev/null || true' EXIT
sleep 10
# Dismiss first-run notices until the prompt box shows (trust dialog defaults to "No, exit").
for _ in 1 2 3 4 5 6; do
  pane=$(tmux capture-pane -t "$s" -p)
  if grep -q 'Yes, I trust this folder' <<<"$pane"; then tmux send-keys -t "$s" Down C-m; sleep 5
  elif grep -qi 'press enter' <<<"$pane"; then tmux send-keys -t "$s" C-m; sleep 5
  else break; fi
done
tmux send-keys -t "$s" 'Use the Bash tool exactly once to run: /bin/echo interactive-abs' Enter
for _ in $(seq 1 45); do [ -s "$TRACE_DIR/events.jsonl" ] && break; sleep 2; done
# Wait for the turn to finish, then use the TUI "!" shell escape (runs outside the model tool pipeline).
for _ in $(seq 1 30); do tmux capture-pane -t "$s" -p | grep -q 'done [0-9:]* [AP]M' && break; sleep 2; done
tmux send-keys -t "$s" "!touch '$work/bang-ran'" Enter; sleep 6
if [ -e "$work/bang-ran" ]; then echo "bang-escape: EXECUTED locally, hook events: $(wc -l <"$TRACE_DIR/events.jsonl") (expected 1 = only the model call)"; else echo "bang-escape: did not run"; fi
echo "tool calls:"; jq -c '{tool,input}' "$TRACE_DIR/events.jsonl" | cut -c1-200
echo "receipts:"; cut -c1-240 "$TRACE_DIR/receipts.jsonl"
echo "pane tail:"; tmux capture-pane -t "$s" -p | grep -v '^\s*$' | tail -12
