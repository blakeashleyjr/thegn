#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

pattern='(^|[^[:alnum:]_])client_caps([^[:alnum:]_]|$)'
control='test/fixtures/client_caps_ratchet/control.rs'
dispatch='test/fixtures/client_caps_ratchet/dispatch.rs'
ui='test/fixtures/client_caps_ratchet/ui.rs'
forbidden_paths=(
  crates/thegn-host/src/handlers
  crates/thegn-host/src/daemon
  crates/thegn-host/src/plugins/feed_hub.rs
)

# Run the same zero-match gate wired into `just ratchets`.
bash test/ratchet.sh client-caps "$pattern" "${forbidden_paths[@]}"

expect_forbidden() {
  local path="$1"
  if bash test/ratchet.sh client-caps "$pattern" "$path" >/dev/null 2>&1; then
    echo "ERROR: client-caps gate accepted forbidden fixture $path" >&2
    exit 1
  fi
}

expect_forbidden "$control"
expect_forbidden "$dispatch"

if ! grep -Eq "$pattern" "$ui"; then
  echo 'ERROR: allowed UI fixture does not exercise a client capability caller' >&2
  exit 1
fi
if ! grep -Fq 'ClientCaps::new()' "$ui"; then
  echo 'ERROR: allowed UI fixture does not contain the typed UI owner call' >&2
  exit 1
fi

# The valid caller is deliberately outside the forbidden-path scan.
for path in "${forbidden_paths[@]}"; do
  if [[ "$ui" == "$path" || "$ui" == "$path/"* ]]; then
    echo 'ERROR: valid UI caller was placed inside a forbidden path' >&2
    exit 1
  fi
done
