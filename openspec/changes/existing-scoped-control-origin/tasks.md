- [x] Bind daemon-backed pane opens and attach probes to the selected scoped
      control origin without local fallback.
- [x] Preserve default local daemon routing when no complete address/token pair
      is selected.
- [x] Add a loopback fixture proving the selected address and scoped token are
      used without creating a local socket.
- [x] Verify compositor startup selects the scoped peer without local daemon
      discovery and retains the local route when the scoped pair is absent.
- [x] Open new panes on a selected server through `launch.open`, with no client
      argv, environment, secret path or parent session (THE-4605).
- [x] Refuse to build a client-resolved open for a non-local address (THE-4789).
- [ ] Honour `already_capped` and `secret_env_file_path` only from a same-user
      local peer, and infer neither from a remote argv. The code and its
      regressions are written; tick this when they have passed (THE-4789).
- [ ] Open a new pane from a macOS client to a Linux server by hand (THE-4605).
- [ ] Run host crate check, clippy, and the focused regression tests through the
      Mac build bridge.
