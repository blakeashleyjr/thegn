#!/usr/bin/env bash
# Client-local capabilities stay out of control handlers and daemon/event ingress.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

pattern='(client_caps[[:space:]]*::|crate[[:space:]]*::[[:space:]]*\{[^}]*client_caps|ClientCaps|PerfHandle)'
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

cat >"$tmp/forbidden-import.rs" <<'EOF'
use crate::client_caps::ClientCaps;
EOF
cat >"$tmp/forbidden-grouped-import.rs" <<'EOF'
use crate::{client_caps::ClientCaps, monitor_sampler::Mode};
EOF
cat >"$tmp/forbidden-call.rs" <<'EOF'
crate::client_caps::PerfHandle::take_latest(handle);
EOF
cat >"$tmp/valid-ui.rs" <<'EOF'
client_caps.perf(&config, relation);
EOF

for fixture in "$tmp/forbidden-import.rs" \
  "$tmp/forbidden-grouped-import.rs" \
  "$tmp/forbidden-call.rs"; do
  if ! grep -Eq "$pattern" "$fixture"; then
    echo "ERROR: forbidden capability fixture escaped the boundary scan: $fixture" >&2
    exit 1
  fi
done
if grep -Eq "$pattern" "$tmp/valid-ui.rs"; then
  echo "ERROR: valid UI fixture was classified as a forbidden capability path" >&2
  exit 1
else
  status=$?
  if [[ $status -ne 1 ]]; then
    echo "ERROR: failed to scan valid UI fixture (grep status $status)" >&2
    exit "$status"
  fi
fi
if ! grep -Eq 'client_caps\.perf\(' "$tmp/valid-ui.rs"; then
  echo "ERROR: valid UI fixture does not contain a capability reference" >&2
  exit 1
fi

scan_paths=(
  crates/thegn-host/src/handlers
  crates/thegn-host/src/daemon
  crates/thegn-host/src/automation_events.rs
  crates/thegn-host/src/sandbox_events.rs
)
set +e
scan_output="$(git grep --untracked -nE "$pattern" -- "${scan_paths[@]}" 2>&1)"
scan_status=$?
set -e
if [[ $scan_status -gt 1 ]]; then
  printf '%s\n' "$scan_output" >&2
  exit "$scan_status"
fi
if [[ $scan_status -eq 0 ]]; then
  printf '%s\n' "$scan_output" >&2
  echo "ERROR: client capabilities referenced from control or daemon code" >&2
  exit 1
fi

if ! grep -Fq '            match kind {' crates/thegn-host/src/run.rs \
  || ! grep -Fq 'RefreshKind::MainRefMoved' crates/thegn-host/src/run.rs; then
  echo "ERROR: incoming refresh dispatch markers are missing" >&2
  exit 1
fi
set +e
ingress_output="$(sed -n '/^            match kind {/,/RefreshKind::MainRefMoved/p' \
  crates/thegn-host/src/run.rs | grep -nE "$pattern")"
ingress_status=$?
set -e
if [[ $ingress_status -gt 1 ]]; then
  echo "ERROR: failed to scan incoming refresh dispatch (grep status $ingress_status)" >&2
  exit "$ingress_status"
fi
if [[ $ingress_status -eq 0 ]]; then
  printf '%s\n' "$ingress_output" >&2
  echo "ERROR: client capabilities referenced from incoming refresh dispatch" >&2
  exit 1
fi

if ! grep -Eq 'client_caps\.perf\(' crates/thegn-host/src/run.rs; then
  echo "ERROR: valid UI capability caller is missing" >&2
  exit 1
fi
