## Implementation

- [x] Use a single serialized SMTC worker with bounded queue admission and
      operation deadlines.
- [x] Move current-session COM rebinding out of the WinRT callback; retain only
      a generation increment and capacity-one wake there.
- [x] Keep session registration generation-fenced outside the binding lock and
      roll back partial pair registration.
- [x] Keep a canceled refresh poll's generation pending and register the
      manager callback before the initial session lookup.
- [x] Use the pinned Windows token and async-operation APIs and classify worker
      queue, timeout, and shutdown outcomes; skip jobs whose reply was canceled.
- [x] Add a pure regression proving an unacknowledged refresh generation stays
      pending across a canceled poll.
- [ ] Add explicit operation identity and actor shutdown/cancellation ownership.
- [ ] Make unregister and teardown bounded when COM removal hangs or admission
      is full.
- [ ] Add deterministic native-Windows seam tests for hung operations,
      timeout then retry, cancellation/reload, callback floods and reentrancy,
      concurrent rebind/drop, partial registration/removal failures, poison
      recovery, and shutdown with a full queue or hung removal.
