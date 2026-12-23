# THE-4085 reviewer fix-pass handoff

## Revised design

- Egress confirmation is bound to the exact session ID for which a session-specific policy request succeeded.
- A running session whose ID is unknown or changed receives the configured policy before `session_for` returns it. A confirmed unchanged ID avoids an extra request.
- A new resume invalidates old confirmation. `extend_if_due` records session observation only; it cannot confirm egress. A successful create records confirmation because its create body already carries the policy.
- Concurrent requests can complete out of order: success for A records A only, so it cannot confirm B after B's request failed.

## Coverage

- Kept `failed_resume_policy_put_is_retried_by_the_next_session_for`.
- Changed the former zero-request running-session test to assert one initial policy request and no duplicate request for the same confirmed ID.
- Added tests for changed IDs, a retry through a fresh provider, and a gated overlap where A's success must not confirm B.
- Updated the active sandbox OpenSpec requirement and scenarios for unconfirmed IDs.

## Verification

- `git diff --check` passed.
- The required ratchet command ran and printed unrelated existing errors in `ignored-result`, `db-open`, and broad stale ratchet inventories (`api-bypass`, `frontend-git`, `gui-direct-io`, `gui-route-literal`, `cli-direct-connect`, `shared-frontend-io`). No reported error referenced changed files. No allowlist was changed.
- No cargo, just, nix, rustc, build, or test commands were run, per lane instruction. Compilation and the gated async test remain pending the primary's central checks.

## Source and remaining bookkeeping

- Changed sources: `crates/thegn-svc/src/vercel/mod.rs`, `crates/thegn-svc/src/vercel/provider_tests.rs`, and `openspec/changes/vercel-egress-deny-default/specs/sandbox/spec.md`.
- `python3 scripts/delivery_state.py context THE-4085` identified `/home/blake/.local/state/thegn/worktrees/54a0b116084d3c4a4d58cae1c6fe8c2b23663a7e510f81c4c24134474872d026/pipeline/THE-4085/`; creating it failed because `/home/blake/.local/state/thegn/worktrees` is read-only. This checked-in file is the writable fallback.
- The AgentMemory citation is outstanding because no AgentMemory writer is available in this session. Add the citation for the final commit and source paths when that service is reachable.
- Final fix-up commit is pending the primary; this lane must not commit.
