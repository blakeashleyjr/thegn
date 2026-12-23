# THE-3720 fix pass handoff

Prior lane commit: `7c1af14a7e` (`chore(control): lane report for the persistent Iroh session`). This fix pass remains uncommitted by lane instruction.

The requested per-worktree state path `/home/blake/.local/state/thegn/worktrees/8c88596338b4b466e86c29ab4a585f7f57cee63528248ec22443f967a8f6f6fb/pipeline/THE-3720/` could not be created because `/home/blake/.local/state/thegn/worktrees` is read-only. This checked-in handoff is the fallback.

## Decisions and changes

- Stored client identity resolution now preserves typed read failure information through `resolve_stored_identity` in `crates/thegn-host/src/secret.rs`. Pairing identity creation propagates those failures and has a recovery regression in `crates/thegn-host/src/cmd/pair.rs`.
- The service client retains an `Arc<IrohSession>` for the lifetime of each bridge task in `crates/thegn-svc/src/control/client.rs`.
- View subscriptions map to unary priority; events and the other subscription modes map to event priority, with unit coverage in `client.rs`.
- Added explicit async endpoint shutdown in `crates/thegn-svc/src/control/iroh_session.rs` and called it from direct redeem and `me` while their runtimes are alive.
- Updated `openspec/specs/control-plane/spec.md` with the reviewed requirements.

## Evidence and open work

- No builds or tests were run, per lane instruction.
- `git diff --check` is clean.
- The required lint-ratchet shell ran but reported many repository-wide errors, including stale allowlist entries and ignored-result/database-open violations. It also reported `crates/thegn-host/src/cmd/pair.rs` as a stale `cli-direct-connect` entry after the file changed. No ratchet allowlist was widened.
- Wake detection now runs once per second in live stream bridges. `check_wake` updates the clock mark and closes the stale connection while holding the session live lock, addressing the split-lock/cancellation window. The simulated-live-WebSocket and competing-open regressions are still required.
- Still required before this issue is complete: serialized cross-process identity get-or-create plus concurrent/persisted-reread regression; Iroh integration coverage for streams surviving client drop and for prompt graceful peer release.
- Headless first use remains an open question when the keyring is unavailable and there is no readable file. The implementation currently fails closed to protect any provisioned identity.
- No AgentMemory writer is exposed in this session. After integration commits the fix-up, cite that final commit and the source paths above in AgentMemory (`project=thegn`).
