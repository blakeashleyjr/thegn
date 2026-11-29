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
