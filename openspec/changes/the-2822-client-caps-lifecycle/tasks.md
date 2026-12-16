# Tasks

- [x] Keep worker retirement observable until completion and wake the UI when
      the worker exits.
- [x] Allocate a first sampler only in `Mode::Open`; retain parking for existing
      samplers in hidden and paused modes.
- [x] Exercise lifecycle and placement through `ClientCaps` with fake sampler
      inputs, including close and scope-loss replacement races.
- [x] Extend the client capability ratchet to incoming feed dispatch and verify
      forbidden and allowed caller fixtures.
- [x] Reconcile the system-monitor lifecycle requirements and monitor module
      documentation.
- [ ] Run Rust tests and build checks in the central verification lane.
