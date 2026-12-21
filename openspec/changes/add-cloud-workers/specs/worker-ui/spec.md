# Worker UI

## ADDED Requirements

### Requirement: Worker rows show provider, model, state chip, spend and result

A cloud worker row in the sidebar and the fleet view SHALL show its provider,
requested model, a state chip, its spend and a result badge. The chip SHALL be
one of `running`, `idle`, `waiting for approval`, `paused: budget`,
`retrying`, `result waiting`, `done`, `failed` or `unknown`. A terminal
outcome SHALL take precedence over transient activity, and an open approval
SHALL take precedence over budget, retry and idle states. A create intent
without a provider reference SHALL read `unknown`.

#### Scenario: A completed worker has an uncollected result

- **WHEN** a worker completes on a provider that returns results and the result
  has not been collected
- **THEN** its row reads `result waiting` with a `[result]` badge, and after
  collection it reads `done` with a `[collected]` badge

### Requirement: Worker transcripts are event-backed, bounded and redacted

A worker pane SHALL render from the worker's retained event log, not from a
PTY. History SHALL be bounded with a visible marker for dropped lines, only
the visible window SHALL be wrapped, tool calls SHALL render as one compact
line with an output tail, and provider text SHALL be secret-redacted before it
is stored. Events SHALL be applied at most once, by log sequence and by
provider event id. Event reads SHALL run off the event loop.

#### Scenario: A pane reconnects with an overlapping replay

- **WHEN** the pane source reconnects from its cursor and the provider replays
  events it already delivered
- **THEN** no transcript line is duplicated

### Requirement: Worker verbs are capability-gated with reasons

The input line SHALL send a message only when the provider advertises
`SEND_MESSAGE` and the worker is live; Esc SHALL interrupt only when the
provider advertises `INTERRUPT`. A disabled verb SHALL show why. Rows SHALL
offer collect, cancel, raise budget and, when the provider has a web URL,
open on provider. Approval requests SHALL appear as inbox items with the
canonical requested command, preserved apart from secret redaction. Ambiguous
control characters SHALL be visibly escaped. Allow and Deny SHALL both resolve through
`workers.approve`.

#### Scenario: The provider cannot accept messages

- **WHEN** the operator types into a worker pane whose provider lacks
  `SEND_MESSAGE`
- **THEN** nothing is sent and the pane says the provider does not accept
  messages

### Requirement: Worker notifications fire on transitions

The UI SHALL notify when a result becomes ready, a worker pauses at its
budget, an approval is needed and a worker fails. A notice SHALL fire on the
transition into its condition only, and a re-attached UI SHALL seed current
conditions without notifying.

#### Scenario: The UI re-attaches to a worker with a ready result

- **WHEN** the UI starts while a worker already has a result waiting
- **THEN** no result-ready notification is repeated
