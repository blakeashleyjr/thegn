## 1. Capture and verify local inputs

- [x] 1.1 Capture tracked and eligible untracked worktree paths into canonical
      directory objects, preserving file bytes and executable bits.
- [x] 1.2 Reject protected paths and unsafe symlink chains, and detect changes
      to the inventory or captured inputs before returning a root.
- [ ] 1.3 Run the focused tests for dirty worktrees, deletions, modes,
      exclusions and symlinks.
- [ ] 1.4 Run the external-editor race test and accept only a coherent root or
      an explicit retry error.
- [ ] 1.5 Add staged uploads with per-object digest and size verification,
      durable root records, and atomic promotion to a committed pin. Test crashes
      after upload, after verification, and during pin promotion.
- [ ] 1.6 Race collection against committed pins and prove every committed root
      remains readable after process restart.
- [ ] 1.7 Integrate capture and pinning with command admission so every admitted
      command names its durable root.
- [ ] 1.8 Materialize pinned roots read-only and provide an isolated writable
      attempt overlay; verify guest writes cannot alter inputs or the developer's
      worktree.
- [ ] 1.9 Exercise ordinary checkout patch review, identify and test the
      supported write barrier, then gate automatic multi-file apply on that proof.
