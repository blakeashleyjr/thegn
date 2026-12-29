- [x] Drop the per-connection enqueue timeout on the shared sink.
- [x] Close and drain a connection's inbound channel and release its local socket as soon as its
      deadline loop exits.
- [x] Pass the configured connection cap to `bridge-revtunnel` and clamp it in the sandbox.
- [x] Document the behavior in `docs/help/share-and-forward.md`.
- [x] Register the delivered change and THE-3346 back-reference in the delivery ledgers.
- [x] Add regression coverage for deadline cleanup and the configured cap through the bridge
      handler.
