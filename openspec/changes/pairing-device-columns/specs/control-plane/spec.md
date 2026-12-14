## ADDED Requirements

### Requirement: Pairing rows carry device kind, policy and bound peer

A pairing row SHALL store an optional device kind, an optional device policy
(JSON text, stored verbatim) and an optional bound peer (an iroh endpoint id).
At ordinary issuance, all three fields SHALL be NULL. After migration from
schema v130, existing rows SHALL read back with all three fields NULL. A device
kind SHALL be NULL or `phone`. Binding a peer SHALL succeed only for an
unrevoked token row whose bound peer is absent, and SHALL never replace a
bound peer.

#### Scenario: A v130 live token row retains its authorization

- **WHEN** a database at schema v130 holding a live token row is opened
- **THEN** the database migrates in place, the row reads back with no device
  kind, policy or bound peer, and it still resolves through the live-token
  lookup

#### Scenario: Device fields round-trip through live-token lookup

- **WHEN** an approved live token row is stored with a device kind, policy JSON
  and bound peer
- **THEN** the live-token lookup returns all three stored values unchanged

#### Scenario: A bound peer is never overwritten

- **WHEN** a token row is bound to one peer and a second bind names another
  peer
- **THEN** the second bind reports no change and the row keeps the first peer
