# RT-46 · THE-3728 · THE-3970

- [x] Add the `iroh` feature and `platform::IrohTransport` to `thegn-client`,
      reusing the native transport's HTTP framing and WebSocket wrapper.
- [x] Keep one QUIC connection per transport, redial after the host closes it
      or a request on it fails underneath, and refuse unsafe addresses and
      tokens before dialling.
- [x] Run `views_integration` and `attach_integration` over a direct Iroh
      endpoint as well as the unix socket (`--features iroh`).
- [x] Add the feature-enabled run to `just check-features`.
- [x] Accept a caller-provided Iroh secret key and use it for endpoint
      identity, including a peer-bound bearer in the shared Iroh integration
      fixture.
- [ ] Integrate the RT-5 per-profile key store/session interface and prove a
      peer-bound bearer still works when the GUI recreates its transport from
      the same stored key.
- [x] Apply C3 stream priority classes: attach > control and views > events
      (shared table, THE-4364); C7 dynamic focus and budget policy remains out
      of scope.
- [x] Detect a resume from suspend and redial (THE-4364).
- [x] Regress request deadline cleanup, stale connection replacement, and a
      timed-out WebSocket upgrade that must redial.
- [x] Reset only the stream of a timed-out or failed exchange, and close the
      shared connection only after an unanswered liveness probe (THE-4641).
- [x] Move invitation parsing (v1/v2, relay URLs, compact and base64url QR
      text) into `thegn-client` and delete the mobile spike's copy (THE-3970).
- [ ] Verify `attach_integration` and `views_integration` pass over direct and
      relay-only Iroh (`--features iroh-test-relay`); implemented, awaiting
      central run.
- [ ] Central verification: `just check-wasm` and the full gate.
- [x] Add a tokenless `iroh_transport::pair` that redeems an invitation, and
      keep `IrohTransport::new` strict about empty tokens (THE-4734).
