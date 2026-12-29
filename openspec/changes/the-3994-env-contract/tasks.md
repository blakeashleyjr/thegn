# THE-3994 checklist

- [x] Register every `THEGN_*` name and test that the list is complete.
- [x] Generate the `environment-variables` help page.
- [x] Set `THEGN_CONTRACT` on daemon sessions, forks and agent launches.
- [x] Stop the pi extension reading `THEGN_PANE_ID`.
- [x] Add the generic environment layer to the tolerant loader, admission,
      `config explain` and the host's frozen environment.
- [x] Freeze the hand-written overlay and delete its ratchet file.
- [x] Review `GENERIC_DENY` against trust, credential and explicit-consent
      boundaries; keep compatibility overrides intact.
- [ ] Promote the J §3.6 env-only tunables to typed config keys and resolve
      their consumers through configuration.
- [ ] Cover generic override validation, schema-derived maps and optional
      fields, registry scanner coverage, child-bound contract propagation,
      pi session identity, generated Markdown and compatibility-name shrinkage.
- [ ] Register this change and THE-3994 in the shared delivery ledgers.
