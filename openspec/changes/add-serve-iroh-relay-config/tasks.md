# Tasks — `[serve.iroh]` relay configuration

- [x] Add `ServeRelayMode` and `ServeIrohConfig` under `[serve]`.
- [x] Validate relay mode against `relay_urls` in `config validate`.
- [x] Pin the keys out of the env overlay and bump the enum definition pin.
- [x] Document the keys, including n0's metadata exposure.

Listener mapping is outside this config-only change. M-REL-3 owns mapping this
policy to the Iroh listener and amending the control-plane requirement that
direct Iroh pairing disables relays.
