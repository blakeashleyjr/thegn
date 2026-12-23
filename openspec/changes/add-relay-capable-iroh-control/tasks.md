# Tasks

# M-REL-2 · roadmap J 125 listener API slice

Follow-up linkage: M-REL-4 (THE-3133) adds opt-in client relay dialing.
Invitation/profile wiring remains M-REL-5; daemon configuration remains under
roadmap J 125.

- [x] Add `RelayPolicy` and `bind_control` to the Iroh control module, keeping
      `bind_direct` as the `Disabled` wrapper and address lookup cleared.
- [x] Add `control_address`, which reports the endpoint ID, concrete direct IP
      addresses and the home relay URL, with a bounded wait for the relay.
- [x] Test disabled and relay-only address behavior, empty custom policies,
      bounded failure, in-process custom relay connectivity, and URL redaction.
- [x] Add opt-in client relay dialing with default refusal, custom URL
      validation, and relay-only pairing/reconnect coverage.
- [x] M-REL-10 (THE-3139), partial: `relayed_peer_identity_is_the_client_endpoint_id`
      proves a phone pairing binds the client endpoint id over relay-only and
      direct paths.
- [ ] M-REL-10 (THE-3139): process-level relay qualification
      (`crates/thegn-host/tests/serve_iroh_relay_process.rs`: relay-only,
      wrong-IP fallback, revoke, cross-daemon). Blocked on M-REL-5/M-REL-7
      (`pair direct new --relay-url`, relay-aware `redeem`/`me --json`), which
      are absent from this worktree's HEAD. The `tg/fint-15` ref contains these
      APIs, but integrating them here also requires unrelated shared changes;
      keep this task open until those prerequisites land on the integration
      branch and all four Linux process cases have remote gate evidence.
- [ ] Report the selected direct/relay path from `pair direct me` (THE-3136)
- [ ] Run `just ci` (central CI verification; this lane cannot build or test).
