# Tasks — `[serve.iroh]` relay configuration

- [x] Add `ServeRelayMode` and `ServeIrohConfig` under `[serve]`.
- [x] Validate relay mode against `relay_urls` in `config validate`.
- [x] Pin the keys out of the env overlay and bump the enum definition pin.
- [x] Document the keys, including n0's metadata exposure.
- [x] Select the Iroh listener from `[serve.iroh] listen`, with CLI flags taking precedence.

The listener selection keeps the control-plane policy that direct Iroh
pairing disables relays.
