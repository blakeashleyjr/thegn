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
- [x] 8. THE-2876: add the worker threat model, untrusted input/output envelope,
  explicit credential scheme checks and same-handle file permission reader,
  shared egress decision, and approval-surface pins.
- [ ] 9. Provider integration follow-up: wire MCP/control response envelopes
  and descriptions, enforce provider egress and doctor warnings, and authorize
  any registered operator approval route. These routes and adapters are absent
  from this checkout.
- [ ] 10. THE-2851 records the Managed Agents HTTP contract: scoped Files pages
  use `next_page`, session usage and requires-action payloads are parsed from
  their documented shapes, and reconnects open the stream before bounded,
  complete history consolidation with ID dedupe. Unit coverage is added for
  pagination, reconnect overlap, malformed action IDs, rate limits, handshake
  deadlines, and credential redaction; live API smoke remains outstanding.
