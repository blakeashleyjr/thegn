## ADDED Requirements

### Requirement: Device tokens are honoured only from their bound endpoint

An authenticated device token SHALL be accepted only when the connection's
authenticated peer is the Iroh endpoint id stored in that token's `bound_peer`.
A missing bound peer, missing peer identity, or any non-Iroh or mismatched peer
SHALL be refused with HTTP 401 and the same `invalid or revoked token` response
used for an unknown token. A peer mismatch SHALL emit a `device_policy` audit
record carrying the token's pairing id and the requested capability. The
bound endpoint SHALL continue to be subject to the token's scopes and device
policy. WebSocket and SSE upgrades SHALL apply this check before upgrading.

#### Scenario: A device token arrives over TCP or a local socket

- **WHEN** a device bearer is presented without an Iroh peer identity, or from
  a Unix or Windows pipe peer
- **THEN** the request is refused with the generic unauthorized response and
  the device-policy refusal is audited with the pairing id

#### Scenario: A device token arrives from another Iroh endpoint

- **WHEN** a device bearer is presented from an Iroh endpoint other than its
  bound peer
- **THEN** the request is refused with the generic unauthorized response and
  the mismatch audit record identifies the pairing and capability

#### Scenario: A device token has no bound peer

- **WHEN** a device bearer whose `bound_peer` is NULL is presented from an Iroh
  endpoint
- **THEN** the request is refused with the generic unauthorized response and
  the refusal is audited with the pairing id

#### Scenario: A device token arrives from its bound endpoint

- **WHEN** a device bearer is presented from its bound Iroh endpoint
- **THEN** authentication succeeds and the ordinary scope and device-policy
  checks decide whether the requested operation is allowed

#### Scenario: A device token requests a WebSocket or SSE upgrade

- **WHEN** a device bearer requests a WebSocket or SSE route from a peer other
  than its bound endpoint
- **THEN** the shared authentication check refuses the request before the
  protocol upgrade
