# THE-3498 fix-pass handoff

## Decision and contract

- Removed rejected-ID run compaction and restored the bounded FIFO rejection queue in `crates/thegn-host/src/plugins/inbox.rs`. Later requests from A now enter behind B's pending rejection instead of extending a front run indefinitely. The overflow policy remains bounded loss: when one plugin has 1024 pending rejected requests, or the aggregate FIFO has 8192, a request requiring another pending entry is dropped without a rejection reply.
- Updated `docs/help/plugins.md` to state both rejection limits, the existing 1024/8192 message limits, 8 MiB/32 MiB queued byte limits, and that sending `rate_limited` is best effort. `respond` ignores writer errors (`crates/thegn-host/src/handlers/plugins.rs:1475`); the live writer can report `SessionFailure::Full` (`crates/thegn-svc/src/plugin/session/admission.rs:200`).
- The existing OpenSpec contract is [plugin-runtime](../specs/plugin-runtime/spec.md), requirement “Resident plugin admission and shutdown preserve bounded ownership.” This is a documentation-only restoration of FIFO behavior, not a new overload behavior. `docs/delivery-governance.md:16` recommends linking evidence and the existing contract when documenting restored behavior rather than opening a change.

## Evidence and gates

- Added `help_documents_resident_inbox_byte_caps` in `crates/thegn-host/src/plugins/inbox.rs`. Its assertion derives MiB counts from the inbox constants and expects the help limits. It should fail against the earlier help wording, which omitted byte caps; it was not executed because this lane forbids tests/builds.
- No test was run. No cargo, just, nix, rustc, build or test command was used. The required ratchet command ran and reported the ignored-result violation at `crates/thegn-core/src/git_memo.rs`; this `.ok()` code exists in `origin/main`. `git diff --check` passed.
- The prior commit `e1d9207a6750bb18ab0717d4e42f5386766fd137` is the source baseline for this fix-up. The revised commit is intentionally not created; the primary owns commit creation. Source paths for the revised record: `crates/thegn-host/src/plugins/inbox.rs`, `docs/help/plugins.md`, and `crates/thegn-host/src/pr_agent_lease.rs`.

## Lease shutdown note and open questions

- `finish` (`crates/thegn-host/src/pr_agent_lease.rs:193`) and `finish_not_started` (`:205`) call `stop_heartbeat`, which sends the stop signal and joins the in-flight heartbeat (`:230`). This behavior is unchanged.
- Open question: should a future issue replace the documented bounded rejection loss with a stronger reply guarantee? The bounded FIFO intentionally retains loss at its per-plugin and aggregate caps; writer/session delivery can still lose a queued reply.
- The per-worktree handoff directory returned by `just agent-context THE-3498` is under `/home/blake/.local/state/thegn/worktrees/...`, but that path is read-only in this session. This checked-in handoff is the fallback. AgentMemory could not be updated because no AgentMemory write tool is exposed. The final revision hash will only exist after the primary commits; source paths and the current baseline commit are recorded above.
