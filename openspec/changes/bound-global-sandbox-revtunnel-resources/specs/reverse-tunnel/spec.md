## ADDED Requirements

### Requirement: Process-wide reverse-tunnel connection admission

Default host and sandbox reverse-tunnel endpoints MUST share one process-wide
limit on admitted connections. A connection MUST hold its admission permit for
the lifetime of its accepted socket and worker task. When no permit is
available, the endpoint MUST reject the connection without retaining its
socket or creating a connection worker.

#### Scenario: Host and sandbox tunnel runs reach the shared limit

- **WHEN** host and sandbox tunnel runs together consume the process-wide connection limit
- **AND** another tunnel accepts a connection
- **THEN** the second endpoint closes or rejects that connection without retaining a socket or creating a worker
- **AND** it can admit a later connection after a permit is released.
