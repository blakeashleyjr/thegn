#!/usr/bin/env bash
# Harmless local command delegate (stub command authority).
# Usage: delegate.sh <tool-use-id> <shape> <command...>
set -euo pipefail
key=$1
shape=$2
shift 2
cmd=$*
: "${TRACE_DIR:?}"
receipts="$TRACE_DIR/receipts.jsonl"

if [[ ${THEGN_DELEGATE_DEPTH:-0} -ge 1 ]]; then
  echo '{"error":"recursion"}' >&2
  exit 3
fi

# Invoke the fixture delegate recursively once to prove its depth guard works.
if [[ ${FIXTURE_REENTER:-0} == 1 ]]; then
  if THEGN_DELEGATE_DEPTH=1 "$0" "$key" "$shape" "$cmd"; then
    echo 'recursion guard failed' >&2
    exit 4
  fi
fi

touch "$receipts"
leaked=$(env | grep -ciE '^(ANTHROPIC|CLAUDE|OPENAI|CODEX)[A-Z_]*=' || true)
exec {lock_fd}>"$receipts.lock"
flock "$lock_fd"
if existing=$(jq -c --arg k "$key" 'select(.key==$k)' "$receipts" | head -n1) \
  && [[ -n $existing ]]; then
  printf '%s\n' "$existing"
  exit 0
fi
jq -cn --arg k "$key" --arg s "$shape" --arg c "$cmd" --argjson leaked "$leaked" \
  '{receipt:("rcpt-"+$k), key:$k, shape:$s, command:$c, executed:false, delegate_env_credential_vars:$leaked}' \
  | tee -a "$receipts"
