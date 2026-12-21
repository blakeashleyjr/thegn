## 1. Implementation

- [x] 1.1 `git_policy::shared_admin_fences` (`<common>/worktrees`, `<common>/modules`).
- [x] 1.2 `legacy_git_mounts` binds the fences read-only and re-opens only the
      current admin dir; missing fences are created, unsafe ones fail closed.
- [x] 1.3 Remote placements create missing fences and fail closed on symlinks.
- [x] 1.4 systemd `ReadWritePaths=` for a writable mount under a read-only one.

## 2. Verification

- [x] 2.1 Unit tests: a sibling's `commondir` and a submodule's `config` are
      read-only on bwrap, OCI and systemd while the current admin dir stays
      writable; main checkout; remote order; symlinked fence fails closed.
