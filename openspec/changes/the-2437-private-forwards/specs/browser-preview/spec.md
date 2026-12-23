## ADDED Requirements

### Requirement: Private SSH forwards have generation-scoped lifecycles

thegn SHALL bind each private forward to its worktree, placement generation,
remote port, and owner. Lookups and explicit stops SHALL require the exact
worktree and generation. Expired leases SHALL be unavailable immediately and
removed by the shared event-loop expiry sweep. Restart retirement SHALL close
all leases for the retired generation.

#### Scenario: A stale generation cannot use or stop a restarted forward

- **WHEN** a worktree restarts on a new placement generation
- **THEN** the retired generation's lookup and stop operations do not match the
  new generation's lease

#### Scenario: An absent or elapsed lease is unavailable

- **WHEN** a private forward is absent or its expiry deadline has passed
- **THEN** lookup does not return it and the listener accepts no new connections

#### Scenario: Expiry closes an existing connection

- **WHEN** a private forward expires while a client stream is active
- **THEN** the client stream and SSH bridge child are closed

#### Scenario: Preview cleanup preserves user-owned leases

- **WHEN** a preview generation ends
- **THEN** its preview-owned streams close and user-owned leases in that
  generation remain available

#### Scenario: Legacy detector cleanup cannot remove private leases

- **WHEN** a delayed legacy port-vanished event or Forward panel removal runs
- **THEN** it only observes or removes legacy OCI forwards

#### Scenario: An unsupported placement has no client listener

- **WHEN** a private forward is requested for a placement without an adapter
- **THEN** the request returns typed unsupported status without binding a
  listener

#### Scenario: Private listeners stay on loopback

- **WHEN** ordinary forwards allow external binds
- **THEN** private forwards still bind only to a verified loopback address

### Requirement: SSH private transport setup is event-loop safe

Building SSH private-forward argv SHALL not perform filesystem I/O on the host
event loop. The proxy SHALL own accepted connection tasks and terminate their
SSH children when the lease is retired, stopped, or expired.

#### Scenario: A disconnected client can reconnect

- **WHEN** a client disconnects from one private bridge
- **THEN** the listener remains available for a later client connection
