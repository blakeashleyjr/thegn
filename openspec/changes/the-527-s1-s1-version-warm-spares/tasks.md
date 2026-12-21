# Tasks

- [x] Persist canonical scope, attempt identity, resource generation, and row
      version while preserving legacy rows without ownership authority.
- [x] Reject legacy replacement and name-only deletion of owned rows.
- [x] Retain attempt IDs after row deletion and refuse reuse.
- [x] Return a refusal from legacy delete when an owned row exists.
- [x] Add migration and store regression tests for replacement, stale identity,
      exact deletion, canonical scope, and attempt reuse.
- [ ] Run core formatting, tests, and repository merge gates centrally after
      the lane is reviewed.
