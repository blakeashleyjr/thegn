# Control Plane

## ADDED Requirements

### Requirement: Observer attach is read-only and read-scoped

An observer attach (`observer=true`) SHALL need only `read` scope, and an
interactive attach SHALL need the `sessions.attach` row (`write`). Every
transport that carries attach (HTTP WebSocket, gRPC, Iroh) SHALL route its
scope check through `required_attach_scope`. An observer's input, binary stdin
and resize messages SHALL be refused with a `no_scope` error frame and MUST NOT
reach the PTY; the first refusal on a stream SHALL be audited and the stream
SHALL stay open.

#### Scenario: A read token attaches as an observer

- **WHEN** a client holding only `read` attaches with `observer=true`
- **THEN** the upgrade succeeds and the client receives the hello frame and
  the pane snapshot

#### Scenario: Observer upstream is refused

- **WHEN** an observer sends a text input frame, a binary frame, a paste frame
  and a resize frame
- **THEN** none reaches the PTY, the PTY size is unchanged, each input and
  resize gets a `no_scope` error frame, exactly one refusal is audited, and the
  stream still answers a ping

#### Scenario: A read token is refused an interactive attach

- **WHEN** a client holding only `read` attaches without `observer=true`
- **THEN** the request is refused with 403 (`PERMISSION_DENIED` on gRPC)
  before any attach runs, and a `no_scope` audit record names
  `sessions.attach`

#### Scenario: Interactive attach is unchanged

- **WHEN** a client holding `write` attaches interactively and sends input and
  resize
- **THEN** the input and the resize reach the session and no error frame is
  sent
