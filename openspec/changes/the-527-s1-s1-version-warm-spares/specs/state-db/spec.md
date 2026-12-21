### Requirement: Warm-spare ownership rows are generation and version fenced

New warm-spare ownership rows SHALL persist a canonical
`provider:owner:resource` scope, a unique provisioning attempt ID, provider
resource generation, and monotonically increasing row version. Attempt IDs
SHALL remain unavailable after their row is deleted. Existing rows SHALL
remain available to reconciliation but SHALL have no generation authority.
Mutations of new rows SHALL match attempt ID, resource generation, expected
state where applicable, and expected row version. Name-only writers SHALL NOT
replace, publish, transition, or remove owned rows.

#### Scenario: A legacy spare is retained without generation authority

- **WHEN** the migration runs on a database containing warm-spare rows
- **THEN** it preserves their reconciliation fields and leaves provider scope,
  attempt ID, and resource generation unset

#### Scenario: A stale attempt cannot match a later row lifetime

- **WHEN** an owned spare is deleted and its attempt ID is used for a later
  insertion
- **THEN** the insertion is rejected, and a fresh attempt ID does not match a
  stale mutation from the deleted row

#### Scenario: An owned spare transition uses the exact current identity

- **WHEN** a writer transitions an owned spare with its matching attempt ID,
  resource generation, state, and row version
- **THEN** the database applies the transition and increments the row version
- **WHEN** any identity or expected version is stale
- **THEN** the database rejects the mutation without changing the row

#### Scenario: An owned spare delete uses exact identity and version

- **WHEN** a name-only writer deletes an owned row, including in `deleting`
- **THEN** the database refuses the delete
- **WHEN** the owned delete path matches attempt ID, resource generation, and
  row version
- **THEN** it removes the row and clears its one-use authorization
