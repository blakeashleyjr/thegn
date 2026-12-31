# Tasks

## 1. Daemon service fixes (THE-3426)

- [x] 1.1 `sessions.wait` resolves the session once; a mid-call exit answers `exited`
- [x] 1.2 `merge.list` resolves the repo root from the registry, never through git on the caller path
- [x] 1.3 Shared-layout authority is pruned once its session leaves the live table
- [x] 1.4 `sessions.search` bounds each actor round trip and reports skipped actors as truncation
- [x] 1.5 `worktrees.create` rolls back and reports a failed registry write
- [x] 1.6 Verify `[daemon] input_hold_*` range checks (finding dropped: schema bounds and validation tests already cover them)
- [x] 1.8 `worktrees.create` reports incomplete setup in `warnings` and pins the env with the registration (THE-5365)
- [ ] 1.7 Run centralized compile and regression verification for the implementation and review fixes
