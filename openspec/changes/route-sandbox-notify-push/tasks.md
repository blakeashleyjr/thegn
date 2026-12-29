# Tasks

- [ ] Route sandboxed `notify push` through a launch-scoped endpoint before
      local database startup, automation runtime installation, and client drain.
- [ ] Bind the notification-only grant to the launching worktree and reject
      mismatches and other operations without side effects.
- [ ] Preserve custom notification kinds in tray and automation-event
      projections.
- [ ] Add bwrap process and control grant regression coverage.
- [ ] Keep session migration notification scoping unchanged and refresh the
      control schema snapshot.
