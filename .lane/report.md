# THE-229 central gate report

## Clippy

No Clippy errors were reported.

## Failing nextest test

- `thegn-host::bin/thegn hydrate::tests::local_repo_presence_recognizes_nested_worktrees_and_plain_directories` failed its first assertion (`!local_repo_presence(&nested)`). This test and `hydrate.rs` are unchanged by this lane. The probe deliberately walks from the supplied directory through every ancestor looking for `.git`; a temporary directory created beneath a Git checkout is therefore recognized as inside that checkout. The failure is consistent with the test's temporary-directory assumption not holding in the gate environment. No fix was made because it is unrelated to this documentation-only lane; verify the gate's temp directory placement before changing the fixture or probe.

## New smoke failures

The lane diff contains only `delivery/index.json`, `delivery/issues.json`, and OpenSpec documents. It changes no Rust, shell, smoke-test, or test-fixture files. The smoke assertions listed below are in the unchanged `test/smoke.sh`, so this lane cannot have caused their runtime behavior.

- The sweep selection/collection group failed: `no installed runtime collects on the clock alone`; Docker worktree-mount checks with and without `--force`; Docker nonzero, garbage, and hang refusal checks (including garbage on the clock alone); installed Docker with unrelated mounts collecting with and without `--force`; `manual landed worktree is swept after the real TTL`; `sweep --force discards ignored build state and removes the worktree`; and `sweep records the retained branch cleanup hold`. The captured failure text repeatedly says `Nothing to sweep`, which means these checks did not observe a selected sweep item. That output does not establish a Docker ownership-parser failure because the OCI probe can only be reached after an item is selected. The gate excerpt does not identify why the fixtures were not eligible; no runtime diagnosis was attempted because running the smoke harness/build is explicitly prohibited.
- The manual-land group failed: `thegn land records the manual landed row`, `manual land records the exact fold OID and target`, `a second manual land leaves the landed row and grace clock untouched`, and `a second manual land recreates a missing landed row from UpToDate`. The smoke output shows the command-level generic failure message, but gives no underlying error or database state. The corresponding code and assertions are unchanged by this lane, so no correction was made here.
- The merge/drain group failed: `drain advanced the target to include the branch's commit`, `default-config integrate lands without a gate command`, and `default-config integrate advanced the target`. These are assertions in unchanged smoke coverage, and the lane has no implementation changes that affect integration or target advancement.
- `the landed row survives as the grace-period clock` failed. It reads the landed queue row written by the merge smoke fixture; the lane changes neither the fixture nor queue implementation.
- `the refusal names the dev channel` failed. Its unchanged smoke assertion expects stable-channel `host list` output to include `dev-channel feature`. The gate excerpt has no captured command output, so the specific mismatch is unknown; this lane does not touch channel refusal behavior.

## Fix and limits

There is no lane-caused compiler or test failure to fix: the two lane commits only change documentation and delivery metadata. I did not alter unrelated runtime code or weaken/update tests. No Cargo, Just, Nix, Rust, build, or test command was run. The smoke failures need a follow-up diagnosis on the build VM, especially why expected landed rows/sweep candidates were absent and why the manual land commands returned the generic error.

Uncertainty: the gate excerpt does not include the detailed smoke harness output, environment configuration, or database rows for the failed fixtures, so the specific integration/sweep runtime causes remain unconfirmed.
