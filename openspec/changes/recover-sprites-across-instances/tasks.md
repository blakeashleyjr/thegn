# Tasks

- [x] Creation marker module with a pure adopt decision.
- [x] Stamp the marker on create and refresh it on reattach.
- [x] Adopt a marked sprite on reattach, checkpoint and restore.
- [x] Tests: lapsed lease adopts; live lease refuses; marker unit tests.
- [x] Environments help page.
- [x] Check the marker before a destroy and a lease renewal; disown a taken-over
      record; `env down --force` covers only an unreadable marker (THE-4663).
- [x] Require the marker stamp for an automatic adoption and recorded evidence
      for a handover; check ownership on reattach, before each DELETE and across a
      restore; keep an explicit disown final (THE-4663).
