# Tasks

- [x] Add a direct Iroh control transport to `ControlClient` using explicit
      endpoint IDs and IP socket addresses only.
- [x] Add a separate Iroh control listener that serves the real control router
      with token-only authentication and authenticated peer identity metadata.
- [x] Expose the listener only through an explicit `thegn serve` opt-in and
      provide a direct pairing invitation flow that reuses existing scoped,
      expiring, single-use pairing codes.
- [x] Document direct-only networking constraints, reconnect and revocation
      behavior, and how to return to existing HTTP pairing.
- [x] Add protocol tests for valid redemption, peer ID preservation, scope
      checks, revocation, expiry, replay, wrong identity, and no implicit admin.
- [ ] Verify same-LAN pairing, reconnect, and revocation from Apple-silicon
      macOS to Linux; capture evidence that the flow works without Tailscale,
      dumbpipe, a relay, or hosted address lookup; and confirm that incompatible
      NAT or firewall rules produce a clear direct-path failure diagnostic.
