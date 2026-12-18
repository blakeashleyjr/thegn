# Tasks

- [ ] Add bounded persistent hint storage and generation fencing.
- [ ] Add corruption, expiry, identity, restart, and out-of-order regression
      coverage.
- [ ] Integrate lookup into automatic selection only, respecting the explicit
      backend path and the configured host/none stop.
- [ ] Preserve current floor and admission checks; write success only after
      OCI attestation plus exec preflight or trusted namespace-wrapper post-entry
      acknowledgement.
- [ ] On eligible hinted failure, restore the full configured walk and
      invalidate by the observed key and generation; keep terminal refusals
      terminal.
- [ ] Add launch-resolution regressions for hit, fallback, explicit selection,
      admission rejection, fresh bwrap/Systemd proof, and no success write before
      launch proof.
- [ ] Wire explicit recheck actions to advance the shared epoch before probing,
      observe it before live backend use, and cover cross-client memo invalidation
      plus stale in-flight proof publication.
