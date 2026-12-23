# THE-3859 reviewer fix-pass handoff

## Implementation

- Added `thegn_proc::GroupLiveness` with a reusable Linux scan cache and conservative non-Linux behavior.
- Kept `group_has_live_members` as a convenience API; callers that poll can retain the handle.
- Updated the host cleanup polling loop and the process polling regression path to use a retained handle.
- Added `public_group_liveness_reuses_scan_until_cache_expiry`, which checks a single global scan for repeated observations within the window and a second scan after expiry.
- Updated `openspec/specs/process-supervision/spec.md` for the 50 ms bounded reuse and immediate group existence check.

## Verification

- No cargo, just, nix, rustc, build, or test commands were run, as required by the lane.
- `git diff --check` passed.
- The required lint ratchet script ran and emitted ERROR lines in unrelated existing files and broad stale inventories (`ratchet(ignored-result)`, `ratchet(db-open)`, and numerous stale `api-bypass`, `frontend-git`, `gui-direct-io`, `gui-route-literal`, `cli-direct-connect`, and `shared-frontend-io` entries). No reported error pointed at this pass's changes. No allowlist was changed.
- Manual compile review checked the added exports, platform fallback type, call sites, and test fixture helper signatures. Compile/test results remain pending the primary's central gate.

## Source and baseline

- Base commit: `87994c0a62` (`chore: THE-3859 lane`), which contains the unrelated managed skill changes identified by review.
- Changed sources: `crates/thegn-proc/src/lib.rs`, `crates/thegn-proc/src/unix.rs`, `crates/thegn-svc/src/host/mod.rs`, and `openspec/specs/process-supervision/spec.md`.
- The canonical handoff location printed by `python3 scripts/delivery_state.py context THE-3859` is `/home/blake/.local/state/thegn/worktrees/97eb7111b2b81b698f912e743263c452e50cec7e03236d12902d1724e175d083/pipeline/THE-3859/`, but its parent is read-only. This checked-in handoff is the writable fallback.
- Final fix-pass commit is pending the primary; add its hash and AgentMemory citation after commit. No AgentMemory writer is available in this session.
