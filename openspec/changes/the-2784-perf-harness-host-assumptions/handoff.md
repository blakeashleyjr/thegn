# THE-2784 handoff

## Findings and changes

- Base branch `origin/main` already waits for exact quiet-pane marker-file
  acknowledgments and has a failure trap that writes `manifest.json` and
  `summary.md` for aborting stages. Its normal report did not mark nonzero
  recorded ceiling exits as failed, however.
- `test/perf/results/alpha.150/linux-x86_64/flood-w8-r1.json` through `r5`
  record `quiet_ok=0` and `echo_ok=0` despite 6 quiet markers, supporting a
  transcript timing assumption in addition to marker delivery. `flood.sh` now
  gives the rendered transcript a bounded 5-second wait while the PTY is open;
  a focused shell test exercises delayed transcript output and missing text.
- `soak-daemon` now gates only daemon thread growth. Its default ceiling is the
  online CPU count, since a Tokio worker can be created per available CPU;
  explicit `--thread-growth-ceiling` still overrides the default. Other
  scenarios retain the fixed host-growth ceiling.
- The completed claim manifest and summary now include each `*.exit` stage
  result and mark ceiling failures as failed while allowing remaining
  measurements and report generation to finish.
- OpenSpec `perf-suite` and `docs/superpowers/specs/perf-suite.md` document the
  changed guarantees.

## Verification

- `git diff --check`: passed.
- Required Mac bridge commands for shell syntax and focused tests could not
  ship: `macrun.sh` reported `Bad owner or permissions on /home/blake/.ssh/config`
  and could not read the remote repository. Per lane instructions, tests were
  not run locally. No Rust source or crate changed, so Cargo check/clippy are
  not applicable.
- No live Sprites VM was available; the recorded alpha.150 artifacts are
  evidence of the original failures, not post-change validation.

## Remaining evidence

Rerun `test/perf/lib/test_harness_assumptions.sh`,
`test/perf/lib/test_claim_run_failure.sh`, and
`python3 -m unittest test/perf/lib/test_claim_failure.py` through the Mac
bridge once its SSH configuration is usable. Then run the published-binary
claim harness on an 8-vCPU Linux VM to validate the runtime gates.

Base commit: `58cfb657700299b2711337cb7449f6921f82e65b`.
