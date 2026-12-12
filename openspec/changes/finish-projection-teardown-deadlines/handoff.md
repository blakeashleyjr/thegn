# THE-251B handoff

## Decisions

- Preserve all security defaults named in THE-251B.
- Surface close-time unmount errors through the same sandbox warning channel
  used by projection rollback failures.
- Spawn Windows `taskkill` without waiting in the caller, then use the existing
  child-reaper path to wait off the caller's deadline.

## Evidence

- Source: `crates/thegn-host/src/agent.rs` (`deproject` and
  `report_projection_teardown`).
- Source: `crates/thegn-svc/src/plugin/proc.rs` (`kill_group`,
  `hand_off_unreaped_child`).
- Tests added: `close_projection_unmount_failure_is_logged_with_worktree_context`
  and `reaper_handoff_does_not_block_on_a_slow_child`.
- Existing pipe-deadline coverage: `setsid_descendant_holding_stdout_cannot_outlive_pipe_deadline`
  and `setsid_descendant_holding_stderr_cannot_outlive_pipe_deadline`.

## Checks

- `rustfmt --edition 2024 --check` on the three changed Rust files: passed.
- `git diff --check`: passed.
- `nix develop -c just quick thegn-host`: blocked because Nix could not open its
  fetcher lock file outside the writable workspace.
- Host nextest could not reach compilation: `whisper-rs-sys` could not find
  `stdio.h` outside `nix develop`; its C build also hit the sandbox-blocked
  `sccache` wrapper.
- `cargo nextest run -p thegn-svc --lib reaper_handoff_does_not_block_on_a_slow_child`:
  passed using an isolated target directory and Cargo home.
- Host test-binary compilation and `cargo check --tests` with
  `--no-default-features` (to avoid optional native Whisper) were started, but
  cancelled after lengthy silent compilation. No Rust diagnostic was emitted.
- Standard host checks remain open until they can run inside `nix develop`.

## Open questions

- No implementation questions identified.
- Commit creation was blocked because the worktree's shared `.git` index is
  read-only in this environment. No commit SHA is available.
- No AgentMemory tool or local AgentMemory record is available in this
  environment; this handoff retains the source paths and test evidence.

## Review follow-up

- Kept the new sandbox behavior in this change's delta spec and restored the
  accepted sandbox spec to its base-branch content.
- Registered this active change in `delivery/index.json`. THE-251 is outside
  the checked-in active issue inventory, and the local tracker daemon was
  unavailable, so the delivery entry records an explicit owner-mapping
  rationale instead of guessing a project.
- `python3 scripts/delivery_state.py validate`, targeted strict OpenSpec
  validation, rustfmt, and `git diff --check` pass. The all-changes strict
  OpenSpec run still reports 12 failures outside this change; this change
  validates successfully in that run.
- `cargo check -p thegn-svc --lib --no-default-features` and
  `cargo check -p thegn-svc --tests --no-default-features` pass with the review
  changes. The focused nextest run was stopped after the test-profile build
  stalled silently while compiling `thegn-svc`; the lane's earlier handoff
  records the original reaper test passing before this review strengthened it
  to exercise the spawn wrapper.
- `cargo check -p thegn-svc --lib --no-default-features --target
x86_64-pc-windows-gnu` passes and compiles the non-Unix `taskkill` branch. It
  reports the existing `thegn-core::fsperm::owner_uid_allowed` dead-code
  warning.
- Review commit creation was retried and remains blocked by the read-only
  shared Git worktree index.

## THE-251D review follow-up

- Base `4946e4af27` contains the Unix `thegn-proc` lifecycle runner,
  projection mount/refresh/unmount integration, and projection
  cancellation/rollback tests described in the previous lane report.
- Review found that Windows post-termination settlement marked the group
  `Terminated` once only the leader was reaped, even when Job Object members
  remained. The runner now waits within `Limits::kill_settle` for both leader
  reap and Job Object emptiness, otherwise reporting `Survivors`.
- Updated the `Containment` API docs and this change's sandbox delta spec for
  Windows Job Object ownership and bounded settlement.
- `rustfmt --edition 2024 --check`, `git diff --check`, and
  `python3 scripts/delivery_state.py validate` pass.
- Mac bridge check, clippy, and targeted nextest attempts could not ship the
  base because `the Mac build host` did not resolve. No local Cargo/Nix build was run.
  Windows-target compilation and runtime behavior remain unverified.
- Strict OpenSpec validation is unavailable (`openspec` is not installed).
  CodeGraph index sync failed (extractor changed / SQLite lock); callers were
  traced with `rg`. AgentMemory was not exposed in this session.
- The state directory printed by `just agent-context THE-251` is on a
  read-only filesystem, so this review note is retained here.
