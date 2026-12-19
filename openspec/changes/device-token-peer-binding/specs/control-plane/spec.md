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

## MODIFIED Requirements

### Requirement: Device credentials are verified and policy-checked over HTTP

After a control token's secret is verified, a row with a device kind SHALL
carry a parseable stored device policy and its stored bound peer into the
authorization context. Missing or invalid policy SHALL reject the credential
as unauthorized, including when the request also has a same-UID Unix peer.
Device credentials SHALL take precedence over implicit local Admin when
presented, SHALL never receive implicit local Admin, and SHALL never be Lead-
confined by their label or listener. `AuthCtx::local_admin()` and ordinary
token rows SHALL have no device context. The HTTP authorization gate SHALL
first require that the authenticated peer is the Iroh endpoint stored in the
device credential's `bound_peer`. After peer authentication, the required
scope SHALL be checked first, followed by the stored device policy. A policy
refusal SHALL return HTTP 403 with the policy refusal text and emit an audit
record with outcome `device_policy` before any handler action. A missing scope
SHALL retain the existing `no_scope` outcome. Device policy checks the routed
verb and the decoded request shape; PTY input length SHALL include the
appended Enter byte. The separately mounted gRPC adapter SHALL reject device
credentials before scope or implicit Admin is granted. Session and worktree
target restrictions are specified by M-POL-6.

#### Scenario: Device policy permits an in-scope HTTP verb

- **WHEN** a device bearer has a valid secret, its authenticated peer matches
  its bound Iroh endpoint, it has a parseable stored policy and the required
  scope, and the policy allows the routed verb
- **THEN** HTTP allows the request and authentication loads the policy and
  bound peer into the authorization context

#### Scenario: A policy refusal is returned and audited before dispatch

- **WHEN** a peer-authenticated, scoped device bearer requests a verb that its
  policy refuses
- **THEN** HTTP returns 403 with the refusal text, emits one
  `thegn::control::audit` record with outcome `device_policy`, and does not
  invoke the handler action

#### Scenario: Scope remains required for policy-allowed verbs

- **WHEN** a peer-authenticated device policy allows a verb but its bearer
  lacks the required scope
- **THEN** HTTP rejects the request with the existing `no_scope` audit
  outcome before checking device policy

#### Scenario: The default phone policy allows identity and session listing

- **WHEN** a phone bearer from its bound Iroh endpoint with read scope requests
  `me` or `sessions.list`
- **THEN** HTTP allows both requests under the default phone policy

#### Scenario: The default phone policy refuses session opening, killing and pairing

- **WHEN** a phone bearer from its bound Iroh endpoint with admin scope
  requests `sessions.open`, `sessions.kill`, or pairing issuance
- **THEN** HTTP refuses each request under device policy and dispatches no
  handler action

#### Scenario: Device input limits include Enter

- **WHEN** a phone bearer from its bound Iroh endpoint sends decoded PTY input
  whose size equals the stored cap after Enter is appended
- **THEN** HTTP allows the request, while input one byte above the cap is
  refused before dispatch

#### Scenario: Device policy is missing or corrupt

- **WHEN** a device bearer from its bound Iroh endpoint has no policy or its
  policy cannot be parsed
- **THEN** HTTP authentication returns the existing unauthorized response,
  even for a same-UID Unix peer

#### Scenario: Device credentials are presented on a local or gRPC transport

- **WHEN** a device bearer is presented with a matching local peer or to gRPC
- **THEN** the bearer is evaluated as a credential, never as implicit Admin,
  and gRPC rejects it before granting scope

#### Scenario: Tokenless same-UID local access remains available

- **WHEN** a same-UID Unix peer sends no bearer credential
- **THEN** existing implicit local Admin and local-only management behavior
  remain available
