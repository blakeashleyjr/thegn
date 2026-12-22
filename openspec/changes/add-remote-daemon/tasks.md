# Tasks — add remote daemon

Plan: [WS09 connector and remote daemon plan](../../../docs/superpowers/plans/2026-11-17-sandbox-remote-programme.md)
and its referenced external plan `plan/v2/WS09-connectors-and-remote-daemon.md`.
Repository roadmap: [group J — Remote access](../../../tasks.md#j-remote-access).

The external WS09 item list is not available in this worktree. These grouped
tasks preserve the section split; exact item IDs must be reconciled against the
plan before claiming complete coverage.

## 1. Remote daemon — plan section 3.9

- [x] 1.1 Specify isolated remote state directory and idle exit semantics.
      (WS09-P5 items.)
- [x] 1.2 Specify exact `version + git_sha` compatibility from `remote-info`,
      fail-closed skew, and install prompting with default `ask`.
      (WS09-P5 items; known: P5-01, P5-02a, P5-02b.)
- [x] 1.3 Specify compressed content-addressed artifact delivery and the
      `aarch64-unknown-linux-musl` default target; record WS09-P0-05 results in
      `design.md`. (WS09-P5 items.)
- [x] 1.4 Specify optimistic OPEN, explicit keepalive `hold`, and `OpenSpec.shell`
      honoured echo with empty `argv` whenever `shell` is set.
      (WS09-P5 items; known: P5-04a, P5-04b, P5-05.)
- [x] 1.5 Specify only branch-scoped bundle sync and the binary-safe connector
      prerequisite. (WS09-P5/P6 items.)

## 2. Remote control and user surfaces — plan sections 3.12–3.13

- [x] 2.1 Modify control-plane requirements for token-only tunnel peers,
      `connector` observer events, and bounded recovery per source class.
- [x] 2.2 Specify generic AI-free dev-channel dial-home boundary; implementation
      is assigned to `add-dial-home-worker` (WS09-P8-01), not this change.
- [x] 2.3 Specify remote CLI and catalog rows, including connector transport
      status and remote daemon compatibility.
- [ ] 2.4 Map all remote portions of WS09 P5, P8, and P9 to exactly one task
      across the two changes; reserve P8 implementation for
      `add-dial-home-worker` and WS09-P9-04 for `graduate-remote`.

## 3. Compatibility and validation

- [x] 3.1 Modify the existing control-plane requirements for implicit local
      Admin, observer kinds, and session recovery with the remote tunnel rules.
- [ ] 3.2 Run strict OpenSpec validation after restoring the external plan's
      complete WS09 item mapping.
