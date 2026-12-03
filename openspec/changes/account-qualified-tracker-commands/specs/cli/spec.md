### Requirement: Tracker commands preserve account identity

The CLI SHALL let worktree creation and plain tracked sessions select a named
tracker account. A selected account SHALL remain part of the persisted
worktree-link or dispatch identity. Omitting an account SHALL preserve existing
single-account and id-only behavior.

#### Scenario: Create a worktree through a named account

- **WHEN** `wt new --from-issue linear:THE-1 --account a` creates a worktree
- **THEN** the fetch uses account `a`, the branch follows the fetched issue,
  and the link records an `IssueRef` for account `a`

#### Scenario: Infer a unique Linear team account

- **WHEN** a recognized Linear key's team prefix is present in exactly one
  eligible account and all account lookups succeed
- **THEN** worktree creation selects that account
- **AND** a shared team prefix or any failed lookup leaves selection unresolved

#### Scenario: Track the same key on separate accounts

- **WHEN** a session or agent tracks the same issue key with account `a` or `b`
- **THEN** each account-qualified identity is independent, and an active
  duplicate for the same account is refused

#### Scenario: Route account-qualified issue writes

- **WHEN** a generic `issues.comment` or `issues.update` call supplies `account`
  and `repo`
- **THEN** both declared values reach the issue handler on the write request
