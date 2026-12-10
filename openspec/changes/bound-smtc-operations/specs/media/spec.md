## ADDED Requirements

### Requirement: Windows SMTC work is bounded and serialized

SMTC WinRT operations SHALL use a documented, fixed number of owned worker
threads and bounded request memory. Each caller SHALL have a deadline. A timed
out caller SHALL not cause an unbounded replacement operation while an earlier
OS call remains in flight.

The current policy is one process-wide worker thread, eight queued requests,
and the shared five-second `MEDIA_OP_BUDGET` per caller. A timeout abandons the
reply but does not interrupt a WinRT call already executing. The worker keeps
the global thread slot until that call returns, and queued work checks its
deadline before starting. The production worker is process-lifetime; shutdown
does not wait for a possibly stuck OS call.

#### Scenario: An SMTC operation does not complete

- **WHEN** a WinRT call exceeds its caller deadline
- **THEN** the caller receives a timeout and further operations remain subject
  to the fixed worker and queue limits

### Requirement: SMTC callbacks only publish bounded wake state

SMTC event callbacks SHALL perform constant-time, non-blocking work and SHALL
coalesce pending refreshes. Current-session rebinding and COM registration or
removal SHALL happen after the callback returns and outside shared state locks.
The callback may post a wake before it returns; the wake only schedules worker
work and does not perform COM rebinding inline.

#### Scenario: Current-session callbacks arrive in a burst

- **WHEN** multiple current-session changes arrive before the watcher consumes a
  wake
- **THEN** one wake remains pending and the latest generation is observed

### Requirement: SMTC subscription ownership is safe across failure and teardown

Subscription setup SHALL roll back partial registration and expose cleanup
failures. Teardown SHALL be bounded and non-panicking, including after a poisoned
binding lock. A stale generation SHALL never become the installed session
binding.

Failed removal degrades signal availability: the failed token must remain under
bounded cleanup ownership, callbacks for a superseded or closed binding must be
inert, and new registrations must stop when cleanup capacity is exhausted. A
refresh generation remains pending until its rebind can complete and
`changed()` can deliver the refresh. A canceled poll does not acknowledge that
generation.

#### Scenario: A session binding is superseded during registration

- **WHEN** a newer generation begins before an older registration completes
- **THEN** the older binding is detached and cannot replace the newer state
