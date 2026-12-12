# Usage Tracker

## ADDED Requirements

### Requirement: Failed usage polls preserve last-good windows

Each successful account usage snapshot SHALL record its fetch time in Unix
seconds. When a poll fails for an account whose previous snapshot had windows,
the system SHALL keep those windows and their fetch time, retain the new failure
reason, and mark the account stale. Account matching SHALL use provider and
credential home, independent of the display label. Successful rows replace
previous rows, new accounts appear, and removed accounts disappear.

#### Scenario: A transient failure keeps the last known windows

- **WHEN** an account with successful windows fails a later poll
- **THEN** its windows and fetch time remain, its current failure reason is
  shown, and the account is marked stale

#### Scenario: A successful poll replaces stale windows

- **WHEN** a stale account receives a successful poll result
- **THEN** the new windows and fetch time replace the retained snapshot and the
  stale marker is cleared

#### Scenario: Stale usage is visibly aged

- **WHEN** retained windows are rendered in the overlay or statusbar badge
- **THEN** their tone is dim and the surface appends `as of <age> ago`
