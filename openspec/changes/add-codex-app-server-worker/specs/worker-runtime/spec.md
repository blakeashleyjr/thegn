# Worker Runtime

## ADDED Requirements

### Requirement: The Codex app-server worker is interactive and bills the plan

The `codex-app-server` provider SHALL drive one Codex app-server thread per
worker. It SHALL tag each thread with the worker's ledger id before the first
turn starts. A message sent during an active turn SHALL steer that turn with
its expected turn id, and a message sent after an interrupt SHALL start a new
turn. App-server approval requests SHALL surface as worker approvals and be
answered with accept or decline. Server requests the worker does not handle
SHALL be answered with an error. The provider SHALL report the `included`
billing class and refuse a metered request.

#### Scenario: A message arrives while a turn runs

- **WHEN** the user sends a message to a worker whose turn is in progress
- **THEN** the provider calls `turn/steer` with that turn's id and starts no
  new turn

#### Scenario: The worker is interrupted and redirected

- **WHEN** the user interrupts a running turn and then sends a message
- **THEN** the worker stays running and the message starts a new turn

#### Scenario: The app-server asks for an unsupported input

- **WHEN** the app-server sends a server request that is not an approval
- **THEN** the provider answers it with a JSON-RPC error

### Requirement: The plan token stays out of durable state

The plan access token SHALL reach the box only as the `ACCESS_TOKEN`
environment variable of the app-server process. It SHALL NOT be written to
the box configuration, argv, the worker ledger or the event log. Token renewal
SHALL restart the app-server and resume every live thread.

#### Scenario: The token is renewed

- **WHEN** the provider reconnects to a restarted app-server
- **THEN** it completes the handshake, calls `thread/resume` for each live
  thread, and closes in the log any approval that the old process owned

### Requirement: Plan limits are rate limits

A JSON-RPC error carrying `subscription_sharing_usage_limit_exceeded` or HTTP
status 429 SHALL map to a rate-limited provider error. The error SHALL honour
the server's retry time when one is given. A turn that fails on the plan
limit SHALL fail the worker with a log note naming the limit.

#### Scenario: The weekly cap is reached

- **WHEN** `turn/start` fails with the plan-limit code and a retry time
- **THEN** the provider reports rate limited with that retry time
