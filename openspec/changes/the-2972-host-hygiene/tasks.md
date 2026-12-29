- [ ] Prune safety pass: locked worktree decisions, exact-tip ancestry, targeted
      ownership lookups, read-only dry-run DB access, and non-forced teardown. Needs
      the requested Git-backed and admission-race regressions and central test run.
- [ ] Complete apply reporting with removed worktree size and retained-branch
      diagnostics, and exercise the production CLI path in a temporary repository.
- [ ] Extend Doctor collection and reporting to workload cgroups and governing
      slices using mount-root-aware controller paths; add delegated hierarchy
      collection/reporting coverage.
- [ ] Reconcile and validate all behavior requirements with the canonical
      workspace and diagnostics specifications.
- [ ] Add builder disk listing and ownership proof after THE-2966 job/slot state.
- [ ] Add builder reclaim, incremental trim, and `min_free_disk` admission.
