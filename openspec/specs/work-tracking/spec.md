# work-tracking Specification

## Purpose

TBD - created by archiving change add-tracker-provider-suite. Update Purpose after archive.

## Requirements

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
- **AND** selecting the same issue ID from a different account asks before
  replacing the existing scoped link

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
