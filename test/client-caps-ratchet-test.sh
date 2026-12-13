#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

pattern='crate::client_caps|client_caps::'
control='test/fixtures/client_caps_ratchet/control.rs'
ui='test/fixtures/client_caps_ratchet/ui.rs'

if ! grep -Eq "$pattern" "$control"; then
  echo 'ERROR: forbidden import fixture did not match the client-caps ratchet' >&2
  exit 1
fi
if ! grep -Eq "$pattern" "$ui"; then
  echo 'ERROR: valid UI caller fixture did not exercise the ratchet pattern' >&2
  exit 1
fi
if ! grep -Fq 'ClientCaps::new()' "$ui"; then
  echo 'ERROR: valid UI caller fixture does not contain a capability call' >&2
  exit 1
fi
