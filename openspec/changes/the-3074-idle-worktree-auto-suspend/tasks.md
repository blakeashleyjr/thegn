# Tasks

## 1. Actor-owned reversible shell capability

- [x] 1.1 Add actor mailbox suspend/resume for a live shell, with a typed
      refusal unless a direct local Linux shell and its complete live
      descendant tree are covered by the owned process group.
- [ ] 1.2 Wire the actor capability into worktree idle suspension and resume.

- [ ] Add the reversible worktree suspend and resume path needed to preserve a
      live shell.
- [ ] Track idle deadlines in the host loop, fold eligible deadlines into the
      shared poll timeout, and process expiry with all eligibility checks.
- [ ] Resume a suspended worktree when selected.
- [ ] Add injected-clock coverage for defaults, custom limits, disabled mode,
      activity resets, each exclusion, timeout wakeup, expiry boundaries, and
      selection-driven resume.
