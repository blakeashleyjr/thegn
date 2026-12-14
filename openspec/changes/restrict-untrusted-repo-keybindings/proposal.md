# Restrict untrusted repo keybindings

Linear: THE-3660

## Why

A cloned repository can supply `.thegn.*` configuration. Applying its keybinds
without limits lets repository-authored configuration intercept ordinary
terminal input or invoke actions that mutate user state or contact remotes.

## What changes

- Filter repo-root keybinds before applying them to the host keymap.
- Reject state-changing and remote actions, and require modifiers or a Space
  leader for the remaining repo bindings.
- Preserve trusted bindings when a repo binding is rejected.
- Show rejected binding IDs in the host status line and apply the same filtered
  layers to CLI key inspection.

## Impact

- Keymap behavior changes only for repo-root `.thegn.*` keybind overlays.
- User-facing configuration help and the keybindings OpenSpec contract describe
  the restriction.
- No config key or persisted-state schema changes.
