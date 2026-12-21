# Tasks

- [x] Add value-free exact-target confirmation and owner routing contract.
- [x] Refuse changed identities/scopes, unsupported actions, unavailable owners,
      and owner-denied actions.
- [x] Reject ambiguous identities and verify serialized confirmations contain no
      credential field or value.
- [x] Add disposable fixture tests for routing, exact account targeting, and
      secret-free confirmation.
- [x] Adapt the Connections UI and daemon transport to build inventory rows
      (`bindings.list` `connections`, `connections.act`).
- [x] Show explicit unsupported, unavailable-owner, stale, and ambiguous-target
      explanations in the Connections UI.
- [x] Add the agent-account disconnect adapter, the issue-account reconnect
      adapter and the account-binding policy writer, with denied and
      exact-target fixtures.
- [ ] Start an interactive sign-in or credential replacement from Connections.
- [ ] Add native/macOS runtime evidence and live provider-specific denied
      fixtures.
- [ ] Re-record the `bindings_picker` pixel golden so the account picker's key
      hint can name Tab.
