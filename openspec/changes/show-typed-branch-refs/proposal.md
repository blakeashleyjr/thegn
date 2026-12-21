# Show typed branch refs

THE-787-S1 adds local branches, remote-tracking refs, and tags to the Branches
panel while preserving canonical ref identity through hydration, selection,
and safe local actions.

## Scope

- Keep local metadata joins and current-worktree selection tied to canonical refs.
- Keep branch-only actions and custom-command variables scoped to local rows.
- Reject lossy or oversized ref metadata and retain typed-list failure state.
- Render missing tag dates without inventing an epoch age.

## Out of scope

- Other THE-787 lanes, including log paging, clipboard integration, and diff
  search.
