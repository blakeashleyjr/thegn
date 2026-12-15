# Tasks

- [ ] Add the reversible worktree suspend and resume path needed to preserve a
      live shell.
- [ ] Track idle deadlines in the host loop, fold eligible deadlines into the
      shared poll timeout, and process expiry with all eligibility checks.
- [ ] Resume a suspended worktree when selected.
- [ ] Add injected-clock coverage for defaults, custom limits, disabled mode,
      activity resets, each exclusion, timeout wakeup, expiry boundaries, and
      selection-driven resume.
