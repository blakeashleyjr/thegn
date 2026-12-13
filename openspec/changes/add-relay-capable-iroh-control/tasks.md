# Tasks

# M-REL-2 · roadmap J 125 listener API slice

Follow-up linkage: client relay dialing from invitations belongs to
`add-native-client`; daemon configuration and relay-bearing invitations remain
under roadmap J 125 and are outside this listener API slice.

- [x] Add `RelayPolicy` and `bind_control` to the Iroh control module, keeping
      `bind_direct` as the `Disabled` wrapper and address lookup cleared.
- [x] Add `control_address`, which reports the endpoint ID, concrete direct IP
      addresses and the home relay URL, with a bounded wait for the relay.
- [x] Test disabled and relay-only address behavior, empty custom policies,
      bounded failure, in-process custom relay connectivity, and URL redaction.
- [ ] Run `just ci` (central CI verification; this lane cannot build or test).
