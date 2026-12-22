# Filter device list replies

Linear: THE-3147

## Why

The phone policy can authorize `sessions.list` and `overview.get`, while their
ordinary replies expose names and host details from every worktree. A device
must receive only the worktrees explicitly granted by its pairing policy.

## What changes

- Filter sessions by exact allowlisted worktree and omit sessions without one.
- Clear host process, cwd, recording and fork lineage fields from device session rows.
- Return only allowlisted worktrees from device overview replies and mark them
  with `device_filtered`.
- Drop overview sections that aggregate information across worktrees and ignore
  device supplied workspace selectors.
- Preserve ordinary caller replies and leave the daemon API unchanged.
