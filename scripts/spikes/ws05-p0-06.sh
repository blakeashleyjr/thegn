#!/usr/bin/env bash
# WS05-P0-06 — Seatbelt primitive cases. The probes live with the other on-device
# Mac cases in test/macos/cases/seatbelt-primitives.sh (THE-2104); this entry point
# keeps the spike programme's `scripts/spikes/<item>.sh OUTDIR` contract.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
exec bash "$here/../../test/macos/cases/seatbelt-primitives.sh" "$@"
