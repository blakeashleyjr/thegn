## ADDED Requirements

### Requirement: Refill preflight preserves open dispatch holds

The native GUI refill preflight SHALL report an issue as blocked while any
dispatch for it is nonterminal. It SHALL distinguish live, exited-unverified,
parked, and unknown liveness, retain the dispatch IDs as evidence, and fail
closed for missing or unfamiliar liveness. A clear result SHALL mean only that
dependency checks may proceed; it MUST NOT claim a refill or start a worker.

#### Scenario: A live dispatch blocks a duplicate worker

- **WHEN** the snapshot has a nonterminal dispatch with `liveness: live`
- **THEN** the issue is `active`, its row ID is reported, and refill is not started

#### Scenario: Unverified or parked dispatches remain held

- **WHEN** the snapshot has a nonterminal exited-unverified or parked dispatch
- **THEN** the issue is reported as waiting for proof or review and refill is not started

#### Scenario: Unknown liveness fails closed

- **WHEN** a nonterminal dispatch has missing or unfamiliar liveness
- **THEN** the issue is `unknown_open_state` and dependency checks do not proceed
