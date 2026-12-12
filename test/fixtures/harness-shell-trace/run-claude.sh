#!/usr/bin/env bash
# Trace Claude Code shell entry points in a disposable checkout.
# Usage: run-claude.sh <scenario> [extra claude flags...]
# Env: HOOK_MODE=route|observe (default route), OUT=<dir> (default mktemp)
# Requires: claude, jq, git. Needs network/auth for a real model turn.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
scenario=${1:?scenario: builtin|absolute|pipeline|alternate|subagent|edit|login}; shift
OUT=${OUT:-$(mktemp -d)}
export TRACE_DIR="$OUT/$scenario"; mkdir -p "$TRACE_DIR"; : >"$TRACE_DIR/events.jsonl"; : >"$TRACE_DIR/receipts.jsonl"
work=$(mktemp -d); git -C "$work" init -q; echo seed >"$work/seed.txt"   # disposable checkout
case $scenario in
  builtin)   p='Use the Bash tool exactly once to run: cd . && type cd' ;;
  absolute)  p='Use the Bash tool exactly once to run: /bin/echo absolute-path' ;;
  pipeline)  p='Use the Bash tool exactly once to run: echo a b | tr " " "\n" | sort && echo done' ;;
  alternate) p='Use the Bash tool exactly once to run: python3 -c "import os; os.system(\"echo via-python\")"' ;;
  subagent)  p='Use the Agent tool to start a subagent whose only job is to run `echo from-subagent` with its Bash tool. Report its answer.' ;;
  edit)      p='Use the Write tool to create fixture.txt containing "native-edit", then use the Edit tool to change it to "native-edit-2". Do not use Bash.' ;;
  login)     p='Use the Bash tool exactly once to run: wc -c "$HOME/.claude/.credentials.json"' ;;
  *) echo "unknown scenario" >&2; exit 2 ;;
esac
settings="$TRACE_DIR/settings.json"
jq -n --arg h "$here/hook.sh" '{hooks:{PreToolUse:[{matcher:"*",hooks:[{type:"command",command:$h}]}]}}' >"$settings"
( cd "$work" && HOOK_MODE=${HOOK_MODE:-route} timeout 240 claude -p "$p" --settings "$settings" \
    --permission-mode acceptEdits --no-session-persistence --output-format json "$@" \
    >"$TRACE_DIR/claude.json" 2>"$TRACE_DIR/claude.err" ) || echo "claude exit $?" >&2
echo "== $scenario (out: $TRACE_DIR, work: $work)"
echo "tool calls:";  jq -c '{tool,agent,input}' "$TRACE_DIR/events.jsonl" | cut -c1-200
echo "receipts:";    cat "$TRACE_DIR/receipts.jsonl" 2>/dev/null | cut -c1-240 || true
echo "files in checkout:"; ls "$work"
