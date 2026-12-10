# THE-3097 build gate report

## Clippy

No clippy diagnostics were included in the supplied gate output.

## Failing tests and smoke checks

The supplied `Failing tests` and `Panic messages` sections are empty. The reported failures are in the new smoke checks below. The lane commits (`8c94be6073`, `be021045f9`) change only `crates/thegn-host/src/hydrate.rs` and `crates/thegn-host/src/hydrate_tests.rs`; they do not change `test/smoke.sh`, the sweep implementation, the land implementation, or the merge/drain implementation. I checked that the smoke and land paths are unchanged from `tg/lanes-trial`.

| Gate failure group | Cause and fix |
| --- | --- |
| Docker ownership/query checks: no installed runtime, mount at worktree (with and without `--force`), nonzero response, garbage response, hang, unrelated mounts, and garbage output on the clock alone | These checks exercise sweep/runtime ownership behavior, outside this lane's changed files. The output includes `Nothing to sweep.` for these cases. The supplied log does not establish the underlying runtime/daemon cause. No change made here. |
| Manual land persistence: exact fold OID and target, second manual land preserving the row/clock, recreating a missing row from `UpToDate`, landed row as the grace clock, and refusal naming the dev channel | These checks exercise land state and refusal behavior, outside this lane's changed files. Several commands report that the command could not complete. The supplied log does not establish the underlying daemon/state cause. No change made here. |
| Sweep: force removal with ignored build state, retained branch cleanup hold | These checks exercise sweep/queue cleanup behavior, outside this lane's changed files. The explicit queue dismissal check passed. No change made here. |
| Merge drain and default-config integration advancing the target | These checks exercise merge/integration behavior, outside this lane's changed files. No change made here. |

The lane change addresses the hydration test flake: the positive assertions in `local_repo_presence_recognizes_nested_worktrees_and_plain_directories` now bound each scan to its own fixture root. The negative fixture retains an outer `.git` marker, proving that the bounded scan stops before it. Production `local_repo_presence` still scans ancestors without a test boundary. The test helper signature was also formatted to match rustfmt.

## Verification and open question

No build, test, `cargo`, `just`, `nix`, or `rustc` command was run, as requested. The gate output contains no hydration failure. The review notes that `/tmp/.git` may have caused the original unbounded test to pass for the wrong reason, but its creator was not identified; the lane's fixture-local boundaries remove that dependency. The Docker and daemon failures remain unattributed from the supplied output and need investigation in their owning lane.

## Lane references

- Fix commit: `be021045f9` — `crates/thegn-host/src/hydrate.rs`, `crates/thegn-host/src/hydrate_tests.rs`.
- Fixture setup commit: `8c94be6073` — same source paths.
