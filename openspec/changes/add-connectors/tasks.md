# Tasks — add connectors

Plan: [WS09 connector and remote daemon plan](../../../docs/superpowers/plans/2026-11-17-sandbox-remote-programme.md)
and its referenced external plan `plan/v2/WS09-connectors-and-remote-daemon.md`.
Repository roadmap: [group J — Remote access](../../../tasks.md#j-remote-access).

The external WS09 item list is not available in this worktree. These grouped
tasks preserve the plan-section split; the exact item IDs must be reconciled
before this change can claim complete item coverage.

## 1. Connector contract — plan sections 3.2–3.8

- [x] 1.1 Specify trusted `[connector.NAME]` config with `kind = "ssh" | "argv"`,
      argv tokenization, validation, and rejection of connector definitions
      from repository overlays. (WS09-P1 items; known: P1-02, P1-03.)
- [x] 1.2 Specify connector token expansion, quoting, path handling, secret
      placement rules, and SSH host-key mapping. (WS09-P1 items.)
- [x] 1.3 Specify core connector types, `Placement::Connector`, stable
      placement clamping, and trusted `remote_env` composition. (WS09-P2 items;
      known: P2-03.)
- [x] 1.4 Specify persisted connector location identity and migration-safe
      resolution. (WS09-P2 items.)
- [x] 1.5 Specify credential resolution, UI states, refresh/revoke behavior,
      and redaction. (WS09-P3 items.)
- [x] 1.6 Specify supervised exec/PTY, forwarding, copy, `ensure`, and explicit
      `keepalive.hold` ownership. (WS09-P3/P4 items.)
- [x] 1.7 Specify connection reuse, ControlMaster support and fallback, latency
      claims, and mux wire v2 with bounded framing and flow control.
      (WS09-P4 items; known: P4-03, P4-04a.)

## 2. Connector-side remote operations — plan sections 3.9–3.11

- [x] 2.1 Specify connector transport behavior for the remote daemon, including
      binary-safe exec requirements and the no-sync rule for non-binary-safe
      transports. (WS09-P5 items.)
- [x] 2.2 Specify branch-scoped bundle synchronization and connector-side
      forwarding boundaries. (WS09-P6/P7 items; known: P6-01, P6-03, P7-03.)
- [ ] 2.3 Reconcile every WS09 P1–P7 item to exactly one task across this change
      and `add-remote-daemon` using the external plan.

## 3. Compatibility and validation

- [x] 3.1 Modify `terminal-hosts` requirement “Connection kind drives the
      spawned process” to include connector process spawning.
- [x] 3.2 Record WS09-P0-04 results in `design.md` and check the connector
      requirements against the selected mux behavior.
- [ ] 3.3 Run strict OpenSpec validation after the complete item mapping is
      restored from the external plan.
