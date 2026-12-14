## ADDED Requirements

### Requirement: Agents can create Linear issues through the configured account

The tracker CLI SHALL create an issue through the configured Linear account.
The request SHALL support a title, body, project, parent, labels and priority.
A dry run SHALL print the account and payload without writing. Labels and the
parent SHALL be resolved before the create mutation, and unknown labels SHALL
fail before any write.

#### Scenario: Dry-run creation has no side effects

- **WHEN** an operator invokes tracker creation with `--dry-run`
- **THEN** the CLI prints the request payload and performs no tracker write

#### Scenario: A child issue includes resolved parent and labels

- **WHEN** an operator creates an issue with a parent and existing labels
- **THEN** Linear receives the parent id and label ids in the create mutation

### Requirement: Tracker batch creation preflights bounded children

Tracker creation SHALL accept at most 50 child drafts. The CLI SHALL validate
all titles and resolve all requested labels before its first mutation. If a
later mutation fails, the result SHALL identify the exact successful prefix
and SHALL NOT retry any request automatically.

### Requirement: Agent tracker creation is explicitly granted

The control API and MCP SHALL expose `issues.create` only with the tracker-write
grant. The capability SHALL be denied by default, and a lead-confined caller
SHALL use the confined outward-write approval path.

### Requirement: Closing reports a completed status when commenting fails

`issue tracker close` SHALL mark the issue Done before posting an optional
comment. If the comment fails, the command SHALL explicitly report that the
issue is already closed.
