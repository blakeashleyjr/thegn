# Tasks — remote worktree command snapshots

- [x] 1.1 Add the core manifest model and capture tracked, untracked, and
      deleted entries.
- [ ] 1.2 Anchor reads to the opened worktree and refuse inputs that change
      during capture.
- [ ] 1.3 Enforce protected-path exclusions, relocatable symlink targets, and
      per-file and aggregate byte budgets.
- [ ] 1.4 Discover tracked content independently of Git index hints and handle
      file/directory transitions as deletions plus additions.
- [ ] 1.5 Compute the replayed Git tree OID and verify it in a separate
      checkout using edited, added, and deleted files.
- [ ] 1.6 Run the focused core tests and delivery/OpenSpec validation on the
      central runner.
- [ ] 2.1 Add slot admission and lease recovery.
- [ ] 3.1 Add foreground remote command execution through the SSH runner.
- [ ] 4.1 Add detached runs and job control surfaces.
- [ ] 5.1 Add tree pinning, MCP support, and agent workflow integration.
