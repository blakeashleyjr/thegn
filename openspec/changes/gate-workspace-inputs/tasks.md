## Delivery

- [x] Clean ignored and untracked state from reused gate worktrees.
- [x] Reject setup and gate commands that leave workspace inputs or change
      tracked/index state.
- [x] Cover stale state and setup/gate output behavior in gate tests.
- [ ] Bind green verdict records to the folded tree, command/config/environment,
      cache identity, and runner identity.
- [ ] Add an attested generated-path policy and tests for allowed outputs and
      poisoned shared caches.
- [ ] Run targeted tests and clippy on the Mac build bridge.
