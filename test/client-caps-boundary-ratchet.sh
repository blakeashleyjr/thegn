#!/usr/bin/env bash
# Client-local capabilities stay out of control handlers and daemon/event ingress.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

pattern='(use[[:space:]]+crate::client_caps|crate::client_caps::(ClientCaps|PerfHandle))'
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

cat >"$tmp/forbidden-import.rs" <<'EOF'
use crate::client_caps::ClientCaps;
EOF
cat >"$tmp/forbidden-call.rs" <<'EOF'
crate::client_caps::PerfHandle::take_latest(handle);
EOF
cat >"$tmp/valid-ui.rs" <<'EOF'
client_caps.perf(&config, relation);
EOF

grep -Eq "$pattern" "$tmp/forbidden-import.rs"
grep -Eq "$pattern" "$tmp/forbidden-call.rs"
if grep -Eq "$pattern" "$tmp/valid-ui.rs"; then
    echo "ERROR: client capability fixture does not distinguish UI caller" >&2
    exit 1
fi

if git grep --untracked -nE "$pattern" -- \
    crates/thegn-host/src/handlers \
    crates/thegn-host/src/daemon \
    crates/thegn-host/src/automation_events.rs \
    crates/thegn-host/src/sandbox_events.rs; then
    echo "ERROR: client capabilities referenced from control or incoming event code" >&2
    exit 1
fi

if ! grep -Eq 'client_caps\.perf\(' crates/thegn-host/src/run.rs; then
    echo "ERROR: valid UI capability caller is missing" >&2
    exit 1
fi
