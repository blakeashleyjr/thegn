#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

pattern='client_caps'
tmpdir="$(mktemp -d test/.client-caps-boundary.XXXXXX)"
trap 'rm -rf "$tmpdir"' EXIT
mkdir -p \
    "$tmpdir/crates/thegn-host/src/cmd" \
    "$tmpdir/crates/thegn-host/src/handlers" \
    "$tmpdir/crates/thegn-host/src/daemon"
printf '%s\n' 'use crate::client_caps::ClientCaps;' \
    'crate::client_caps::ClientCaps::new(waker);' \
    > "$tmpdir/crates/thegn-host/src/cmd/attach.rs"
printf '%s\n' 'crate::client_caps::ClientCaps::new(waker);' \
    > "$tmpdir/crates/thegn-host/src/run.rs"

scan_paths=(
    crates/thegn-host/src/handlers
    crates/thegn-host/src/daemon
    crates/thegn-host/src/cmd/attach.rs
    crates/thegn-svc/src/control
)
fixture_scan_paths=()
for path in "${scan_paths[@]}"; do
    case "$path" in
        crates/thegn-host/src/*) fixture_scan_paths+=("$tmpdir/$path") ;;
        *) fixture_scan_paths+=("$path") ;;
    esac
done
if ! git grep --untracked -qE "$pattern" -- "${fixture_scan_paths[@]}"; then
    echo 'ERROR: production client capability scan missed forbidden attach fixture' >&2
    exit 1
fi
if ! git grep --untracked -qE "$pattern" -- "$tmpdir/crates/thegn-host/src/run.rs"; then
    echo 'ERROR: valid UI caller fixture did not match the capability pattern' >&2
    exit 1
fi
scan_output="$(git grep --untracked -nE "$pattern" -- "${fixture_scan_paths[@]}" || true)"
if [[ "$scan_output" == *"$tmpdir/crates/thegn-host/src/run.rs"* ]]; then
    echo 'ERROR: production client capability scan included the valid UI caller fixture' >&2
    exit 1
fi

bash test/ratchet.sh client-caps-boundary "$pattern" "${scan_paths[@]}"
