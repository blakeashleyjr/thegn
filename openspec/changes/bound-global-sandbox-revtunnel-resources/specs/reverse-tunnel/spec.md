## ADDED Requirements

### Requirement: Process-wide sandbox connection admission
Sandbox reverse-tunnel endpoints MUST share a process-wide limit on admitted
connections. A connection MUST hold its admission permit for the lifetime of
its accepted socket and worker task. When no permit is available, the endpoint
MUST close the newly accepted socket without creating a connection worker.

#### Scenario: Multiple tunnel runs reach the shared limit
- **WHEN** one sandbox tunnel has consumed the process-wide connection limit
- **AND** another tunnel accepts a connection
- **THEN** the second endpoint closes that socket without creating a worker
- **AND** it can admit a later connection after a permit is released.
