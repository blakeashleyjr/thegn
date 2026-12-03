# Tasks

## 1. SSH persistence behavior

- [x] 1.1 Make mosh-to-SSH fallback refuse when dtach is unavailable and add a
      fake launch regression.
- [x] 1.2 Resolve named-host doctor probes through launch placement and cover
      the refusal warning.
- [x] 1.3 Quote SSH probe argv and parse complete records; cover banner and
      incomplete output.

## 2. Provider lifecycle and documentation

- [ ] 2.1 Cover Sprites install, verify-before-exec, interrupted upgrade, and
      default teardown through fake remote lifecycle tests.
- [ ] 2.2 Cover fresh Vercel exec, host bridge changes without remote writes,
      and default teardown through fake API lifecycle tests.
- [x] 2.3 Reconcile help and sandbox spec behavior with measured launch rules.
- [ ] 2.4 Run `just ci` in the approved integration environment.
