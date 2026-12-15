## ADDED Requirements

### Requirement: Lane review outcomes are structured and fail closed

Each lane attempt SHALL store an optional typed reviewer verdict containing a
decision (`ok`, `fixed`, or `rejected`), defects, tests added, an already-done
flag, and a summary. The report SHALL reject unknown fields, enforce shared
report size limits, and encode terminal-control and Unicode format characters
in every text field before persistence. Missing or malformed reports SHALL be
exposed as `no-verdict` and SHALL NOT permit automatic landing. Free-form
dispatch report text SHALL never grant eligibility.

#### Scenario: A reviewer submits an accepted verdict

- **WHEN** the active reviewer dispatch for a lane attempt submits a valid
  `ok` or `fixed` report
- **THEN** the structured verdict and findings are stored on that attempt
- **AND** lane JSON and the pipeline board expose the decision and findings
- **AND** downstream eligibility reads the stored typed decision

#### Scenario: A coder tries to submit the reviewer verdict

- **WHEN** a coder uses its dispatch capability or submits from its own row
- **THEN** the report write is refused because it is not the active reviewer
  dispatch for the lane attempt

#### Scenario: A free-form report claims success

- **WHEN** a worker's text report contains `verdict: ok` but no valid typed
  reviewer report exists
- **THEN** the lane exposes `no-verdict` and remains ineligible

### Requirement: Lane review runs only for coder changes

The runner SHALL record the lane worktree HEAD immediately before the coder
starts, capture pending sandboxed changes with host-side commits and hooks
enabled, and compare commits against that recorded SHA. It SHALL skip the
reviewer and finish with `done` and `commits=0` when the coder produces no
commits. Otherwise, the reviewer SHALL review the range beginning at the
recorded coder-start SHA on the same worktree.

#### Scenario: Existing lane commits predate the coder

- **WHEN** a lane already contains commits before the coder starts
- **THEN** those commits do not count as coder output and are outside the
  review range

#### Scenario: A sandboxed coder leaves pending changes

- **WHEN** the coder exits with uncommitted work
- **THEN** the host commits those changes under the lane identity with hooks
  enabled before deciding whether review is needed

### Requirement: Lane backend fallback follows configured tier policy

Lane tier rules SHALL be evaluated in order, with label rules taking precedence
over coder-derived reviewer tiers. Configured defaults SHALL apply when no rule
matches. A bounded fallback chain SHALL advance only for typed quota or backend
unavailable outcomes, record every attempt, and stop on code failures.

#### Scenario: A matching label selects the reviewer

- **WHEN** a lane has a label with a matching tier rule and a coder that would
  select another reviewer tier
- **THEN** the first matching label rule selects the reviewer

#### Scenario: A backend is unavailable

- **WHEN** an attempt ends with a typed quota or backend-unavailable outcome
- **THEN** the next configured backend is tried and the attempt is recorded
- **AND** a code failure does not advance the fallback chain
