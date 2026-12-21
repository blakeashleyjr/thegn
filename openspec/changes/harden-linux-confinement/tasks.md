# Tasks — harden Linux confinement

## Sandbox task group

- [x] W0: Author this change and reconcile it with the checked-in WS03-P0-01
      (`apis.md`, partial) and P0-02 (`exec-cost.md`, provisional) records.
- [ ] W0: Finalise the WS03-P0-01 API record, the P0-02 helper-shape decision
      (amend the helper requirement if it selects `thegn-confine-exec`), and
      the P0-03 userns distro matrix. Keep unverified APIs and hosts
      unavailable; no item resting on them merges first (B8).
- [ ] W1: Implement the `thegn-confine` policy types and helper entrypoint,
      materialisation, refusal codes, seccomp terminal filter, exact-tty Landlock
      rules, and capability-floor reporting (WS03-P1-02, P1-04, P1-05, P1-06,
      P1-06b).
- [ ] W1: Implement bwrap real-shape run-probes, first-frame-safe scheduling,
      argv reporting, controlling-terminal behavior, curated child environment,
      and scope pids cap (WS03-P3-01 and related W1 items).
- [ ] W2: Implement systemd property mapping and in-unit attestations; suppress
      user-manager IP address properties (WS03-P4 items).
- [ ] W2: Implement Landlock-only backend selection and its private-tmp,
      port-pin, and sealed refusal rules (WS03-P3/P5 items).
- [ ] W3: Implement helper-owned egress bridge startup and fail-closed
      readiness; enforce host-executed cache write boundaries (WS03-P6/P7 items).
- [ ] W3: Implement Linux userns status diagnostics and nested-sandbox policy;
      reconcile the shared diagnostics requirement with WS07 before archive.
- [ ] W3: Sync and archive this change at wave end. Put W4 to W6 additions in
      the WS03-P7-02/P7-03 follow-up delta (B6).
