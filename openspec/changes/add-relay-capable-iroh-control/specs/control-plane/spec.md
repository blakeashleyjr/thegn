## ADDED Requirements

### Requirement: Iroh control endpoint supports an opt-in relay policy

The Iroh control endpoint builder SHALL accept a relay policy of `Disabled`,
`Custom` (an explicit, non-empty list of relay URLs) or `N0` (the n0 default
relays). `Disabled` SHALL be the default and SHALL behave exactly as the
direct listener. `Custom` and `N0` SHALL only add a home relay; every policy
SHALL use the same control ALPN, SHALL keep address lookup disabled, and SHALL
serve the existing control router with token-only authorization and the
Iroh-authenticated peer endpoint ID as metadata, however the peer connected.

The control address for a policy SHALL carry the endpoint ID and the concrete
direct IP socket addresses. In a relay mode it SHALL also carry the home relay
URL and MAY carry no direct IP address; with `Disabled` it SHALL carry no
relay URL and SHALL fail when no concrete direct IP address exists. Waiting
for a home relay SHALL be bounded, and a timeout SHALL fail with an error that
names the configured relays.

#### Scenario: Disabled policy matches the direct listener

- **WHEN** the control endpoint is bound with the `Disabled` policy
- **THEN** its control address has concrete direct IP addresses and no relay
  URL, and address lookup is empty

#### Scenario: Custom relay policy reports the home relay

- **WHEN** the control endpoint is bound with a `Custom` policy naming a
  reachable relay
- **THEN** its control address carries that relay URL and the endpoint ID,
  and address lookup is still empty

#### Scenario: Relay mode without a direct IP

- **WHEN** a relay-mode endpoint has a home relay but no concrete direct IP
- **THEN** the control address is still produced with the relay URL only

#### Scenario: The home relay is unreachable

- **WHEN** a relay-mode endpoint cannot reach any configured relay
- **THEN** producing the control address fails within the bounded wait with
  an error naming the configured relay URLs

### Requirement: Iroh control client dials a relay only under an explicit policy

The control client SHALL default to `Disabled`, which SHALL preserve direct-only
dialing and refuse any address containing a relay URL. Under `Custom` or `N0`,
the client MAY dial relay URLs carried by the address, including when the
address has no direct IP. `Custom` SHALL refuse relay URLs absent from its own
list. Custom and unknown address transports SHALL always be refused, and
address lookup SHALL remain cleared. The client relay map SHALL contain only
relay URLs carried by that peer address, even when the selected policy permits
additional relays. Relay URLs containing userinfo or a query SHALL be refused
before they are passed to Iroh.

#### Scenario: Default client policy refuses a relay address

- **WHEN** a client uses `Disabled` with an address containing a relay URL
- **THEN** dialing fails with the direct-control relay refusal

#### Scenario: Custom client policy refuses an unlisted relay

- **WHEN** a client uses `Custom` and the address carries a relay URL outside
  its configured list
- **THEN** dialing fails with a redacted policy mismatch error

#### Scenario: Relay-only address pairs and reconnects

- **WHEN** a client uses `Custom` with an address containing only its listed
  relay URL
- **THEN** pairing and a subsequent authenticated `me` request succeed

#### Scenario: Configured relay omitted from the peer address receives no traffic

- **WHEN** a client policy permits a relay URL that is absent from the peer
  address
- **THEN** the client does not connect to that relay

#### Scenario: A listed relay URL containing credentials is refused

- **WHEN** a client uses `Custom` with a matching relay URL containing userinfo
  or a query
- **THEN** dialing fails before the URL is passed to Iroh and the error omits
  the credential material

### Requirement: Iroh control client reports its selected path

The Iroh control client SHALL expose the selected direct IP or relay URL at
`/v1/me` response completion when a path is selected. It SHALL NOT substitute
an open but unselected path. `thegn pair direct me` SHALL print
that path as `path: direct <ip:port>` or `path: relay <url>`, and `--json`
SHALL include `"path": {"kind": "direct"|"relay", "addr": "..."}` (or
`null` when no path is available). This is client-side reporting and SHALL NOT
require a daemon change.

#### Scenario: Direct loopback connection reports a direct path

- **WHEN** an Iroh client requests `/v1/me` over a direct loopback connection
- **THEN** the reply includes the selected direct IP socket address

#### Scenario: Relay-only address reports a relay path

- **WHEN** an Iroh client requests `/v1/me` through a relay-only address
- **THEN** the reply includes the selected relay URL

#### Scenario: No selected path is reported as unavailable

- **WHEN** an Iroh client completes `/v1/me` while its connection has open
  paths but no selected path
- **THEN** the reply reports no path, text prints `path: unknown`, and JSON
  includes `"path": null`
