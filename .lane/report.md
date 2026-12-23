Verdict: partial

## Changes

- `crates/thegn-svc/src/claude_managed/mod.rs`: exports the new worker lifecycle helper module.
- `crates/thegn-svc/src/claude_managed/worker.rs`: maps known Managed Agents session statuses to the shared `WorkerState`; unknown statuses return `None` so they cannot be silently treated as terminal.

## Tests added

- `maps_managed_session_statuses_to_worker_states`: covers `running`, `idle`, `rescheduling`, `terminated`, `requires_action`, and `budget_reached` mappings.
- `unknown_managed_session_status_is_not_assumed_terminal`: verifies an unrecognized future status returns `None`.

Tests were not run, per the lane restriction against build and test commands.

## Uncertain points

- `crates/thegn-svc/src/claude_managed/worker.rs`: `idle` maps to `WorkerState::Completed`, `rescheduling` to `Starting`, and `terminated` to `Cancelled` because the shared `WorkerState` has no `idle`, `retrying`, or `terminated` variants. `requires_action` maps to `Running`; persisting the approval-waiting flag is outside this helper. These choices need validation by the full adapter and conformance suite.
- The source was not compiled, as required by the lane brief.

## Deliberately not implemented

The production `WorkerProvider` adapter, provider factory registration, Environment/Agent reconciliation and digest persistence migration, prompt/config hashing, ledger-first session creation, metadata tagging, max-instance refusal, complete paginated inventory, archive behavior, reaper integration/CLI, conformance fixture, fake-transport adapter tests, and documentation/spec updates remain undone. The existing client, worker trait/runtime, and generic worker reaper were inspected, but implementing this helper alone does not satisfy the issue acceptance criteria.

## Ratchets

Ran the specified ratchet command. It printed `ERROR` lines across unrelated existing files and ratchet lists (`ignored-result`, `db-open`, `api-bypass`, `frontend-git`, `gui-direct-io`, `gui-route-literal`, `cli-direct-connect`, and `shared-frontend-io`, among others), then printed `ratchets-done`. No unrelated allowlists or source files were changed.
