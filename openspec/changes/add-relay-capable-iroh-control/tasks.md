# Tasks

- [x] Add `RelayPolicy` and `bind_control` to the Iroh control module, keeping
      `bind_direct` as the `Disabled` wrapper and address lookup cleared.
- [x] Add `control_address`, which reports the endpoint ID, concrete direct IP
      addresses and the home relay URL, with a bounded wait for the relay.
- [x] Test the disabled policy, the relay-without-direct-IP address, the
      empty custom list, and the bounded wait against an unreachable relay.
- [ ] Test a custom policy against an in-process relay server. Blocked:
      iroh's `test-utils` feature adds new duplicate crates to `Cargo.lock`,
      which the shrink-only duplicate-crate ratchet rejects.
- [ ] Teach `ControlClient` to dial a relay address from an invitation.
- [ ] Expose a relay policy through `thegn serve` and direct invitations.
