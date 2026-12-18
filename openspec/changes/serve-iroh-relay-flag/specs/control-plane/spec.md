## MODIFIED Requirements

### Requirement: Direct Iroh pairing uses the existing scoped control authority

The opt-in direct Iroh control listener SHALL use a dedicated control ALPN,
explicit direct IP socket addresses, and an endpoint ID authenticated by the
Iroh handshake. Direct mode (`--iroh-direct`) SHALL disable relays;
`--iroh-relay` SHALL use the `[serve.iroh]` policy (`custom` or `n0`) and SHALL
refuse to start when `serve.iroh.relay` is `"off"`, naming that config key.
Relay mode SHALL print its peer ID, any concrete direct IP addresses and the
relay URL in use. It SHALL emit one warning line when using n0's public relays,
explaining their connection-metadata exposure. Address lookup SHALL remain
disabled in every mode. Both modes SHALL serve the existing control router
with implicit local administration disabled. Pairing SHALL redeem the
existing expiring single-use code and every later request SHALL verify the
resulting scoped token against the existing revocation store. The direct
control transport SHALL remain separate from sandbox `ExecReq` transport and
existing SSH/dumbpipe host behavior.

#### Scenario: A direct invitation is redeemed and reused

- **WHEN** a peer redeems a valid invitation and then reconnects to the
  invited endpoint ID using its explicit direct addresses
- **THEN** the peer receives only the code's scopes and can make an authorized
  control request over the separate Iroh control ALPN

#### Scenario: Direct control has no implicit local administrator

- **WHEN** a QUIC peer connects to the direct control listener without a
  bearer token
- **THEN** protected routes reject the request even if the listener process
  also owns a local Unix socket that grants same-UID administrator access

#### Scenario: Direct pairing is revoked or cannot be redeemed

- **WHEN** a code is expired, already redeemed, or presented to a different
  endpoint, or a redeemed token is revoked
- **THEN** the normal pairing/authentication path refuses it and does not grant
  broader local administrator authority

#### Scenario: No direct IP path exists

- **WHEN** the invited peer cannot reach an explicit IP socket address
- **THEN** connection fails with a direct-connect error; the client does not
  query an address lookup service or fall back to a relay

#### Scenario: Relay flag with relay off refuses

- **WHEN** the user starts `thegn serve --iroh-relay` with
  `serve.iroh.relay = "off"`
- **THEN** startup refuses before opening daemon state and names
  `serve.iroh.relay`

#### Scenario: n0 relay warns

- **WHEN** the user starts relay mode with `serve.iroh.relay = "n0"`
- **THEN** startup prints the relay URL and one warning that n0's public
  relays see connection metadata but not content

#### Scenario: Relay and direct flags conflict

- **WHEN** the user passes both `--iroh-relay` and `--iroh-direct`
- **THEN** the CLI reports an argument conflict
