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
