# Tasks — Scope persistent provider Nix store reuse

- [ ] Bind store reuse to admitted signer, closure, worktree/revision, tunnel
      generation, and launch policy.
- [ ] Partition or refuse reuse across restart and cross-worktree transitions;
      fail closed for legacy stores.
- [ ] Revalidate checkpoint trust identity before manual restore and warm-spare
      recycle, and test mismatched scopes.
- [ ] Exercise rejected fixture imports through the admission path and prove
      they are neither registered nor executed.
- [ ] Report selected store and actual admission state in doctor text and JSON,
      without key material.
