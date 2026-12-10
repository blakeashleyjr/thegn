## Implementation

- [x] Use a single serialized SMTC worker with bounded queue admission and
      operation deadlines.
- [x] Move current-session COM rebinding out of the WinRT callback; retain only
      a generation increment and capacity-one wake there.
- [x] Keep session registration generation-fenced outside the binding lock and
      roll back partial pair registration.
- [ ] Add explicit operation identity and actor shutdown/cancellation ownership.
- [ ] Make unregister and teardown bounded when COM removal hangs or admission
      is full.
- [ ] Add deterministic native-Windows seam tests for hung operations,
      cancellation/reload, reentrancy, registration/removal failures, and drop.
