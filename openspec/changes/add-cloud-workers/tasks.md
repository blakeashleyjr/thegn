# Tasks — cloud workers core contract

- [x] 1. Add the pure worker request/capability model, stable codes and safe
  summaries, and the legal transition table with unit tests in thegn-core.
- [ ] 2. Add `Placement::AgentOnly` and the canonical refusal. The common launch,
  job, port-forward, pull, and sync-retry paths are guarded; per-surface host
  regression tests and the full transport-callsite sweep remain to be verified.
- [x] 3. Add `[workers]` defaults and semantic validation, example, help, and
  reload classification. Dedicated Home Manager options are intentionally
  omitted; its explicit option subset does not expose this table.
- [x] 4. Clamp agent-only envs on stable and keep them on dev. Codex Cloud and
  OpenAI Agents kind registration, config, admission, and channel gating are
  owned by THE-2887; provider adapter implementation remains in its follow-on
  issues.
- [x] 5. Specify provider capabilities, async contract, transitions, routing,
  results, and safe diagnostics. THE-2873 itself was inaccessible, so the
  contract details use the supplied review requirements and remain unverified
  against that issue.
- [ ] 6. Run `just ci` (includes openspec-validate); this lane forbids builds and
  tests. The shell ratchet script was run separately and printed no errors.
- [ ] 7. Confirm THE-2874's Linear project and reconcile both delivery ledgers;
  the Linear issue page is inaccessible from this environment.
- [ ] 8. THE-2887 adds Codex Cloud and OpenAI Agents provider registration,
  config, admission, capabilities, billing, and channel gating. Its Linear
  project maps to Thegn hosted execution — pools and recovery; capability-row
  and Codex Cloud billing confirmation against the epic remains outstanding.
