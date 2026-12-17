# Tasks — break-glass release retirement

- [x] Add a main-only, reviewer-gated manual retirement workflow.
- [x] Require exact typed confirmation and refuse draft/mismatched releases.
- [x] Test confirmation, release-state guards, and tag retention behavior.
- [ ] Configure the `release-retirement` GitHub environment with required
      reviewers and document its owner setup.
- [x] Persist manifest-bound Homebrew/AUR intents and observed outcomes in a
      compare-and-swap protected-ref ledger.
- [ ] Configure and verify the active `release-publication-ledger/*` ruleset,
      writer token and actor identity, and restrict that writer from other
      source refs before enabling external publication.
- [ ] Add operator-invoked cross-target reconciliation and roll-forward after
      a partial publication.
