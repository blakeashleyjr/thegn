# Add `serve --iroh-relay`

Linear THE-3132 (M-REL-3) connects `[serve.iroh]` configuration to the existing
Iroh control listener. `thegn serve --iroh-relay` starts that listener with the
configured custom or n0 relay policy, while `--iroh-direct` remains
direct-only. Relay mode is dev-channel only, refuses `relay = "off"` before
the Iroh control listener starts, and reports its peer ID, addresses, relay
URL and n0 metadata warning.

Relay-bearing invitations remain a follow-up to M-REL-5: startup prints the
relay URL, but invitation creation still requires a direct address until
`pair direct new --relay-url` exists.
