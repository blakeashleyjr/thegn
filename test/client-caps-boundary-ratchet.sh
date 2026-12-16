#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

pattern='client_caps'
tmpdir="$(mktemp -d)"
trap 'rm -rf "$tmpdir"' EXIT

# Positive control: the same import/call forms rejected in production paths are
# recognized when placed in a forbidden fixture.
printf '%s\n' 'use crate::client_caps::ClientCaps;' > "$tmpdir/forbidden.rs"
printf '%s\n' 'crate::client_caps::ClientCaps::new(waker);' >> "$tmpdir/forbidden.rs"
if ! grep -qE "$pattern" "$tmpdir/forbidden.rs"; then
    echo 'ERROR: client capability boundary fixture did not match' >&2
    exit 1
fi

# UI use is expected and remains outside the forbidden source roots.
if ! grep -qE 'crate::client_caps::ClientCaps::new' crates/thegn-host/src/run.rs; then
    echo 'ERROR: expected UI-owned client capability caller is missing' >&2
    exit 1
fi

bash test/ratchet.sh client-caps-boundary "$pattern" \
    crates/thegn-host/src/handlers \
    crates/thegn-host/src/daemon \
    crates/thegn-svc/src/control
