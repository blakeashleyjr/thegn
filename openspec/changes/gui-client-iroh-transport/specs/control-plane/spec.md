## ADDED Requirements

### Requirement: The graphical client library reaches a host over Iroh

With its `iroh` feature on a native target, `thegn-client` SHALL provide an
Iroh transport that reaches a host's direct Iroh control listener by endpoint
ID over the control ALPN, without address lookup. It SHALL keep one QUIC
connection for the transport's lifetime and open one bidirectional stream per
HTTP exchange or WebSocket, SHALL dial a fresh connection when the host has
closed the previous one or a request on it failed underneath, and SHALL send
the bearer token on every request. It SHALL refuse, before dialling, an empty
or header-unsafe token, an address with no concrete IP socket address when
relays are disabled, a relay URL unless relays are allowed, a relay URL that
carries credentials, and any custom or unknown address transport. The browser
(wasm32) build SHALL NOT link the Iroh dependency.
The transport SHALL require a caller-provided Iroh secret key and use it to
bind its local endpoint, preserving client peer identity across transport
recreation. It SHALL assign priority 10 to control requests and `/v1/views`
streams, 0 to `/v1/events`, and -10 to attach streams. Request deadline
cleanup SHALL not wait beyond the deadline or invalidate a different
connection that replaced the one used by the expired exchange. A timed-out
WebSocket upgrade SHALL invalidate the connection that carried the upgrade.

#### Scenario: Attach and view streams run over Iroh

- **WHEN** a GUI attaches a pane or subscribes to view topics through the Iroh
  transport
- **THEN** it receives the same greeting, snapshot, delta, reconnect and
  resnapshot behaviour as over the local unix socket

#### Scenario: Requests share one connection

- **WHEN** a GUI makes several control requests through one Iroh transport
- **THEN** they ride a single QUIC connection, each on its own stream

#### Scenario: The host expires an idle connection

- **WHEN** the host closes the transport's connection after its idle timeout
- **THEN** the next request dials a new connection and succeeds

#### Scenario: A relay address under a direct-only transport

- **WHEN** a direct-only Iroh transport is built for an address that names a
  relay URL
- **THEN** construction fails without dialling anything
