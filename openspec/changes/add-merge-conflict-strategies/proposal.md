# Add append-only merge conflict strategies

Linear: THE-2970

## Why

Autoland previously union-resolved append-only registries, but the current
merge and integrate paths have no shared strategy library. Keeping strategy
functions in `thegn-core` makes the resolution policy testable without Git or
host dependencies and lets the integrate conflict step adopt it in a later
slice.

## What changes

- Add pure `union` and `json-array-union` functions in `thegn-core`.
- Parse `[merge.strategies]` path rules, including string shorthand and
  detailed JSON identity/sort keys.
- Match repository-relative paths, preferring the most-specific configured
  pattern.
- Keep integration hooks, lane eligibility, ledger state, reports and conflict
  dispatch in later slices of THE-2970.

## Impact

- No CLI verb, help page, control capability or database schema changes in this
  slice.
- The strategy configuration is exposed in the canonical config example.
- The strategy library does not resolve conflicts until an integrate caller
  opts into it.
