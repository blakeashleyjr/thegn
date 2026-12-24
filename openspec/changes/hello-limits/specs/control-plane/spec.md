## ADDED Requirements

### Requirement: Hello advertises the enforced limits

The daemon's HTTP and WebSocket `Hello` SHALL carry a `limits` object with the
stream, connection, request body, attach input, paste, WebSocket ticket and
idempotency caps it enforces. A client MUST treat a missing field as not
advertised, never as unlimited, and MUST ignore unknown fields and values of the
wrong type rather than reject the greeting. An empty `limits` SHALL be omitted.

#### Scenario: A client refuses an oversized paste locally

- **WHEN** the daemon advertised `limits.paste_bytes` and a client is asked to
  paste more than that
- **THEN** the client reports the paste as too large and sends nothing

#### Scenario: An older daemon advertises no limits

- **WHEN** a `Hello` has no `limits`
- **THEN** the client accepts the greeting and applies no advertised limit

#### Scenario: A malformed limit does not break the greeting

- **WHEN** a `Hello` carries a limit of the wrong type or an unknown limit
- **THEN** the greeting is accepted and that limit reads as not advertised

### Requirement: Feature names come from one registry

Every feature string the daemon advertises in `Hello.features` SHALL be defined
once in the protocol crate's feature registry, and daemon and shared client code
SHALL refer to it by constant.

#### Scenario: A feature literal is added outside the registry

- **WHEN** production code under `crates/` spells a registered feature as a
  string literal outside the registry
- **THEN** the registry's test fails and names the file and line
