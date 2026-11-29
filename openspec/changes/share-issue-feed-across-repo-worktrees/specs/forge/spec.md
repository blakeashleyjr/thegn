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
