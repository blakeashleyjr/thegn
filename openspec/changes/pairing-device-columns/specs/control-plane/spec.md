## ADDED Requirements

### Requirement: Pairing rows carry device kind, policy and bound peer

A pairing row SHALL store an optional device kind, an optional device policy
(JSON text, stored verbatim) and an optional bound peer (an iroh endpoint id).
All three SHALL be absent for ordinary tokens and for rows written before
schema v125. Binding a peer SHALL succeed only for an unrevoked token row whose
bound peer is absent, and SHALL never replace a bound peer.

#### Scenario: A v124 row reads back with no device fields

- **WHEN** a database at schema v124 holding a live token row is opened
- **THEN** the database migrates in place, the row reads back with no device
  kind, policy or bound peer, and it still authorizes requests

#### Scenario: A bound peer is never overwritten

- **WHEN** a token row is bound to one peer and a second bind names another
  peer
- **THEN** the second bind reports no change and the row keeps the first peer
