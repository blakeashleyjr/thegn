## ADDED Requirements

### Requirement: Interactive client runtime worker budgets are bounded

The interactive client Tokio runtime SHALL configure exactly four async
workers and at most eight blocking workers, for a maximum of twelve runtime
threads. Its production builder SHALL be guarded so comments and later
overriding setters cannot satisfy the budget check. Long-lived clone and CI
detail supervisor loops SHALL run outside the shared Tokio blocking pool.

#### Scenario: Runtime worker budget remains bounded

- **WHEN** the production interactive runtime is built
- **THEN** it uses four async workers and no more than eight blocking workers

#### Scenario: Long-lived supervisor waits for work

- **WHEN** clone or CI detail work is pending or being processed
- **THEN** its long-lived supervisor does not occupy a Tokio blocking worker
