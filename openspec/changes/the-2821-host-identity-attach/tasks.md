# THE-2821 delivery tasks

- [x] Add a pure host-relation helper and truth-table coverage.
- [ ] Add optional host ID and label fields to the authenticated daemon hello,
      preserving compatibility with older peers.
- [ ] Derive a stable opaque ID from a persistent per-install salt and local
      platform machine ID without sending the raw machine ID.
- [ ] Carry relation state from the active control connection into the scope
      resolver and UI; refresh it on reconnect and endpoint changes.
- [ ] Define and implement the paired control-endpoint registry used by
      `thegn attach <host>`; keep no-argument attach as local session listing.
- [ ] Add production-path tests for hello compatibility, identity, Unix and
      network relation, old daemons, reconnect, endpoint switching, named host
      selection, unknown aliases, and same-host rendering.
- [ ] Update user help and verify the change in the integration lane.
