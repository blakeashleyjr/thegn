# THE-2434 build gate follow-up

## Gate findings

- `image_baseline.rs:351` and `image_baseline.rs:356`: the new linked-worktree regression test invoked `Command::status()` directly for `git add` and `git commit`, triggering the blocking child wait lint. Both operations now use the test file's existing `git` fixture helper, which has a documented `#[expect(clippy::disallowed_methods)]` for private temporary repositories.
- `crates/thegn-core/Cargo.toml:29`: Cargo reported `thegn-sandbox-proto` as an unused dependency. This manifest is unchanged by the THE-2434 lane diff and matches `tg/lanes-trial`; I left it untouched as unrelated to this lane.
- Failing tests: the supplied gate report lists no failing tests.

## Verification

- Did not run cargo, just, nix, rustc, or any build/test command, as requested.
- Source diff and current integration-branch manifest were inspected manually.

## Open questions

- The unused `thegn-sandbox-proto` warning remains on the integration branch and may need a separate cleanup or a use site in a later change.
