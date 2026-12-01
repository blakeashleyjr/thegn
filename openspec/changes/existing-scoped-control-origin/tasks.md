- [x] Bind daemon-backed pane opens and attach probes to the selected scoped
      control origin without local fallback.
- [x] Preserve default local daemon routing when no complete address/token pair
      is selected.
- [x] Add a loopback fixture proving the selected address and scoped token are
      used without creating a local socket.
- [x] Verify compositor startup selects the scoped peer without local daemon
      discovery and retains the local route when the scoped pair is absent.
- [ ] Run host crate check, clippy, and the focused regression tests through the
      Mac build bridge.
