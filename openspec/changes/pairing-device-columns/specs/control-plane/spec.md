## ADDED Requirements

### Requirement: Pairing rows carry device kind, policy and bound peer

A pairing row SHALL store an optional device kind, an optional device policy
(JSON text, stored verbatim) and an optional bound peer (an iroh endpoint id).
For ordinary issuance, all three fields SHALL be NULL. After migration from
schema v124, existing rows SHALL read back with all three fields NULL. A device
kind SHALL be NULL or `phone`. Binding a peer SHALL succeed only for an
unrevoked token row whose bound peer is absent, and SHALL never replace a bound
peer.

`thegn pair list` SHALL display the device kind in its `device` column, using
`-` when no kind is stored. `thegn pair list --json` SHALL include the
`device_kind`, `device_policy` and `bound_peer` keys for every row. The policy
SHALL be emitted as parsed JSON when valid and as its stored string when it is
not valid JSON.

#### Scenario: A v124 row reads back with no device fields

- **WHEN** a database at schema v124 holding a live token row is opened
- **THEN** the database migrates in place, the row reads back with no device
  kind, policy or bound peer, and it still authorizes requests

#### Scenario: A bound peer is never overwritten

- **WHEN** a token row is bound to one peer and a second bind names another
  peer
- **THEN** the second bind reports no change and the row keeps the first peer
