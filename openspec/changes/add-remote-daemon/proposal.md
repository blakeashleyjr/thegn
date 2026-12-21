# Add the remote daemon contract

## Why

A remote worktree needs a daemon contract that can be reached over any
binary-safe connector, survives client detach, and rejects incompatible or
untrusted peers before opening a session. This change records that contract
separately from connector transport behavior.

## Impact

- Adds the `remote-daemon` capability for remote daemon behavior in WS09 plan
  section 3.9 and the remote portions of sections 3.12 and 3.13.
- Modifies `control-plane` for token-only tunnel peers, connector observer
  events, recovery by source class, and the `OpenSpec.shell` honoured-echo
  rule.
- Covers WS09-P5 remote daemon work and the remote parts of P8/P9; P8 is owned
  by `add-dial-home-worker` (WS09-P8-01), and WS09-P9-04 is owned by
  `graduate-remote`.
- Known linked items include WS09-P5-01, WS09-P5-02a, WS09-P5-02b,
  WS09-P5-04a, WS09-P5-04b, WS09-P5-05, WS09-P5-09, and WS09-P9-01.
  The complete WS09 item list must be reconciled against the external plan
  `plan/v2/WS09-connectors-and-remote-daemon.md`, which is absent from this
  worktree.

## Non-goals

- Implementing the daemon, connector transport, or a dial-home worker.
- Allowing token-only tunnel peers to inherit same-UID local administration.
- Graduating remote features or defining the separate `graduate-remote` work.
