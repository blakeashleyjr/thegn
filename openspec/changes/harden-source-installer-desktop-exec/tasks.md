# Tasks

- [x] Quote `Exec` arguments, encode `TryExec` as a Desktop Entry string path,
      and escape literal percent signs in `Exec`.
- [x] Reject unrepresentable desktop executable paths during preflight.
- [x] Validate staged launcher content and cover unusual paths in installer tests.
- [x] Require exact manifest path and matching installed-byte hash before
      replacing an existing regular-file artifact, including managed
      user-local Alacritty; do not trust copied marker text.
- [x] Keep rollback backups on each artifact's target filesystem and reject
      symlink components in configured destination paths during preflight.
- [ ] Use descriptor-bound no-follow publication and durable recovery for
      cross-directory artifacts, including the macOS app bundle.
