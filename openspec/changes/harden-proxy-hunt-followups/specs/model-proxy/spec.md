# Model proxy

## ADDED Requirements

### Requirement: Buffered upstream bodies are bounded

The proxy MUST NOT buffer more than 64 MiB of a successful (2xx) upstream body
on any buffered dispatch path. A successful body that exceeds the bound SHALL
fail that attempt as a network error so the router falls through to the next
lane; a non-2xx body SHALL be truncated for classification rather than failed.

#### Scenario: A success body over the cap falls through

- **WHEN** a lane answers HTTP 200 with a body larger than 64 MiB
- **THEN** the attempt fails as a network error after reading beyond 64 MiB,
  subject to the configured read deadlines
- **AND** a body exactly 64 MiB long is accepted only after its end is confirmed

## MODIFIED Requirements

### Requirement: Signed attribution protects inference dispatch

OpenAI Chat Completions and Anthropic Messages SHALL accept the attribution key
from `Authorization: Bearer` or `x-api-key`, verify its host HMAC signature and
expiry, and reject missing, invalid, or expired keys before budget evaluation
or upstream dispatch. The usage-snapshot endpoint (`POST /usage`) SHALL accept
only the host usage-push token, derived from the host secret under its own HMAC
domain and never injected into an agent environment. It MUST reject a missing
or invalid token with HTTP 401 and a valid inference attribution key with HTTP
403, in both cases without changing the snapshot, because a push replaces the
process-wide snapshot that usage-aware ordering reads for every caller. The host SHALL mint keys for opted-in launches
only after a challenge response proves the listener's HMAC identity and
matching identity protocol version. These keys establish the current caller
attribution boundary; issuer, audience, session revocation, and provenance
changes remain separately owned work and are not implied here. Health,
model-listing, token-estimate, metrics, resolved-route, and stats endpoints do
not consume this request attribution key in the current implementation. The
sandbox owner accepts each enforced backend against THE-2255 evidence; no
backend is accepted as enforced by this contract alone. The listener defaults
to loopback; a non-loopback address is currently accepted with a doctor/config
warning, so these auxiliary routes have no remote access-control guarantee. A
release MUST NOT advertise remote exposure as protected without a separate
access control boundary and backend-specific evidence.

#### Scenario: Invalid attribution never reaches an upstream

- **WHEN** an inference request omits its attribution key or presents a
  malformed, incorrectly signed, or expired key
- **THEN** the proxy rejects it and does not dispatch to a provider

#### Scenario: A usage push without valid push credentials is refused

- **WHEN** a process posts a usage snapshot with a missing or invalid
  usage-push token
- **THEN** the proxy answers HTTP 401 and lane ordering keeps the previous
  snapshot

#### Scenario: An agent key cannot replace the usage snapshot

- **WHEN** a caller presents a valid, unexpired inference attribution key to
  `POST /usage`
- **THEN** the proxy answers HTTP 403 and the usage snapshot is unchanged

The usage-push token MUST NOT be accepted as an inference attribution key.

#### Scenario: Host refuses an untrusted or incompatible listener

- **WHEN** an opted-in agent launch probes a listener that cannot prove the
  host secret or reports a different identity protocol version
- **THEN** the host skips proxy environment injection and launches the agent
  with its normal direct-provider environment
