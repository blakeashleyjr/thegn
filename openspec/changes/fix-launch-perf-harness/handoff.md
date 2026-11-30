# THE-2811 handoff

## Changes

- `test/perf/flood.sh` now waits for a per-pane shell readiness file before
  starting each flood command and before sending markers to the quiet pane.
  The alpha.150 Linux 32-worktree runs recorded
  exactly 14,212 bytes while all 25 rollups reported only about 2.6 KB/s; this
  is consistent with typing flood commands before pane shells were ready. The
  readiness probe makes startup ordering explicit and prevents an idle run from
  being reported as a flood measurement.
- Flood switch defaults are 60 worktree switches and 60 tab switches (120
  requested events; alpha.150 recorded 63 total samples).
- Failed quiet-pane gates print the target pane, first missing marker when the
  file acknowledgment failed, and the actual and expected marker histories.
- `test/perf/claim-run.sh` stops the daemon through its isolated state and
  runtime directories on exit. It records `flood.exit`, substitutes an explicit
  empty-measurement record if flood produced no JSON, and writes the manifest
  and summary with the flood gate result.
- `openspec/specs/perf-suite/spec.md` records the harness behavior.

No latency or resource ceilings changed. Rust source and dependencies were not
changed.

## Verification

- `bash -n test/perf/claim-run.sh test/perf/flood.sh test/perf/cpu-sample.sh`:
  passed.
- `shellcheck test/perf/claim-run.sh test/perf/flood.sh test/perf/cpu-sample.sh`:
  passed.
- `git diff --check`: passed.
- Mac bridge `bash test/perf/lib/test_claim_run_failure.sh`: blocked before
  shipping changes. `macrun.sh` reported `Bad owner or permissions on
  /home/blake/.ssh/config` and could not read the Mac remote repository. No
  cargo command was run locally; this change modifies shell scripts and OpenSpec
  only.
- The issue's `just agent-context THE-2811` lookup reported that the issue was
  outside its active inventory and could not be loaded from Linear. AgentMemory
  tools are not exposed in this session; this handoff records the evidence.

## Remaining evidence

Run the flood harness against a published release on Linux and macOS after the
Mac bridge and tracker service are reachable. Confirm the quiet-pane gate passes
and the 32-worktree run sustains flood output; the retained alpha.150 artifacts
show the failure pattern but do not include pane-level raw transcripts.

Base commit: `9125ae8725070e78a0531ec07aa7c52afccd127e`.
