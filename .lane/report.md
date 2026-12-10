# THE-3098 build gate report

## Clippy

The supplied gate output lists no Clippy errors.

## Failing nextest test

- `thegn-host::bin/thegn hydrate::tests::local_repo_presence_recognizes_nested_worktrees_and_plain_directories` failed because `local_repo_presence(&nested)` returned true for a plain nested directory. This test and the host hydration implementation are present on `tg/lanes-trial`; this lane changes only `crates/thegn-svc/tests/common/sprites_mock_support.rs`. The failure is outside this lane's diff and was left unchanged.

## New smoke failures

The supplied smoke failures cover Docker ownership query refusals (garbage output, nonzero exit, hang, and clock-only cases); worktree mount retention with and without `--force`; sweep collection/retention, retained-branch cleanup holds, and the real-TTL manual-land sweep; manual land row/OID/target recording, repeat-land idempotency and missing-row recovery, plus grace-clock retention; the refusal wording for the dev channel; and merge-drain/integrate target advancement. These exercise host CLI sweep, Docker, merge, and land paths. No host CLI files are in this lane's diff, so none is attributable to THE-3098's two commits.

## Lane change review

The lane commits `503265511c` and `e6af30049b` only change the Sprites mock exec WebSocket teardown in `crates/thegn-svc/tests/common/sprites_mock_support.rs`. The first drains client frames after the mock sends the exec exit and Close; the follow-up comment clarifies that an initial Ping can still be unread at that point. Source review found no supplied gate failure in this scope. No implementation change was justified by the supplied failures.

## Verification and open item

No cargo, just, nix, rustc, build, or test command was run, as requested. Consequently, the mock teardown's runtime behavior has not been independently verified here; the supplied gate output does not include a Sprites lifecycle failure. The existing `.lane/review.md` also notes that a 200-consecutive-pass under-load receipt for `sprites_lifecycle_happy_path` is still outstanding.
