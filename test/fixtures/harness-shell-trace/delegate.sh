#!/usr/bin/env bash
# Harmless local command delegate (stub command authority).
# Usage: delegate.sh <idempotency-key> <shape> <command...>
# Records ONE receipt per idempotency key and never executes the command.
# Runs with a scrubbed environment: it must not see harness credentials.
set -euo pipefail
key=$1 shape=$2; shift 2
cmd=$*
: "${TRACE_DIR:?}"
receipts="$TRACE_DIR/receipts.jsonl"
touch "$receipts"
# Recursion guard: the delegate itself must never be re-entered.
if [ "${THEGN_DELEGATE_DEPTH:-0}" -ge 1 ]; then
  echo '{"error":"recursion"}' >&2; exit 3
fi
# Idempotent: a retried key returns the existing receipt.
if existing=$(jq -c --arg k "$key" 'select(.key==$k)' "$receipts" | head -n1) && [ -n "$existing" ]; then
  echo "$existing"; exit 0
fi
leaked=$(env | grep -ciE '^(ANTHROPIC|CLAUDE|OPENAI|CODEX)[A-Z_]*=' || true)
jq -cn --arg k "$key" --arg s "$shape" --arg c "$cmd" --argjson leaked "$leaked" \
  '{receipt:("rcpt-"+$k), key:$k, shape:$s, command:$c, executed:false, delegate_env_credential_vars:$leaked}' \
  | tee -a "$receipts"
