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

The provider SHALL surface `item/agentMessage/delta` text while a turn is
active. Collection SHALL return a readable transcript assembled from saved
thread items. If app-server pagination still has a continuation cursor at the
adapter's page limit, the transcript SHALL explicitly report truncation.

#### Scenario: A message arrives while a turn runs

- **WHEN** the user sends a message to a worker whose turn is in progress
- **THEN** the provider calls `turn/steer` with that turn's id and starts no
  new turn

#### Scenario: The worker is interrupted and redirected

- **WHEN** the user interrupts a running turn and then sends a message
- **THEN** the worker stays running and the message starts a new turn

#### Scenario: A steer races with turn completion

- **WHEN** `turn/steer` is rejected after the active turn completes or fails
- **THEN** the provider does not start another turn for a terminal worker

#### Scenario: A response streams while the turn is active

- **WHEN** app-server sends `item/agentMessage/delta`
- **THEN** the delta is available in worker events before turn completion

#### Scenario: Reconnected transcript history is truncated

- **WHEN** `thread/items/list` still has a continuation cursor at the page
  limit
- **THEN** collection returns the available history and marks it truncated

#### Scenario: The app-server asks for an unsupported input

- **WHEN** the app-server sends a server request that is not an approval
- **THEN** the provider answers it with a JSON-RPC error

### Requirement: Plan credentials follow the registered self-hosted flow

The app SHALL persist the issued SIWC `client_id` and a protected credential
record under the user's control. For each runtime it SHALL persist that
runtime's stable `ext_agent_host_id`. A self-hosted box SHALL receive the
selected protected credential record over a secure channel, preserve its own
host ID, and own subsequent token refreshes. The app-server child SHALL receive
the current access token only as `ACCESS_TOKEN`; credentials SHALL NOT appear
in config, argv, the worker ledger or events. Renewal SHALL refresh the record,
restart app-server with the new access token, and resume live threads.

### Requirement: Plan usage is enabled only for an eligible and authorized box

The runtime route SHALL remain disabled until owner registration and
eligibility are evidenced. Before background work, the user SHALL expressly
authorize it. The selected remote runtime SHALL be controlled exclusively by
that user and SHALL use plan access only for the connected application.

### Requirement: The plan endpoint and hosted-tool limits are explicit

The `openai_chatgpt_plan` provider SHALL use only
`https://api.openai.com/v1`, `wire_api = "responses"`,
`requires_openai_auth = false`, and `supports_websockets = false`. The route
SHALL document that hosted image generation, file search, Code Interpreter,
native computer use, hosted MCP/connectors, and `tool_search` are unsupported.
Web search availability SHALL be described as dependent on model and
account/workspace policy.

#### Scenario: The token is renewed

- **WHEN** the provider reconnects to a restarted app-server
- **THEN** it completes the handshake, calls `thread/resume` for each live
  thread, and closes in the log any approval that the old process owned

#### Scenario: Renewal cannot resume one tracked thread

- **WHEN** the replacement connection handshakes but one of several live
  threads cannot resume
- **THEN** reconnect attempts the remaining threads and operations on the lost
  thread report its failure

#### Scenario: Registration or box authorization is incomplete

- **WHEN** no owner registration evidence, protected refresh-capable
  credential record, or explicit background consent is available
- **THEN** normal worker routing does not expose the provider

### Requirement: Plan limits are rate limits

A JSON-RPC error carrying `subscription_sharing_usage_limit_exceeded` or HTTP
status 429 SHALL map to a rate-limited provider error. The error SHALL honour
the server's retry time when one is given. A turn that fails on the plan
limit SHALL fail the worker with a log note naming the limit.

#### Scenario: The weekly cap is reached

- **WHEN** `turn/start` fails with the plan-limit code and a retry time
- **THEN** the provider reports rate limited with that retry time
