# Tasks — cloud workers core contract

- [x] 1. Add the pure worker request/capability model, stable codes and safe
  summaries, and the legal transition table with unit tests in thegn-core.
- [ ] 2. Add `Placement::AgentOnly` and the canonical refusal. The common launch,
  job, port-forward, pull, and sync-retry paths are guarded; per-surface host
  regression tests and the full transport-callsite sweep remain to be verified.
- [x] 3. Add `[workers]` defaults and semantic validation, example, help, and
  reload classification. Dedicated Home Manager options are intentionally
  omitted; its explicit option subset does not expose this table.
- [x] 4. Clamp agent-only envs on stable and keep them on dev. Provider-kind
  registration remains in THE-2849 and THE-2852.
- [x] 5. Specify provider capabilities, async contract, transitions, routing,
  results, and safe diagnostics. THE-2873 itself was inaccessible, so the
  contract details use the supplied review requirements and remain unverified
  against that issue.
- [ ] 6. Run `just ci` (includes openspec-validate); this lane forbids builds and
  tests. The shell ratchet script was run separately and printed no errors.
- [ ] 7. Confirm THE-2874's Linear project and reconcile both delivery ledgers;
  the Linear issue page is inaccessible from this environment.
- [ ] 8. THE-2877: `WorkerProvider` service trait, schema v125 worker ledger and
  event log, roster rows, production driver ownership and startup reattach,
  fake provider and conformance suite. Stream/list overlap, account-scoped
  recovery, final-event draining and several crash-boundary acceptance tests
  remain open.
