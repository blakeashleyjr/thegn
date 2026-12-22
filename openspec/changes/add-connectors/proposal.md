# Add connector transports

## Why

Connector placements let a worktree run on a reachable host or service without
treating its transport as a security boundary. The contract needs to define
configuration, process execution, credentials, reuse, and binary-safe data
paths before connector implementations begin.

## Impact

- Adds the `connectors` capability for WS09 plan sections 3.2 through 3.11.
- Adds connector behavior to `terminal-hosts` while preserving existing
  local, SSH, Mosh, Kubernetes, and provider paths.
- Covers the WS09 P1 through P4 connector and mux work, plus connector-side
  requirements shared with P5 remote daemon, P6 sync, and P7 forwarding.
- The complete item-by-item WS09 mapping must be reconciled against the
  external plan `plan/v2/WS09-connectors-and-remote-daemon.md`; that plan is
  not present in this worktree. Known linked items include WS09-P1-02,
  WS09-P1-03, WS09-P2-03, WS09-P4-03, WS09-P4-04a, WS09-P5-02a,
  WS09-P5-02b, WS09-P5-09, WS09-P6-01, WS09-P6-03, WS09-P7-03,
  and WS09-P9-01.
- WS09-P8 items belong to `add-dial-home-worker` (WS09-P8-01); WS09-P9-04
  belongs to `graduate-remote`. They are not implemented by this change.

## Non-goals

- Implementing connector code or config parsing.
- Treating a connector as an isolation boundary.
- Owning the remote daemon's install, version negotiation, or CLI lifecycle;
  those are specified by `add-remote-daemon`.
- Defining the separate dial-home worker or graduating remote features.
