# Tasks — usage export and issuer interoperability

- [x] 1. Add substrate-free versioned usage events and issuer trust scoped to
      issuer, audience and tenant, with expiry validation.
- [x] 2. Define per-profile consent, retained queues, checkpointed event and
      receipt deduplication, scoped corrections and executable offline vectors.
- [ ] 3. Add the opt-in sender and durable profile state in the proxy runtime.
      Prove loopback delivery, lost acknowledgement after receiver commit,
      restart from saved state and one-time correction application. Disable one
      profile with queued work while another remains enabled; prove the first
      sends nothing, retains its queue and resumes at its saved checkpoint
      after re-enabling.
- [ ] 4. Qualify an explicitly selected `thegn-cloud` lane through
      `ModelProviderKind` and `expand_backend`, including proxy-side credential
      resolution. Keep the lane unavailable by default. Record clean-start
      evidence for zero hosted calls when disabled and for configured BYOK
      requests succeeding; no hosted deployment is required.
- [ ] 5. Record central test evidence and reconcile delivery lifecycle. The
      change stays active until tasks 3 and 4 have evidence; the current lane
      cannot execute builds or tests, so its source-level checks are not
      acceptance evidence.
