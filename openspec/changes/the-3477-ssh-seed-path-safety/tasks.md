- [x] Add a stable hash of the local worktree path to the seeded leaf name.
- [x] Remove only `$HOME/thegn-worktrees/<repo>/<worktree>` paths on `env down`.
- [x] Unit and fake-ssh tests for both.
- [x] Verify remote containment, shared legacy rows, and env-down reaper
      ordering with fake SSH.
- [x] Bound the readable leaf for POSIX component limits and normalize remote
      paths with POSIX semantics.
- [x] Verify generated SSH config visibility against effective bwrap mount
      source-to-destination mapping.
