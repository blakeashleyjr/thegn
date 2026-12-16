# THE-3620 fix-pass handoff

## Contract and implementation

- Contracts: `openspec/specs/notifications/spec.md`, `openspec/specs/git-backend/spec.md`, and `openspec/specs/panel/spec.md`.
- Prior implementation commit: `c2a35b2a4fc0c5c32ccbc3b769833b1cfe032931` (`fix(hydrate): bound scans and handle rotated logs`). This fix pass remains uncommitted as required by the lane brief.
- Sources updated in this pass: `crates/thegn-host/src/hydrate.rs`, `crates/thegn-host/src/hydrate_tests.rs`, `crates/thegn-core/src/git_memo.rs`, and `crates/thegn-metrics/src/cpu_freq.rs`.

## Decisions and evidence

- Files listing uses `GitLoc::git_run` with stdout capped at the accepted 64 MiB plus one byte. The shared supervisor supplies null stdin, typed output-limit outcomes, and bounded process-group cleanup. Direct child waits and the obsolete disallowed-method expectation were removed.
- Log scan identity uses device and inode from the opened file on Unix; other platforms use length and modification time from that handle. The scan length comes from the same open handle, so an identical first record cannot hide a replacement.
- Branch evidence validates the requested issue key and scans all bounded occurrences. The regression includes `fix-the-12`, `ops-123/the-12`, and an embedded-key rejection.
- Cache eviction is exercised through `local_repo_presence_cached`, the insertion helper called by production `local_repo_presence`, using expired and fresh caller-owned entries.
- Added a Linux subprocess regression with a continuous producer and a descendant holding stderr open. It checks the overflow diagnostic, prompt return, and that the producer PID has exited. Tests were not run because this lane explicitly forbids builds and tests.
- The requested lint ratchet command printed no `ERROR` lines; `git diff --check` passed. No Cargo, Just, Nix, Rust compiler, or test/build command was run.

## Open findings

- Build and test outcomes remain unverified under the lane restriction. Central CI should run the new regression and Clippy gates.
- Non-Unix replacement identity relies on the opened file's length and modification time; a replacement with both values unchanged could evade detection.
- The canonical per-worktree handoff directory was derived from `scripts/delivery_state.py` as `/home/blake/.local/state/thegn/worktrees/baad171fa207618a3fd302358a451f7e33fafae9fc3c1c99e2c40ec0bc409087/pipeline/THE-3620`, but its state mount is read-only. This checked-in handoff is the fallback.
- No AgentMemory tool is exposed in this session, so no AgentMemory entry was written.
- THE-3620 is outside the reviewed active delivery inventory; no delivery entry or OpenSpec change directory was added.
