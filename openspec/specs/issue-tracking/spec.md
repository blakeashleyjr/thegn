# issue-tracking Specification

## Purpose

Define shared provider behavior for issue listings, reads and writes.

## Requirements

### Requirement: The issues panel reflects effective repo and plugin providers

The issues panel SHALL report issues as configured when the active repository's
effective issue configuration has at least one active account or a live plugin
issue provider is registered. Repo overlays that restrict all accounts SHALL
make the panel report issues as unconfigured unless a plugin provider is live.

#### Scenario: A repo overlay disables every configured account

- **WHEN** the active repository restricts its issue accounts to an empty set
- **THEN** the panel reports issues as unconfigured unless a plugin provider is
  registered

#### Scenario: A plugin is the only issue provider

- **WHEN** no configured issue account is active and a plugin issue provider is
  registered
- **THEN** the panel reports issues as configured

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

### Requirement: Partial provider listings retain only valid rows

When an issue provider returns a partial listing, `list_per_provider` SHALL
retain rows that pass issue identity validation and discard malformed rows.
The account SHALL remain marked as partial even when validation removes every
row, so callers do not treat an incomplete provider response as complete.

#### Scenario: A partial page contains valid and malformed rows

- **WHEN** a provider returns a partial page containing both valid and
  malformed issue rows
- **THEN** `list_per_provider` retains the valid rows and drops the malformed
  rows
- **AND** callers report that account as partial

#### Scenario: Validation removes every row from a partial page

- **WHEN** every row in a provider's partial page fails issue identity
  validation
- **THEN** `list_per_provider` returns an empty partial result for that
  account
- **AND** callers still report that account as partial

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

### Requirement: Tracker issue actions preserve their issue identity

Branch-from-issue actions SHALL retain the issue link for each concurrent
worktree creation, resolve the canonical workspace root off the event loop, and
retain the issue link when a recoverable sandbox failure keeps the worktree.
Kaneo label removal SHALL reject an empty label name before calling the
provider. Agent dispatch failures SHALL be surfaced as alert notifications with
the failure detail.

#### Scenario: Concurrent issue branches retain both links

- **WHEN** branch-from-issue starts worktree creations for two issues before
  either creation finishes
- **THEN** each successful worktree is linked to its own issue
- **AND** a failed creation discards only its own pending link

#### Scenario: Branching from a subdirectory uses the main worktree

- **WHEN** the session names a launch subdirectory, linked checkout, or named
  workspace
- **THEN** `b` resolves the canonical main worktree on a blocking worker before
  it starts creation

#### Scenario: A halted issue branch retains its link

- **WHEN** sandbox bring-up halts after the worktree has been registered
- **THEN** the retained worktree is linked to the issue that started it

#### Scenario: Agent dispatch failure is visible

- **WHEN** agent dispatch refuses or fails before completion
- **THEN** the TUI receives an alert toast with the failure detail

#### Scenario: Empty Kaneo label removal is rejected

- **WHEN** the label action receives `-` or `- `
- **THEN** it reports that the label is empty without calling the provider

### Requirement: Issue list control surfaces share a cursor contract

The HTTP, gRPC, CLI/API, MCP, and plugin surfaces SHALL accept an optional
opaque cursor and return a cursor when another page is available. Replies
SHALL preserve the shared `complete` state. Omitting a cursor SHALL retain the
first-page behavior for existing callers.

#### Scenario: A caller continues an issue listing

- **WHEN** a caller supplies the cursor from an `issues.list` reply
- **THEN** the next page uses the same filter and returns its cursor and
  completeness state through the same surface

#### Scenario: An explicitly empty cursor is rejected

- **WHEN** a caller supplies `cursor=` instead of omitting the cursor
- **THEN** the request returns the typed bad-request error

### Requirement: Linear issue creation supports parent, project and labels

Linear issue creation SHALL use the configured account credential and team.
Creation SHALL accept a title, optional body, project, parent issue and label
names, and priority. Label names SHALL be resolved before the create mutation;
an unknown label SHALL fail without creating an issue. Parent identifiers
SHALL be resolved to the provider's issue id before the create mutation.

#### Scenario: Create a labeled child issue

- **WHEN** a caller creates an issue with a parent, project, labels and priority
- **THEN** the provider sends those fields in the issue creation mutation
- **AND** user supplied values are sent as GraphQL variables

#### Scenario: Reject an unknown label before writing

- **WHEN** a caller requests a label that does not exist in the configured
  Linear account
- **THEN** creation returns an error before sending the create mutation
