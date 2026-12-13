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

### Requirement: Router reads validate tracker identity per row and per request

The issue router SHALL validate each returned row's provider/id identity
individually. A row that fails validation SHALL be dropped with a warning and
SHALL NOT remove the account's other rows from merged listings or search
results. A per-account listing used for caching that dropped a row SHALL be
reported as a partial listing carrying the remaining rows, never as complete.
If a complete nonempty listing has no rows left after identity validation, the
router SHALL return an identity error. A genuinely empty complete listing SHALL
remain a successful empty result.

By-ref reads and updates SHALL refuse a tracker response for any id other than
the ref's. By-id reads and updates SHALL follow a tracker that answers with a
renamed key (for example a Linear issue moved to another team) but SHALL
refuse a response from a provider other than the one the id routed to.

#### Scenario: One malformed row does not blank an account

- **WHEN** an account's complete listing contains one row whose id does not
  match its provider
- **THEN** `list` and `search` return the account's other rows
- **AND** the per-account listing is partial with those rows

#### Scenario: A complete listing contains only invalid rows

- **WHEN** a complete listing contains one or more rows and every row fails
  identity validation
- **THEN** the per-account listing returns an identity error rather than an
  empty successful result

#### Scenario: A complete listing is genuinely empty

- **WHEN** a complete listing contains no rows
- **THEN** the per-account listing succeeds with an empty result

#### Scenario: A by-id read follows a renamed key

- **WHEN** a by-id read for `github:owner/repo#1` returns `github:owner/repo#2`
- **THEN** the router returns the renamed issue, while the same response to a
  by-ref read is refused

#### Scenario: A by-id read crosses providers

- **WHEN** a by-id read routed to the GitHub account returns a Linear issue
- **THEN** the router refuses the response

### Requirement: Kaneo stored login tokens resolve off the event loop

When a Kaneo account has no configured API key, the backend SHALL fall back to
the token stored by `thegn kaneo login`. Building an issue router SHALL NOT read
the token store; the backend SHALL read it on the blocking pool on its first
request. The stored value SHALL be resolved as a secret reference like
configured tokens, so a `keyring:` reference reaches the host broker or fails
closed and is never sent as a literal bearer token.

#### Scenario: Router construction does no token-store I/O

- **WHEN** a router is built for a Kaneo account with no API key
- **THEN** no token-store read happens until the account's first request, and
  that read runs off the event-loop thread

#### Scenario: A keyring reference without a broker fails closed

- **WHEN** the stored Kaneo token is a `keyring:` reference and no host
  resolver is installed
- **THEN** the backend sends no bearer derived from the reference text
