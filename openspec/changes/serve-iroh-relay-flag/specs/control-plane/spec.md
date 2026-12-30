## ADDED Requirements

### Requirement: Relay mode uses the configured Iroh policy

With the `iroh` feature, `thegn serve --iroh-relay` SHALL start the Iroh
control listener using the `[serve.iroh]` policy (`custom` or `n0`) and SHALL
refuse to start the listener when `serve.iroh.relay` is `"off"`, naming that
config key. Relay mode SHALL print its peer ID, any concrete direct IP
addresses and the relay URL in use. It SHALL emit one warning line when using
n0's public relays, explaining their connection-metadata exposure. When no configured
relay answers within the bounded startup wait, `thegn serve` SHALL warn, keep
running and serve its other listeners, and SHALL print the relay details once
a relay connects. An invalid relay configuration SHALL still fail startup. Direct
mode (`--iroh-direct`) remains direct-only and disables relays. Both modes
retain the existing control authority, pairing, and transport boundaries
defined by the direct Iroh pairing requirement.

#### Scenario: Relay flag with relay off refuses

- **WHEN** the user starts `thegn serve --iroh-relay` with
  `serve.iroh.relay = "off"`
- **THEN** startup refuses before starting the Iroh control listener and names
  `serve.iroh.relay`

#### Scenario: n0 relay warns

- **WHEN** the user starts relay mode with `serve.iroh.relay = "n0"`
- **THEN** startup prints the relay URL and one warning that n0's public
  relays see connection metadata but not content

#### Scenario: Relay and direct flags conflict

- **WHEN** the user passes both `--iroh-relay` and `--iroh-direct`
- **THEN** the CLI reports an argument conflict

#### Scenario: Relay unreachable at startup

- **WHEN** relay mode starts with a valid relay URL whose server is unreachable
- **THEN** `thegn serve` stays running, its control socket answers, `/health`
  returns HTTP 200 and `/ready` returns HTTP 503 with the relay marked not ready
  and a reason that names the host and port of each configured custom relay
- **WHEN** the relay becomes reachable later
- **THEN** `thegn serve` prints the peer ID and relay URL without a restart

#### Scenario: Invalid relay URL

- **WHEN** relay mode starts with an invalid entry in `serve.iroh.relay_urls`
- **THEN** startup is refused before any listener starts, and the logged cause
  names the entry's index and why it is invalid, without repeating the URL
