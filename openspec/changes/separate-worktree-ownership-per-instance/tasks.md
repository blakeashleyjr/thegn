# Tasks

- [x] Record owner markers for created linked worktrees and fail creation when publication fails.
- [ ] Verify live and missing registration identity before reading or publishing ownership markers.
- [ ] Protect and report every foreign registration throughout registration pruning.
- [ ] Include foreign registrations in prune inventory, including missing rows, and preserve foreign branches.
- [ ] Resolve each installed instance's effective store and enforce separation for custom stores and environment overrides.
- [ ] Apply the dev branch prefix from resolved instance defaults, including tolerant recovery.
- [ ] Fence discovery and registry reconciliation against ownership changes and invalidate cached ownership.
- [ ] Apply effective placement when migrating legacy rows with `wt claim`.
- [ ] Refuse foreign-owned rename-intent recovery without clearing its journal.
- [ ] Add regressions for ownership publication, claims, prune, discovery, migration, and recovery races.
- [ ] Validate both instance routes and independent-store process behavior.
