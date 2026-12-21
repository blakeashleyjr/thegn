# Inbox

## ADDED Requirements

### Requirement: Slack Socket Mode is explicit and workspace restricted

Slack Socket Mode SHALL be disabled by default. When enabled, its app token
MUST be a SecretRef and its workspace allowlist MUST be non-empty. The adapter
MUST NOT resolve the token while disabled and MUST open connections only to the
Slack Socket Mode API and a secure Slack-provided websocket URL.

#### Scenario: Disabled adapter

- **WHEN** `[inbox.slack_socket]` is absent or `enabled = false`
- **THEN** no Slack connection is opened and no event is emitted

#### Scenario: Workspace admission

- **WHEN** an envelope belongs to a workspace in `allowed_workspaces`
- **THEN** its eligible mention or thread reply may be normalized
- **WHEN** an envelope belongs to any other workspace
- **THEN** it is acknowledged and emits no event

### Requirement: Socket Mode events have stable normalized identities

The adapter SHALL acknowledge identifiable event envelopes, suppress bot
messages and duplicate deliveries, and normalize app mentions and thread replies
with stable delivery, channel, thread and actor identities. Reconnecting SHALL
preserve duplicate suppression state. The adapter SHALL emit structured events
without starting an agent run.

#### Scenario: Mention and reply normalization

- **WHEN** an allowed workspace sends an app mention or a reply in a thread
- **THEN** the emitted event carries stable delivery, workspace/channel,
  workspace/channel/root-message and workspace/user identities

#### Scenario: Duplicate and bot echo

- **WHEN** an already-delivered event or a bot-authored message is received
- **THEN** the envelope is acknowledged and no event is emitted

#### Scenario: Reconnect

- **WHEN** a previously seen event is redelivered on a new socket connection
- **THEN** it is acknowledged but suppressed
