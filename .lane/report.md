Verdict: partial

## Changes

- `crates/thegn-svc/src/claude_managed/worker.rs`: changed `worker_state` to accept the typed `StopReason` for idle sessions. `EndTurn` maps to `Completed`, `RequiresAction` remains `Running`, `BudgetReached` maps to `PausedBudget`, and unknown or retry-exhausted reasons return `None`. `rescheduling` now maps to `Running`, avoiding an illegal `Running -> Starting` transition.
- `.lane/commit-msg.txt`: replaced the prior implementation message with a fix-up message describing this pass.

## Tests added

- `maps_managed_session_statuses_to_worker_states`: checks running, rescheduling, and terminated normalization.
- `idle_stop_reason_controls_terminal_and_paused_states`: checks end-turn, approval, and budget stop reasons.
- `unknown_or_incomplete_idle_lifecycle_is_unresolved`: checks absent, unknown, and retry-exhausted idle reasons remain unresolved.
- `unknown_managed_session_status_is_not_assumed_terminal`: checks an unknown provider status remains unresolved.

Tests were not run because the lane forbids build and test commands.

## Uncertain points

- `crates/thegn-svc/src/claude_managed/worker.rs`: `StopReason::RetriesExhausted` is left unresolved because this helper has no shared retrying flag or transition contract to represent it safely. The helper also cannot persist the approval-waiting flag; it remains outside the runtime because the production adapter is not implemented.
- The changed Rust was not compiled, per the lane restriction. Paths and signatures used by this helper were checked against `thegn-svc/src/lib.rs`, `claude_managed/events.rs`, and `thegn-core/src/worker.rs`.

## Deliberately not implemented

The production `WorkerProvider` implementation and factory registration; environment/agent reconciliation and provider-owned database migration; digesting effective configuration and prompt; ledger-first session creation and recovery; complete account-scoped inventory; cap and duplicate-worktree enforcement; safe archive; shared reaper and `env reap --provider claude-managed` wiring; the HTTP-client conformance fixture; and OpenSpec/recipe updates remain undone. These are the bulk of the issue and review findings. This pass corrects lifecycle normalization but does not make `claude-managed` available as a worker provider.

## Ratchets

Ran the required ratchet command. It printed many `ERROR` lines, including tracked files matching committed ignore rules and existing violations/stale entries in `ignored-result`, `db-open`, `api-bypass`, `frontend-git`, `gui-direct-io`, `gui-route-literal`, `cli-direct-connect`, and `shared-frontend-io`. The command ended with `ratchets-done`; no allowlists were changed. Baseline attribution is not independently verified in this pass.
