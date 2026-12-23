# RT-46 · THE-3728

- [x] Add the `iroh` feature and `platform::IrohTransport` to `thegn-client`,
      reusing the native transport's HTTP framing and WebSocket wrapper.
- [x] Keep one QUIC connection per transport, redial after the host closes it
      or a request on it fails underneath, and refuse unsafe addresses and
      tokens before dialling.
- [x] Run `views_integration` and `attach_integration` over a direct Iroh
      endpoint as well as the unix socket (`--features iroh`).
- [x] Add the feature-enabled run to `just check-features`.
- [ ] Central verification: `just check-wasm` and the full gate.
