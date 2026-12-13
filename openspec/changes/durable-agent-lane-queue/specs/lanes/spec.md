## ADDED Requirements

### Requirement: Durable lane queue rows

The state database SHALL store lane attempts with a stable queue, issue,
attempt identity and lifecycle state. A queue insertion for an existing
`(queue, issue, attempt)` SHALL return the existing row without changing its
stored selections or creating a duplicate event. New rows SHALL store the
canonical issue spelling. Lane issue identity SHALL compare issue ids after
Unicode lowercase conversion. When a matching legacy row has a different
spelling, including uppercase spelling written by an earlier version, the
existing row and its stored spelling SHALL be preserved because the original
spelling cannot be recovered.

#### Scenario: Repeated add is idempotent

- **WHEN** the same issue is added to the same queue for the same attempt
- **THEN** both calls identify the same lane row and only the first call
  creates its queued event

#### Scenario: Unicode case variants share a lane

- **WHEN** issue ids that differ only by Unicode letter case are added to the
  same queue
- **THEN** both calls identify one lane, the newly created row keeps the
  canonical spelling from the first call, and only one queued event exists

#### Scenario: Re-adding an issue reuses its legacy uppercase row

- **GIVEN** an earlier version stored a lane issue using uppercase conversion
- **WHEN** the issue is added again using its canonical spelling
- **THEN** the existing lane is returned without a duplicate event, and its
  stored legacy spelling remains unchanged

### Requirement: Pure lane slot and queue selection policy

Core policy SHALL determine whether another lane may start from the running
count and configured slot count. It SHALL select queued rows by descending
priority and ascending row id, without depending on host I/O or database access.

#### Scenario: Resizing below current running count blocks new starts

- **WHEN** the configured slot count is reduced below the number of running
  lanes
- **THEN** the policy refuses additional starts until running work falls below
  the new capacity

### Requirement: Lane attempt transitions

Core policy SHALL allow queued attempts to become running or rejected, and
running attempts to become done, failed, or interrupted. Terminal attempts
SHALL have no outgoing transitions.

#### Scenario: Terminal attempts cannot transition

- **WHEN** an attempt is in `done`, `failed`, `rejected`, or `interrupted`
- **THEN** the policy refuses every further transition for that attempt

### Requirement: Lane queue CLI reads and writes durable rows

`thegn fleet lanes add`, `list`, and `show` SHALL read or write the durable lane
table. `list --json` and `show --json` SHALL emit one JSON document through the
CLI JSON output helper.

#### Scenario: A lane can be queued and inspected

- **WHEN** a user adds an issue and then lists or shows its returned id
- **THEN** the stored queue identity, selections, priority, and queued state
  are visible in the result, and `show ID` includes the selected model,
  reviewer, and base when set
