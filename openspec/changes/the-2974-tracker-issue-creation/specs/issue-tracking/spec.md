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
