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
- [ ] Report the selected direct/relay path from `pair direct me` (THE-3136)
- [ ] Run `just ci` (central CI verification; this lane cannot build or test).
