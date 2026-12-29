# Tasks

Implemented by WS04-P1; nothing in this documentation change implements
runtime behavior. Tick a task when its owning item merges.

## 1. Pure policy core

- [ ] 1.1 WS04-P1-01 — implement host-pattern parsing and canonicalization;
      unit tests cover grammar, normalization, invalid names, and IP spellings.
- [ ] 1.2 WS04-P1-02 — implement the post-resolution destination guard; tests cover
      denied address classes, metadata addresses, local rules, and `guard_allow`.
- [ ] 1.3 WS04-P1-03 — implement policy evaluation and precedence; unit tests cover
      hard floors, deny-before-allow, IP literals, approvals, and default deny.
- [ ] 1.4 WS04-P1-04 — define config enums and allowlist lowering, including the
      fail-closed `none` behavior and requested-egress record.
- [ ] 1.5 WS04-P1-05 — resolve versioned preset data and user-owned grants; tests
      cover stable version resolution and rejected widening.

## 2. Policy configuration and clamps

- [ ] 2.1 WS04-P1-06 — apply the repo-overlay clamp classifications and emit
      clamp events for forbidden keys.
- [ ] 2.2 WS04-P1-07 — own the wire and policy data shapes.
- [ ] 2.3 WS04-P1-08 — preserve the selected versioned preset and resolved
      policy identity in launch policy data.
- [ ] 2.4 WS04-P1-09 — add the egress feature gate and contract coverage for
      precedence, guard behavior, preset versioning, and route selection.

## 3. Documentation and validation

- [ ] 3.1 Keep this contract aligned with the implemented behavior and the
      owner decisions D1, B11, B14, and B15.
- [ ] 3.2 Validate the OpenSpec change strictly before P1 implementation.
