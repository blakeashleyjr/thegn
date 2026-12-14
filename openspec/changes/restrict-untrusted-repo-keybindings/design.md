# Design: restrict untrusted repo keybindings

The host resolves the ordinary profile, global and workspace keybind layers,
then filters only the repo-root layer. Rejected IDs travel with the built
`KeyMap`, allowing startup, workspace-switch and config-reload status messages
to remain visible while the TUI owns the terminal.

The CLI key inspection path uses the same filtered resolver, so list, validate
and workspace hints agree with dispatch. A rejected repo entry is removed
before layer application and therefore cannot remove a trusted binding for the
same action.

Repo trust approval is not used: the keymap builder has no repo-trust state, and
the modifier/action policy is the bounded gate required for this behavior.

## Gates

- Event loop: filtering and status formatting are in-memory operations.
- Persistence: no database or config schema change.
- Help and config: update the existing configuration help page; no new config
  key or CLI verb is introduced.
- Verification: focused regression tests cover prohibited modified chords,
  permitted bare chords, visible warnings and CLI inspection parity.
