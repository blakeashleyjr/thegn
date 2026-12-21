## ADDED Requirements

### Requirement: Iroh call-home bounds pending handshakes

The home SHALL refuse incoming connections when the configured maximum number
of unauthenticated handshakes is already pending. A pending handshake SHALL
hold one admission slot until authentication succeeds or the handshake ends.

#### Scenario: Excess pre-auth connection is refused

- **WHEN** the pending handshake limit is occupied by connections that have
  not sent a valid `Hello`
- **THEN** a further incoming connection is refused before the pending
  handshake deadline

### Requirement: Iroh re-registration replaces the prior connection

When a sandbox successfully registers again with the same sandbox identifier,
the home SHALL close the previous connection if it has a different stable
connection identity. It SHALL retain the newly registered connection and the
previous connection's watcher SHALL NOT remove that replacement.

#### Scenario: Sandbox reconnects while its prior connection is live

- **WHEN** a sandbox registers over a new connection while its previous
  connection remains live
- **THEN** the previous connection is closed as superseded and the new
  connection remains registered and open
