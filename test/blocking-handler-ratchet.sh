#!/usr/bin/env bash
# Event-loop-facing handler code must not grow direct filesystem or subprocess I/O.
# Worker entry points such as task_output::ensure_task_output_dir and
# cast_export::export_recording are intentionally outside these checked regions.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
changes="$root/crates/thegn-host/src/handlers/panel_changes.rs"
task_output="$root/crates/thegn-host/src/handlers/task_output.rs"
pattern='std::fs::|Command::new|\.output\(\)|\.is_dir\(\)|\.exists\(\)'
if grep -nE "$pattern" "$changes"; then
    echo 'ERROR: blocking filesystem or subprocess call in panel_changes event handler'
    exit 1
fi
if sed -n '/fn task_output_dir()/,/^}/p' "$task_output" | grep -nE "$pattern"; then
    echo 'ERROR: task_output_dir must stay a pure path lookup; filesystem work belongs in ensure_task_output_dir worker'
    exit 1
fi
