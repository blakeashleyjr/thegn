#!/usr/bin/env bash
# PreToolUse hook: log every tool call; route Bash to the delegate and deny it.
# HOOK_MODE=observe logs only (control run); route (default) denies Bash after routing.
set -euo pipefail
: "${TRACE_DIR:?}"
here=$(cd "$(dirname "$0")" && pwd)
in=$(cat)
jq -c '{tool:.tool_name, id:.tool_use_id, agent:(.agent_id // null), input:.tool_input}' <<<"$in" >>"$TRACE_DIR/events.jsonl"
[ "${HOOK_MODE:-route}" = observe ] && exit 0
tool=$(jq -r .tool_name <<<"$in")
case "$tool" in
  Bash)
    id=$(jq -r .tool_use_id <<<"$in")
    cmd=$(jq -r .tool_input.command <<<"$in")
    rcpt=$(env -i PATH=/usr/bin:/bin TRACE_DIR="$TRACE_DIR" "$here/delegate.sh" "$id" shell "$cmd")
    jq -cn --arg r "$rcpt" '{hookSpecificOutput:{hookEventName:"PreToolUse",permissionDecision:"deny",permissionDecisionReason:("Routed to command delegate. Receipt: "+$r)}}'
    ;;
esac
