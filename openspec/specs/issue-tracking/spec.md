# issue-tracking Specification

## Purpose

Define the shared behavior for issue listings exposed through control surfaces.

## Requirements

### Requirement: Linear issue lists apply active status and explicit filters

Linear issue listings SHALL scope to the configured team and SHALL push the
requested status, project, and text query filters to Linear. When no status is
specified, listings SHALL include backlog, todo, and in-progress issues and
exclude done and canceled issues. The `open` status alias SHALL mean those
same three active statuses. Unknown status names SHALL return an invalid
argument error on the HTTP and gRPC control surfaces.

#### Scenario: The default listing omits closed work

- **WHEN** a caller lists Linear issues without a status filter
- **THEN** the provider query includes only backlog, todo, and in-progress
  workflow types

#### Scenario: Project and query filters narrow the provider request

- **WHEN** a caller supplies a project and text query
- **THEN** the Linear request includes both filters as well as the configured
  team and requested status filters

#### Scenario: An unknown control API status is rejected

- **WHEN** an HTTP or gRPC caller supplies a status name the control surface
  does not recognize
- **THEN** the request returns an invalid argument error without listing
  issues

#### Scenario: An unsupported HTTP list parameter is rejected

- **WHEN** an HTTP caller supplies an unrecognized `issues.list` query
  parameter
- **THEN** the request returns a client error instead of silently ignoring it

#### Scenario: A caller limit does not claim a truncated listing is complete

- **WHEN** Linear reports another page after the requested issue limit is
  reached
- **THEN** `issues.list` returns the bounded rows with `complete: false` and a
  partial-list reason
- **AND** the CLI retains those rows and reports the partial result on stderr

### Requirement: Linear issue reads expose blockers

Linear issue reads SHALL map blocking relations to the shared `blocked_by`
field. A Linear issue that is blocked by another issue SHALL include the
blocker's `linear:<identifier>` ID in list, detail and update results.
Relations of other types SHALL NOT appear as blockers. The provider SHALL follow
relation cursors and SHALL fail a read when it cannot establish that the
blocker connection is complete.

#### Scenario: List and detail reads include blocking issues

- **WHEN** Linear reports an incoming `blocks` relation for an issue
- **THEN** both `issues.list` and `issues.get` include its source issue ID in
  `blocked_by`

#### Scenario: A blocker appears on a later relation page

- **WHEN** a Linear issue has a `blocks` relation after the first relation page
- **THEN** both list and detail reads include that blocker in `blocked_by`

#### Scenario: Blocker relation pagination is incomplete

- **WHEN** Linear omits relation pagination metadata or a follow-up relation
  page cannot be read
- **THEN** the provider returns an error instead of presenting the issue as
  unblocked

#### Scenario: An update result keeps the issue's blockers

- **WHEN** a Linear issue update is verified and the issue has a `blocks`
  relation
- **THEN** the returned issue includes that blocker in `blocked_by`
- **AND** when the blocker read-back fails after the write, the provider
  reports a partial update with every requested field applied

### Requirement: Linear issue connections and workflow states are read completely

Linear issue reads SHALL follow attachment cursors so `integration_urls`
includes links past the first attachment page, and SHALL fail a read when
attachment pagination metadata is missing or a follow-up page cannot be read.
A status update SHALL request the issue's team workflow states at Linear's page
maximum and SHALL fail with a clear error, without writing, when Linear reports
more states than one page holds or omits the pagination metadata.

#### Scenario: A PR link appears on a later attachment page

- **WHEN** a Linear issue has more attachments than the first page holds
- **THEN** the issue's `integration_urls` include the links from every page

#### Scenario: The team workflow-state catalog is incomplete

- **WHEN** Linear reports another page of the issue's team workflow states
- **THEN** the status update fails before the write instead of choosing a
  state from the partial catalog
