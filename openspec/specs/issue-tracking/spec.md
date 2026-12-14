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

### Requirement: Provider issue pages preserve continuation state

The issue backend SHALL expose a one-page listing operation that returns the
issues from that page and an opaque continuation when another page exists.
Linear SHALL reapply the configured team and every supported status, project,
and query filter on each page. A malformed or repeated continuation and a
provider read stopped by a page or response cap SHALL be reported as partial
when at least one fully read issue is usable; when a cap leaves no usable issue,
the typed underlying failure SHALL be preserved. Unsupported filters SHALL
return an explicit unsupported error. Legacy list callers SHALL continue to
receive their existing bounded list behavior, including rows when a shared
filter contains a repository they cannot apply.

#### Scenario: A caller follows Linear pages beyond the legacy cap

- **WHEN** a caller continues requesting Linear pages until no continuation
  remains
- **THEN** the caller can read matching issues beyond 200 rows
- **AND** each request applies the same configured team, status, project, and
  query filters

#### Scenario: A Linear continuation repeats

- **WHEN** Linear reports the same continuation as the one used for the
  current page
- **THEN** the page result is reported as partial rather than complete

#### Scenario: Linear receives a repository filter it cannot apply

- **WHEN** a caller supplies a repository filter to Linear
- **THEN** the backend returns an explicit unsupported-filter error

### Requirement: Linear issue reads expose blockers

Linear issue reads SHALL map blocking relations to the shared `blocked_by`
field. A Linear issue that is blocked by another issue SHALL include the
blocker's `linear:<identifier>` ID in both list and detail results. Relations
of other types SHALL NOT appear as blockers. The provider SHALL follow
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
