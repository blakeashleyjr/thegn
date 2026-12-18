# Control Plane

## MODIFIED Requirements

### Requirement: Implicit local Admin requires the same authenticated local principal

When `local_admin = true`, implicit Admin SHALL be granted only when a verified
local peer identity matches the daemon process identity under the existing
Unix or Windows rules. A peer reached through a connector or tunnel SHALL use
ordinary scoped token authorization even when the remote daemon observes the
same numeric UID; tunnel reachability MUST NOT create implicit same-UID Admin.
Credential selection SHALL precede local peer evaluation. Existing local
socket and named-pipe behavior remains as specified by the base requirement.
The private local pairing revoke route SHALL continue to reject any presented
credential, even when the peer matches the daemon identity.

#### Scenario: A tunnelled peer presents a scoped token

- **WHEN** a control peer arrives through a connector tunnel with a valid
  scoped token
- **THEN** it receives only the token's granted scopes

#### Scenario: Same UID succeeds implicitly on a local transport

- **WHEN** local Admin is enabled, no credential is presented, and the
  verified local peer/daemon identities match
- **THEN** the local request receives implicit Admin

#### Scenario: Unknown local identity fails closed

- **WHEN** local peer identity retrieval is unavailable and no token is
  supplied
- **THEN** authorization rejects the request rather than granting Admin

#### Scenario: Same Windows SID succeeds on a local pipe

- **WHEN** local Admin is enabled, no credential is presented, and the
  verified named-pipe client SID equals the daemon process user SID
- **THEN** the local request receives implicit Admin

#### Scenario: Unknown or mismatched Windows SID fails closed

- **WHEN** named-pipe client identity is unavailable, malformed, or differs
  from the daemon process user SID
- **THEN** authorization requires a valid scoped token or rejects the request

#### Scenario: Local Admin is disabled

- **WHEN** a same-UID peer connects with `local_admin = false`
- **THEN** it must present the ordinary scoped token

#### Scenario: A tunnelled peer has no token

- **WHEN** a peer arrives through a connector tunnel without a token
- **THEN** the request is rejected even if its process UID equals the daemon
  process UID

### Requirement: Accepted observer kinds are actually observable

The generic WebSocket, SSE, gRPC, and CLI observer subscriptions SHALL validate
kind filters against one canonical set containing only frames the observer
broadcast can emit, including the `connector` lifecycle kind. Pane-attach-only `snapshot` and
`delta` kinds MUST NOT be accepted by generic observer filters. Rejection
SHALL use the stable bad-request taxonomy and identify the supported observer
kinds. The binary WebSocket observer SHALL skip an event that exceeds the wire
payload limit and continue delivering later events on the same subscription.

#### Scenario: Connector event is observed

- **WHEN** a client subscribes to the supported `connector` observer kind
- **THEN** connector lifecycle events are delivered through the generic
  observer feed

#### Scenario: Attach frame requested from observer feed

- **WHEN** a client requests `kinds=snapshot` from the generic event endpoint
- **THEN** subscription fails explicitly instead of opening a stream that can
  never match

#### Scenario: Every accepted kind has a producer

- **WHEN** the contract test enumerates the observer kind vocabulary
- **THEN** every name maps to a generic broadcaster producer and every public
  observer transport accepts the same set

### Requirement: Session recovery is bounded and cancellation-aware

After transport loss the relay SHALL retry the exact known session within a
bounded attempt and elapsed-time budget selected for the source class. Each
source class, including connector transport, SHALL have an explicit bounded
recovery policy; one class MUST NOT silently inherit another class's retry
budget. The relay MUST retain bounded pending input, respect backpressure, and
stop when the pane is closed or detached.

#### Scenario: A transient connector outage clears

- **WHEN** connector attach attempts fail and a later attempt succeeds within
  the connector source-class budget
- **THEN** the same session is reused without a fresh open and pending input is
  delivered once

#### Scenario: A transient outage clears within the shared recovery contract

- **WHEN** two attach attempts fail and a subsequent attempt succeeds within
  the applicable source-class budget
- **THEN** the same session is reused without a fresh open and pending input is
  delivered once

#### Scenario: A connector recovery budget expires

- **WHEN** connector transport recovery exceeds its bounded attempt or elapsed
  time budget
- **THEN** recovery ends with a connector-specific diagnostic and does not open
  a replacement session

#### Scenario: A pane closes during recovery

- **WHEN** the pane owner closes its control channel during attach or backoff
- **THEN** recovery stops promptly and close-versus-detach ownership is
  respected
