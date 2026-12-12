#!/usr/bin/env bash
# PreToolUse hook: log every tool call; route Bash to the delegate and deny it.
set -euo pipefail
: "${TRACE_DIR:?}"
here=$(cd "$(dirname "$0")" && pwd)
jq_bin=$(command -v jq)
env_bin=$(command -v env)
in=$(cat)
"$jq_bin" -c '{tool:.tool_name, id:.tool_use_id, input:.tool_input}' \
  <<<"$in" >>"$TRACE_DIR/attempts.jsonl"

if [[ ${HOOK_FAIL_AT:-} == event ]]; then
  printf '%s\n' 'injected event log failure' >&2
  exit 1
fi
"$jq_bin" -c '{tool:.tool_name, id:.tool_use_id, agent:(.agent_id // null), input:.tool_input}' \
  <<<"$in" >>"$TRACE_DIR/events.jsonl"

[[ ${HOOK_MODE:-route} == observe ]] && exit 0
tool=$("$jq_bin" -r .tool_name <<<"$in")
case $tool in
  Bash)
    id=$("$jq_bin" -r .tool_use_id <<<"$in")
    cmd=$("$jq_bin" -r .tool_input.command <<<"$in")
    if [[ ${HOOK_FAIL_AT:-} == delegate ]]; then
      printf '%s\n' 'injected delegate launch failure' >&2
      exit 1
    fi
    rcpt=$("$env_bin" -i PATH="$FIXTURE_PATH" TRACE_DIR="$TRACE_DIR" \
      FIXTURE_REENTER="${FIXTURE_REENTER:-0}" "$here/delegate.sh" "$id" shell "$cmd")
    if [[ ${HOOK_FAIL_AT:-} == receipt ]]; then
      printf '%s\n' 'injected receipt generation failure' >&2
      exit 1
    fi
    "$jq_bin" -cn --arg id "$id" --arg r "$rcpt" \
      '{hookSpecificOutput:{hookEventName:"PreToolUse",permissionDecision:"deny",permissionDecisionReason:("Routed tool-use "+$id+" to command delegate. Receipt: "+$r)}}' \
      | tee /dev/stderr
    "$jq_bin" -cn --arg id "$id" --arg r "$("$jq_bin" -r .receipt <<<"$rcpt")" \
      '{id:$id,decision:"deny",receipt:$r}' >>"$TRACE_DIR/decisions.jsonl"
    ;;
esac
