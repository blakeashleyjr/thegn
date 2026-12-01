# Expose zone configuration through control API

The native client needs the configured zone choices and the selected
repository's membership, then must be able to apply the same assignment as the
terminal picker. Keep zone policy widening guarded by explicit confirmation.

## Scope

- Add `zones.list` and `zones.assign` to the shared capability catalog and
  HTTP control API.
- Resolve repo/worktree paths to their main worktree, and return the resulting
  membership after a successful assignment.
- Keep picker dismissal as a no-op; refuse a widening assignment unless the
  caller explicitly confirms it.

Environment creation, sandbox profile controls beyond the existing route,
toolchain installation, native GUI picker wiring, and interactive Mac proof
remain follow-ups.
