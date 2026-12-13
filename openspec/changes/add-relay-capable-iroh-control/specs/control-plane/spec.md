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
