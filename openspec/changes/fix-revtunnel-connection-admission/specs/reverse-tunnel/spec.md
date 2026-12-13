## ADDED Requirements

### Requirement: Shared-sink queueing is not a connection write stall

A reverse-tunnel connection MUST NOT be closed, or counted as a write stall,
because it waited for space in the shared outbound frame queue. Only a stalled
write of the shared tunnel stream MAY end the tunnel run as a write stall, and
when it does, every connection waiting to enqueue MUST stop.

#### Scenario: Slow but progressing tunnel

- **WHEN** a connection waits longer than the write-stall deadline for a slot in the shared outbound queue
- **AND** the shared tunnel stream keeps making progress
- **THEN** the connection's frame is sent once a slot frees
- **AND** no write-stall rejection is counted

### Requirement: Closed connections stop accepting peer data at once

When a reverse-tunnel connection ends because of an idle, lifetime or local
write-stall deadline, it MUST refuse further peer data for its id before it
waits to send its Close frame, so the shared read loop is never blocked by that
connection's inbound queue.

#### Scenario: Close frame waits for queue space

- **WHEN** a connection's idle deadline fires while the shared outbound queue is full
- **THEN** peer data for that connection is refused immediately
- **AND** the connection's Close frame is still sent once the queue has space

### Requirement: Sandbox endpoint honors the configured connection cap

The sandbox reverse-tunnel endpoint MUST admit at most the host's configured
`forward.reverse_max_connections` concurrent connections, clamped to the
runtime's permit limit. Zero MUST reject every connection.

#### Scenario: Lowered host cap

- **WHEN** `forward.reverse_max_connections` is lowered below its default
- **THEN** the host starts the sandbox endpoint with that cap
- **AND** the sandbox closes accepted sockets beyond it instead of holding them open
