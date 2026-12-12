## ADDED Requirements

### Requirement: Issue-feed polling is shared across focused worktrees

The UI SHALL store issue-list results under the focused worktree's root
checkout and SHALL share the configured `[issues] ttl_secs` window across all
worktrees of that repository. Concurrent refresh requests from sibling
worktrees SHALL coalesce by root checkout. The poll SHALL be triggered only
for the focused repository; tracker routing and worktree-linked issue metadata
remain scoped to the selected checkout.

#### Scenario: Several worktrees share one issue poll

- **WHEN** several worktrees from one repository request an issue refresh
  during one configured TTL window
- **THEN** one provider poll populates a cache visible to every worktree, and
  no sibling worktree fetches again until the cache expires

### Requirement: CI run history is shared by repository and branch

The UI SHALL store CI run-history results under the focused repository and
branch, sharing the configured `[ci] ttl_secs` window across worktrees of the
same repository and branch. Results for different branches SHALL remain
isolated. Successful refreshes SHALL write through to the selected worktree's
cache row for worktree-scoped readers.

#### Scenario: Same branch worktrees share CI polling

- **WHEN** several worktrees of one repository on the same branch request CI
  run history within one configured TTL window
- **THEN** one provider poll populates a cache visible to each worktree

#### Scenario: Different branches keep separate CI results

- **WHEN** worktrees of one repository are on different branches
- **THEN** each branch reads only its own cached CI run history and TTL
