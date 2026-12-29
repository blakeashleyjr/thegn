#!/usr/bin/env bash
# Focused regression for sequential replay, concurrent replay, and re-entry refusal.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd -P)
for dependency in bash jq flock; do
  command -v "$dependency" >/dev/null || {
    echo "missing dependency: $dependency" >&2; exit 2
  }
done
trace_dir=$(mktemp -d)
trap 'rm -rf -- "$trace_dir"' EXIT
export TRACE_DIR=$trace_dir
export PATH="$(dirname "$(command -v bash)"):$(dirname "$(command -v jq)"):$(dirname "$(command -v flock)"):$PATH"

first=$(FIXTURE_REENTER=1 "$here/delegate.sh" replay shell 'echo safe')
second=$("$here/delegate.sh" replay shell 'echo safe')
[[ $first == "$second" ]]
[[ $(wc -l <"$TRACE_DIR/receipts.jsonl") -eq 1 ]]

rm -f -- "$TRACE_DIR/receipts.jsonl" "$TRACE_DIR/receipts.jsonl.lock"
"$here/delegate.sh" parallel shell 'echo safe' >"$TRACE_DIR/one.out" &
"$here/delegate.sh" parallel shell 'echo safe' >"$TRACE_DIR/two.out" &
wait
[[ $(wc -l <"$TRACE_DIR/receipts.jsonl") -eq 1 ]]
[[ $(cat "$TRACE_DIR/one.out") == "$(cat "$TRACE_DIR/two.out")" ]]

if THEGN_DELEGATE_DEPTH=1 "$here/delegate.sh" recursion shell 'echo safe'; then
  echo 're-entry was not refused' >&2
  exit 1
fi
echo 'sequential replay, concurrent replay, and recursion guard verified'
