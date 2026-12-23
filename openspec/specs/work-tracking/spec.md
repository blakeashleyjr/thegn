# work-tracking Specification

## Purpose

TBD - created by archiving change add-tracker-provider-suite. Update Purpose after archive.

## Requirements

### Requirement: Issue router exposes account-scoped pages

The issue router SHALL enumerate resolved provider/account identities in
stable configuration order while retaining each account's display label. A
page read SHALL address exactly one canonical provider/account pair, apply the
per-account page limit and continuation, stamp validated rows with the
canonical account, and preserve typed provider failures. Providers that only
support complete legacy lists SHALL remain readable through bounded router
pages. Provider-specific filters SHALL be rejected when the selected provider
cannot implement them.

#### Scenario: Two accounts share a provider and issue identity

- **WHEN** two configured accounts expose the same provider and issue id
- **THEN** account enumeration retains both canonical identities and labels
- **AND** a page read returns rows stamped with only the selected account

#### Scenario: Legacy provider list is paged

- **WHEN** a provider does not implement native page reads
- **THEN** the router returns bounded pages from its complete list with a
  continuation until all rows have been read

#### Scenario: Account scope is rejected

- **WHEN** a page request selects an unknown account or asks a provider for an
  unsupported team or label filter
- **THEN** the router returns a typed error instead of reading another account

### Requirement: Issue links require explicit confirmation

Creating an issue-to-worktree link from the Issues panel SHALL require an
explicit confirmation before writing the link. The prompt SHALL identify the
issue, target worktree, and tracker account on separate visible rows. It SHALL
warn when the selected account or team has no link history among this
repository's worktrees. Team history SHALL be compared within the same tracker
account. A link to the main worktree SHALL be identified as such. Canceling the
prompt SHALL leave the link unchanged.

#### Scenario: Accidental link keypress

- **WHEN** the user presses `l` for an unlinked issue
- **THEN** a confirmation names the issue and active worktree before writing
  the association

#### Scenario: Main worktree target

- **WHEN** the active worktree is the repository's main worktree
- **THEN** the confirmation explicitly names the main worktree

#### Scenario: Unfamiliar account or team

- **WHEN** the selected issue's account or team has no link history in this repo
- **THEN** the confirmation names the unfamiliar account or team and warns that
  it may belong to another workspace

#### Scenario: Link identity is inspectable

- **WHEN** an issue is linked to a worktree
- **THEN** its detail view shows the stored account and link time, including for
  legacy unscoped links
- **AND** the linked issue row shows its link marker at Normal, Half, and Full
  panel widths when a scoped link matches that issue's tracker account
- **AND** a legacy unscoped link shows its marker at Normal, Half, and Full
  widths when its issue ID occurs in only one tracker row
- **AND** a legacy unscoped link does not attribute its marker to either row
  when the same issue ID occurs in multiple tracker accounts
- **AND** selecting the same issue ID from a different account asks before
  replacing the existing scoped link

### Requirement: Repo-scoped My Work limits tracker issues when repository history identifies a scope

The repo-scoped My Work feed SHALL apply an effective repo `[issues]` overlay
before inferred scope, honoring only pins accepted by the restrict-only config
resolution. Without an explicit scope, it SHALL infer exact tracker issue
references from linked issues, actual local Git branch refs validated against
listed tracker issues, and Linear attachments whose repository identity matches
the configured origin. It SHALL show only matching tracker issues. A branch key
alone SHALL NOT scope unrelated tracker rows with the same prefix. When no scope
can be inferred, it SHALL show all tracker issues and note
`issues from all accounts · set [issues] accounts in .thegn.toml`. The all-repos
feed SHALL retain all tracker issues.

#### Scenario: Two tracker accounts have distinct issue prefixes

- **WHEN** repo branches and linked issues identify the `THE` prefix while
  assigned issue rows include `THE` and `AGE` accounts
- **THEN** this repo's feed shows `THE` rows and excludes `AGE` rows

#### Scenario: Linear integration evidence belongs to this origin

- **WHEN** a Linear issue attachment points to a PR in this repo's configured
  origin
- **THEN** the linked Linear issue is included and attachments for a different
  host or repository do not establish repo scope

#### Scenario: An unchecked-out issue branch identifies a listed issue

- **WHEN** a local Git branch ref names a listed tracker issue even though no
  worktree is registered for that branch
- **THEN** that exact tracker issue is included

#### Scenario: A version branch does not match tracker evidence

- **WHEN** a branch such as `release-2026.12` has no matching issue row
- **THEN** it does not infer an issue-key prefix or scope the feed

#### Scenario: An explicit repo overlay exists

- **WHEN** the repo config sets issue accounts, a Linear team, or a tracker
  project
- **THEN** the explicit overlay determines the repo's tracker scope

#### Scenario: No repo history identifies a tracker scope

- **WHEN** there are no issue-key prefixes in repo branches or linked issues
- **THEN** all tracker issues remain visible and the section note explains how
  to scope them

### Requirement: Optional issue operations use shared typed seam errors

`IssueError` SHALL implement `thegn_core::seam::SeamError`. The optional issue
operations SHALL return a typed `Unsupported` error naming the operation when
the provider does not implement them, without performing I/O. Connect/timeout
failures SHALL remain `Transient`; authentication and ordinary API/parse
failures SHALL remain final classes.

#### Scenario: An unsupported optional operation is classified

- **WHEN** a provider does not implement an optional comment or label operation
- **THEN** it returns typed `Unsupported` naming the operation without performing I/O

### Requirement: Issue capabilities agree with optional operations

`IssueBackend` SHALL expose an `IssueCaps` value for its optional operations.
The offline conformance suite SHALL enumerate every `IssueProviderKind::ALL`
entry and check the false-cap default path, provider declarations, and
overclaim/underclaim test doubles without network or subprocess access. Native
provider tests SHALL cover any declared positive operation.

#### Scenario: Provider declarations match behavior

- **WHEN** the offline conformance suite enumerates every configured issue-provider kind
- **THEN** false capabilities refuse locally and declared positive capabilities have native behavior tests

### Requirement: Configured issue probes report capabilities

The issue probe registry SHALL attach the selected account's `IssueCaps` to its
`ProbeReport`, remain deterministic, avoid credentials, and never perform a
network round trip. Standalone doctor need not start live resident plugins.

#### Scenario: A configured probe is capability-only

- **WHEN** doctor builds a probe report for a configured issue account
- **THEN** the report includes its declared capabilities without reading credentials or making a network request

### Requirement: Kaneo tasks are managed from the selected Issues board

The Issues view SHALL show project identifiers on Kaneo rows and let the user
cycle the visible project board, scoped by the exact Kaneo account and project
identity. Create SHALL use the selected board, including when no task rows are
visible, or the selected row's account and project when no board is selected.
Comment, label, and move SHALL use the selected row's account and task identity.
Provider work SHALL run off the UI event loop, report failures or unavailable
operations, and preserve the current selection.

#### Scenario: A selected board task is mutated

- **WHEN** the user creates, comments, labels, or moves from the Issues view
- **THEN** the request reaches only the selected Kaneo account and selected
  project/task, and the view reports completion or failure without changing
  the selection

#### Scenario: The selected board scope is stale or unavailable

- **WHEN** the selected row has no account/project or the provider refuses an
  operation
- **THEN** the view shows the refusal and retains the current project and row

#### Scenario: Two accounts contain the same project identifier

- **WHEN** the user cycles project boards from Issues
- **THEN** each account/project pair remains a distinct board, and creating
  from the selected board targets that account even if it has no visible tasks

### Requirement: Kaneo task status follows its board column

A Kaneo task's status SHALL be derived from its project column: a final column
is Done whatever its slug, so a single-task read or update reports the same
status as the board listing. Column names without a final flag SHALL be
classified by whole words, so negated or prefixed forms ("Not started",
"Not in progress", "Inactive", "Undone", "Incomplete") never land in the
bucket of the word they contain. A status write SHALL be verified against the
refetched task's project; if the task moved projects, the write SHALL be
reported as unverified. A "my issues" listing that cannot resolve the
authenticated user SHALL report an empty partial list rather than every task
in scope. Device login SHALL bound polling waits and requests, including
response bodies, by its deadline, and SHALL NOT buffer a device-flow response
body larger than 64 KiB. It SHALL keep polling through server errors
with no non-empty OAuth error code and report the last server error if it times
out.

#### Scenario: A task sits in a final column with a custom slug

- **WHEN** a task is in an `isFinal` column whose slug is `deployed`
- **THEN** listing, board, get, and update all report it as Done

#### Scenario: My issues under API-key auth

- **WHEN** `assignee_me` is requested and Kaneo returns no session user
- **THEN** the listing is reported as partial with no rows, never as other
  people's tasks
