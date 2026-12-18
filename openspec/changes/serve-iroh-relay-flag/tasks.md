# M-REL-3 · THE-3132

- [x] Add the mutually exclusive `--iroh-relay` CLI flag and its dev-channel
      gate and refusal message.
- [x] Map `[serve.iroh]` to the existing Iroh relay policies before daemon
      startup side effects.
- [x] Print peer identity, direct addresses, relay URLs and the n0 metadata
      warning; preserve direct-mode output.
- [x] Add CLI and relay-policy mapping regression tests.
- [x] Update CLI help, release-channel documentation and OpenSpec requirements.
- [ ] Run `just ci` and `cargo nextest run -p thegn-host --features iroh
      -E 'test(iroh_relay_)'` for feature-enabled host acceptance (central
      verification; this lane cannot build or test).

Follow-up: M-REL-5 adds `pair direct new --relay-url` for relay-only
invitations.
