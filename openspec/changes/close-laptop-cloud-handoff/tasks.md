# Tasks — close-laptop cloud handoff

- [x] 1. Record the design boundary, lifecycle, provider capabilities, security
      model, and implementation slices.
- [ ] 2. Implement durable handoff ownership, idempotent dispatch and restart
      reconciliation.
- [ ] 3. Add provider adapters and capability refusals, starting with Sprites.
- [ ] 4. Add authenticated run status, event replay, reattach and safe result
      collection.
- [ ] 5. Route terminal and needs-input transitions through notifications.
- [ ] 6. Add revocable, expiring read-only status sharing.
- [ ] 7. Add regression coverage, help updates, and provider verification per
      implementation slice.
- [ ] 8. Reuse worker ledger/runtime and admission; define machine-independent
      ownership, durable inbox outbox, fencing and uncertain recovery.
- [ ] 9. Define validated dirty-worktree input snapshots, sensitive-material
      exclusions, target verification and conflict-safe result landing.
- [ ] 10. Verify Sprites and Vercel provider capabilities with conformance and
       doctor gates; preserve account/environment/placement binding.
- [ ] 11. Define authenticated control capability catalog/scope, authorization,
       event-loop wake/render damage path (or record none), help-context keys
       and help-ratchet updates for each interactive surface.
- [ ] 12. Plan schema migration as `migrate_vNEXT` and
       `verify_vNEXT_schema`; integrator assigns the version at fold.
- [ ] 13. Run `just ci` including OpenSpec validation.
