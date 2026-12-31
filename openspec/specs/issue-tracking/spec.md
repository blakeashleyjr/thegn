# issue-tracking Specification

## Purpose

Define shared provider behavior for issue listings, reads and writes.

## Requirements

### Requirement: Daemon issue operations use live issue configuration

Daemon issue operations SHALL use the latest admitted configuration after a
configuration reload, including issue accounts, credential references, and
repo overlays. A failed reload SHALL leave the last admitted issue
configuration in effect.

#### Scenario: An edited tracker credential is used after daemon reload

- **WHEN** a daemon admits a configuration reload that changes an issue
  account's credential reference
- **THEN** subsequent issue operations use the new reference without requiring
  a daemon restart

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

Linear issue listings SHALL scope to the configured team by default and SHALL
push the requested status, project, and text query filters to Linear. When no
status is specified, listings SHALL include backlog, todo, and in-progress
issues and exclude done and canceled issues. The `open` status alias SHALL
mean those same three active statuses. Unknown status names SHALL return an
invalid argument error on the HTTP control surface.
Linear issue searches SHALL apply the configured team pin to every provider
page.

An explicit team SHALL override the configured team. Callers SHALL be able to
filter by one or more label names. `state` SHALL be accepted as an alias for
`status` by the generic API call surface; supplying both SHALL be rejected.
Positive limits SHALL be passed through to provider pagination, up to the
provider's documented safety caps, and incomplete results SHALL be identified
as partial.

#### Scenario: The default listing omits closed work

- **WHEN** a caller lists Linear issues without a status filter
- **THEN** the provider query includes only backlog, todo, and in-progress
  workflow types

#### Scenario: Project and query filters narrow the provider request

- **WHEN** a caller supplies a project and text query
- **THEN** the Linear request includes both filters as well as the configured
  team and requested status filters

#### Scenario: An explicit team stays within the configured pin

- **WHEN** a caller supplies a team key to `issues.list`
- **THEN** Linear lists that team only when it matches the effective configured
  team pin, or when no team pin exists
- **AND** a conflicting request is rejected before the tracker is queried
- **AND** the requested states, labels, project and query still apply

#### Scenario: A team key is matched without regard to letter case

- **WHEN** a caller supplies a team key in a different letter case than Linear
  stores, such as `the` for team `THE`
- **THEN** the pin check and the listing both match that team, so an accepted
  request never lists nothing because of case alone

Multiple supplied labels use any-match semantics: an issue is included when it
has at least one of the requested label names.

#### Scenario: A search stays within the configured pin

- **WHEN** a caller searches a Linear account that has a team pin
- **THEN** every page of the provider request carries the pinned team filter
- **AND** an account without a team pin searches the whole workspace

#### Scenario: A caller requests an issue limit above one provider page

- **WHEN** a caller requests up to 2000 issues from a team with more than 100
  matching issues
- **THEN** Linear follows its continuation pages until the limit or end of
  results
- **AND** the response reports partial completion if a provider safety cap is
  reached first

#### Scenario: An unknown control API status is rejected

- **WHEN** an HTTP caller supplies a status name the control surface
  does not recognize
- **THEN** the request returns an invalid argument error without listing
  issues

#### Scenario: An unsupported HTTP list parameter is rejected

- **WHEN** an HTTP caller supplies an unrecognized `issues.list` query
  parameter
- **THEN** the request returns a client error instead of silently ignoring it

#### Scenario: A caller limit does not claim a truncated listing is complete

- **WHEN** the legacy CLI list reaches its requested limit while Linear has
  another provider page
- **THEN** the CLI retains the bounded rows and reports the partial result on
  stderr

#### Scenario: The cache refresh treats its own limit as a complete window

- **WHEN** the issue cache refresh fills `[issues] max_issues` while Linear has
  another provider page
- **THEN** it caches the window, diffs it, submits issue automation events and
  counts the account as refreshed
- **AND** an issue that only fell outside the window raises no event
- **AND** a listing stopped by a provider cap, a timeout or a malformed row
  keeps the last good rows and counts the account as failed

#### Scenario: A daemon caller continues after its aggregate page limit

- **WHEN** `issues.list` reaches its aggregate limit while an account has more
  matching rows
- **THEN** the daemon returns the bounded rows with `complete: false` and a
  continuation cursor
- **AND** an ordinary page boundary does not add an incomplete-provider reason
- **AND** following the cursor returns the remaining rows in account traversal
  order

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

### Requirement: Tracker issue actions preserve their issue identity

Branch-from-issue actions SHALL retain the issue link for each concurrent
worktree creation, resolve the canonical workspace root off the event loop, and
retain the issue link when a recoverable sandbox failure keeps the worktree.
Start-from-issue actions SHALL resolve their workspace candidate to the main
worktree off the event loop before registering a new worktree, skipping empty
home candidates. A failed pre-launch agent dispatch SHALL roll back its
checkout, retire its roster row only while it is still queued so a concurrent
verdict is preserved, and remove only the issue link the dispatch itself
inserted, keeping pre-existing and account-scoped links. Kaneo label removal
SHALL reject an empty label name before calling the provider. Agent dispatch
failures SHALL be surfaced as alert notifications with the failure detail.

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

#### Scenario: Starting from a subdirectory or linked checkout uses the main worktree

- **WHEN** the session names a home subdirectory or a legacy session focuses a
  linked checkout
- **THEN** `s` skips any empty home candidate and resolves the canonical main
  worktree on a blocking worker before it starts creation

#### Scenario: A failed pre-launch dispatch retires its new row and link

- **WHEN** a waiting post-create hook fails after an agent dispatch queued its
  roster row and inserted its issue link
- **THEN** the checkout and registry row are rolled back, the queued row becomes
  terminal, and only the newly inserted link is removed
- **AND** a pre-existing account-scoped link survives, and a concurrent status
  verdict is not overwritten

#### Scenario: A failed rollback preserves registry and link state

- **WHEN** rolling back a failed pre-launch dispatch does not remove the
  checkout
- **THEN** the queued roster row is retired while the registry row and issue
  link are left intact

#### Scenario: A halted issue branch retains its link

- **WHEN** sandbox bring-up halts after the worktree has been registered
- **THEN** the retained worktree is linked to the issue that started it

#### Scenario: Agent dispatch failure is visible

- **WHEN** agent dispatch refuses or fails before completion
- **THEN** the TUI receives an alert toast with the failure detail

#### Scenario: Empty Kaneo label removal is rejected

- **WHEN** the label action receives `-` or `- `
- **THEN** it reports that the label is empty without calling the provider

### Requirement: Daemon issue list continuation composes account pages

The daemon's merged multi-account `issues.list` route SHALL return bounded
pages in stable configured account order. Its opaque continuation SHALL bind
the repo workspace, resolved account identities and order, and normalized
filters. Changing any bound scope SHALL return a typed invalid-argument error.
The daemon SHALL preserve each account's provider continuation when the
aggregate limit is reached, including when providers finish at different times.
Provider failures and partial reads SHALL be reported through `complete: false`
and `incomplete`; a page with more work SHALL always have `complete: false`.
Legacy complete-list providers SHALL retain rows beyond the aggregate page
limit through their account-page continuation.

#### Scenario: A caller continues a bounded multi-account listing

- **WHEN** a caller supplies the cursor from a nonterminal daemon `issues.list`
- **THEN** the next page resumes each account at its unconsumed provider row
- **AND** provider completion order does not change the configured traversal
  order

#### Scenario: Every configured account fails

- **WHEN** no account can answer a daemon `issues.list` traversal
- **THEN** the error names every account with a fixed reason class and no
  provider diagnostic text
- **AND** it is a failed precondition when every class needs an operator fix,
  and unavailable otherwise

#### Scenario: One account fails and another is empty

- **WHEN** one account fails and another returns no issues
- **THEN** the daemon returns an empty listing that reports the failed account

#### Scenario: A continuation is reused under a changed scope

- **WHEN** a caller changes the workspace, resolved accounts, or filters
- **THEN** the daemon returns a typed invalid-argument error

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

### Requirement: Linear issues accept comments

The Linear provider SHALL post comments on an issue named by its identifier and
SHALL report the comment capability. The issue identifier and comment body SHALL
be sent as GraphQL variables. The provider SHALL return an error when Linear
does not confirm that the comment was created.

#### Scenario: Comment on a Linear issue

- **WHEN** a caller posts a comment on `linear:ABC-123`
- **THEN** the provider creates the comment on issue `ABC-123` with the body
  unchanged

#### Scenario: Linear does not confirm the comment

- **WHEN** Linear answers the comment mutation with an error or without success
- **THEN** the caller receives an error instead of a posted confirmation

### Requirement: Router reads validate tracker identity per row and per request

The issue router SHALL validate each returned row's provider/id identity
individually, and each row's provider SHALL match the provider of the account
that returned it. A row that fails validation SHALL be dropped with a warning
and SHALL NOT remove the account's other rows from merged listings or search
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

#### Scenario: An account returns a row from another provider

- **WHEN** an account's listing contains a well-formed row whose provider is
  not that account's provider
- **THEN** the router drops the row
- **AND** the per-account listing is partial with the remaining rows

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

### Requirement: Kaneo device login waits are bounded

`thegn kaneo login` SHALL wait at most one hour for browser approval, even
when the server supplies a longer `expires_in` value. When the server omits
`expires_in` or supplies zero, the login SHALL use a 15-minute timeout.

#### Scenario: Server omits or zeroes expires_in

- **WHEN** the device-code response omits `expires_in` or sets it to zero
- **THEN** `thegn kaneo login` waits at most 15 minutes for approval

#### Scenario: Server supplies a longer expiry

- **WHEN** the device-code response supplies an `expires_in` value above one
  hour
- **THEN** `thegn kaneo login` waits at most one hour for approval

### Requirement: Kaneo status reports the named instance's API key

`thegn kaneo status` SHALL report whether an API key is configured for the
instance it names. It SHALL select the first active Kaneo account whose
`base_url` matches that instance and report that account's own `token` even
when the token is empty (meaning the backend uses the stored device-flow
login). It SHALL fall back to the legacy `[issues.kaneo].api_key` only when
`[issues.kaneo].base_url` names the same instance, and SHALL NOT report a
legacy key configured for another instance.

#### Scenario: An empty named token means device-flow auth

- **WHEN** the named Kaneo account for the resolved instance has an empty
  token and the legacy `[issues.kaneo]` table carries a literal API key for a
  different instance
- **THEN** `kaneo status` reports `API key: not set` for the named instance
  rather than reporting the legacy key as configured

#### Scenario: An unrelated explicit base URL does not borrow a key

- **WHEN** `thegn kaneo status --base-url https://other.example` names an
  instance with no matching active account and no matching legacy base URL
- **THEN** `kaneo status` reports `API key: not set`

#### Scenario: The legacy table answers for its own instance

- **WHEN** no named account matches the resolved instance and
  `[issues.kaneo].base_url` names that instance with a usable `api_key`
- **THEN** `kaneo status` reports the legacy key's configured state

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
This applies to listings, including the cursor-paged listing, as well as to
single-issue reads; a paged listing that has already completed earlier rows
returns those rows as a partial list instead.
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

#### Scenario: The onboarding wizard keeps credentials provider-specific

- **WHEN** the user changes the issue provider in the onboarding wizard after typing a token
- **THEN** the token draft is cleared and is not written to the account for the new provider
- **AND** fields the chosen provider does not use are written empty

#### Scenario: An issue account changes provider

- **WHEN** the config writer upserts an existing account under a different provider
- **THEN** the previous provider's token and provider-specific fields are removed from the entry
- **AND** a same-provider edit keeps fields it does not set
