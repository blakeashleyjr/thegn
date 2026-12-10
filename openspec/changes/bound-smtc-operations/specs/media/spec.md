## ADDED Requirements

### Requirement: Windows SMTC work is bounded and serialized

SMTC WinRT operations SHALL use a documented, fixed number of owned worker
threads and bounded request memory. Each caller SHALL have a deadline. A timed
out caller SHALL not cause an unbounded replacement operation while an earlier
OS call remains in flight.

#### Scenario: An SMTC operation does not complete

- **WHEN** a WinRT call exceeds its caller deadline
- **THEN** the caller receives a timeout and further operations remain subject
  to the fixed worker and queue limits

### Requirement: SMTC callbacks only publish bounded wake state

SMTC event callbacks SHALL perform constant-time, non-blocking work and SHALL
coalesce pending refreshes. Current-session rebinding and COM registration or
removal SHALL happen after the callback returns and outside shared state locks.

#### Scenario: Current-session callbacks arrive in a burst

- **WHEN** multiple current-session changes arrive before the watcher consumes a
  wake
- **THEN** one wake remains pending and the latest generation is observed

### Requirement: SMTC subscription ownership is safe across failure and teardown

Subscription setup SHALL roll back partial registration and expose cleanup
failures. Teardown SHALL be bounded and non-panicking, including after a poisoned
binding lock. A stale generation SHALL never become the installed session
binding.

#### Scenario: A session binding is superseded during registration

- **WHEN** a newer generation begins before an older registration completes
- **THEN** the older binding is detached and cannot replace the newer state
