## ADDED Requirements

### Requirement: The graphical client library reaches a host over Iroh

With its `iroh` feature on a native target, `thegn-client` SHALL provide an
Iroh transport that reaches a host's direct Iroh control listener by endpoint
ID over the control ALPN, without address lookup. It SHALL keep one QUIC
connection for the transport's lifetime and open one bidirectional stream per
HTTP exchange or WebSocket, SHALL dial a fresh connection when the previous
one is closed, and SHALL send the bearer token on every request. It SHALL
refuse, before dialling, an empty or header-unsafe token, an address with no concrete IP socket address when
relays are disabled, a relay URL unless relays are allowed, a relay URL that
carries credentials, and any custom or unknown address transport. The browser
(wasm32) build SHALL NOT link the Iroh dependency.
The transport SHALL require a caller-provided Iroh secret key and use it to
bind its local endpoint, preserving client peer identity across transport
recreation. It SHALL rank streams with the shared
`thegn_proto::stream_class` table: attach streams above control requests and
`/v1/views`, and those above `/v1/events`. It SHALL treat a wall-clock advance
that exceeds the monotonic-clock advance by more than five seconds between
uses as a resume from suspend, and dial a fresh connection before the next
stream instead of reusing the old one. While an Iroh WebSocket is established,
it SHALL check for a resume at least once per second, close the stale connection,
and report the WebSocket closed so the client can reconnect. Request deadline
cleanup SHALL not wait beyond the deadline or invalidate a different
connection that replaced the one used by the expired exchange. A request or
WebSocket upgrade that times out or fails SHALL reset only its own stream. The
transport SHALL then probe the connection that carried it in the background,
and SHALL close that connection only when the host does not answer the probe
within 5 seconds. A probe that cannot get a stream because the host's stream
limit is in use SHALL NOT close the connection.

#### Scenario: Attach and view streams run over Iroh

- **WHEN** a GUI attaches a pane or subscribes to view topics through the Iroh
  transport
- **THEN** it receives the same greeting, snapshot, delta, reconnect and
  resnapshot behaviour as over the local unix socket

#### Scenario: Requests share one connection

- **WHEN** a GUI makes several control requests through one Iroh transport
- **THEN** they ride a single QUIC connection, each on its own stream

#### Scenario: One request stalls while a terminal is attached

- **WHEN** a request or WebSocket upgrade exceeds its deadline while an attach
  stream is open and the host still answers on the connection
- **THEN** only the timed-out stream is reset, and the attach stream keeps
  delivering output on the same connection

#### Scenario: The host stops answering

- **WHEN** an exchange times out and the host does not answer the liveness
  probe that follows
- **THEN** the transport closes the connection and the next request dials a new
  one

#### Scenario: The host expires an idle connection

- **WHEN** the host closes the transport's connection after its idle timeout
- **THEN** the next request dials a new connection and succeeds

#### Scenario: The machine resumes from suspend

- **WHEN** the machine sleeps for more than five seconds and the GUI then
  makes a request through the transport
- **THEN** the transport closes the connection from before the suspend and
  carries the request on a new one

#### Scenario: An established WebSocket resumes after suspend

- **WHEN** the machine sleeps for more than five seconds while a GUI WebSocket
  is established
- **THEN** the transport detects the resume within one second, closes the old
  connection, and the next WebSocket upgrade dials a fresh connection without
  an unrelated request

#### Scenario: A relay address under a direct-only transport

- **WHEN** a direct-only Iroh transport is built for an address that names a
  relay URL
- **THEN** construction fails without dialling anything

### Requirement: The graphical client library redeems an invitation over Iroh

With its `iroh` feature on a native target, `thegn-client` SHALL provide a
pairing call that redeems a parsed invitation's code over Iroh with a
caller-provided secret key. It SHALL send only `POST /v1/pair`, without a bearer
token, and SHALL refuse an invalid invitation or a malformed code before
dialling. It SHALL dial only the direct addresses and relays the invitation
names. It SHALL return the control token, its approval state and, for a device
pairing, the device kind and policy summary. The Iroh transport itself SHALL
still refuse an empty token.

#### Scenario: A phone onboards over Iroh

- **WHEN** a client redeems a phone invitation, saves the secret key and the
  returned token, and the operator approves the pairing
- **THEN** a transport built from the saved key and token gets 200 from
  `/v1/me`

#### Scenario: The pairing is not approved yet

- **WHEN** a client redeems a phone invitation
- **THEN** the reply reports `approved` as false with the device policy, and the
  token is refused until the operator approves it
