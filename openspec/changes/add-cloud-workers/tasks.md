# Tasks — cloud workers core contract

- [x] 1. Add the pure worker request/capability model, stable codes and safe
      summaries, and the legal transition table with unit tests in thegn-core.
- [ ] 2. Add `Placement::AgentOnly` and the canonical refusal. The common launch,
      job, port-forward, pull, and sync-retry paths are guarded. The host job gate
      has regression coverage in `agent_only_runner_admission_returns_the_transport_refusal`;
      other per-surface host regression tests and the full transport-callsite sweep
      remain to be verified.
- [x] 3. Add `[workers]` defaults and semantic validation, example, help, and
      reload classification. Dedicated Home Manager options are intentionally
      omitted; its explicit option subset does not expose this table.
- [x] 4. Keep agent-only envs behind the experimental cloud-worker gate on
      stable and available on dev. Provider-kind registration and live graduation
      proof remain pending in THE-2868 until the adapter is integrated.
- [x] 4b. THE-2887: Codex Cloud and OpenAI Agents kind registration, config,
      admission, capabilities, billing and channel gating; provider adapter
      implementation remains in its follow-on issues.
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
- [ ] 9. THE-2877: `WorkerProvider` service trait, schema v126 worker ledger and
      event log, roster rows, production driver ownership and startup reattach,
      fake provider and conformance suite. Stream/list overlap, account-scoped
      recovery, final-event draining and several crash-boundary acceptance tests
      remain open.
- [ ] 10. Provider integration follow-up: wire MCP/control response envelopes
      and descriptions, enforce provider egress and doctor warnings, and authorize
      any registered operator approval route. These routes and adapters are absent
      from this checkout.
- [ ] 11. THE-2878: catalog rows, HTTP routes, CLI, MCP tools, aliases and
      basic Lead ownership are implemented. Remaining work includes full gRPC
      transport handlers, atomic metered-budget reservation, adapter-staged bundle
      collection, pipeline-stage worker launch/wait, response schema snapshots,
      and hermetic MCP-client lifecycle coverage. Worker ownership remains in
      memory and fails closed after a daemon restart.

- [ ] 11. THE-2881: structured state-change and provider-call log lines with a
      redaction test; shared worker doctor rows plus the provider credential,
      reachability and version hook (bounded, offline-safe); the idle worker
      reaper tick and `thegn env reap --workers [--unrecorded]` with
      `[workers] idle_archive_after_secs`; and shared `WorkerStatusReport` output.
      The CLI status command is wired; `workers.status` and the remaining reviewed
      archive, timeout, inventory, and doctor acceptance gaps remain open.

- [ ] 11. THE-2880: worker UI. The host contains pure row/pane/approval/notice
      models, a bounded event relay, provider-text redaction/display escaping,
      runtime approval validation, and a provider-neutral budget-raise operation
      with fake-provider coverage. The 80x24/120x40 tests still inject ledger rows
      and events directly; they have not been run in this no-build lane. Open:
      live sidebar/fleet/inbox/keymap/notification wiring, persisted production
      model/budget/provider-URL/retry data, and end-to-end snapshots driven through
      the attached host surface and fake provider.

- [ ] 10. THE-2851 records the Managed Agents HTTP contract: scoped Files pages
      use `next_page`, session usage and requires-action payloads are parsed from
      their documented shapes, and reconnects open the stream before bounded,
      complete history consolidation with ID dedupe. Unit coverage is added for
      pagination, reconnect overlap, malformed action IDs, rate limits, handshake
      deadlines, and credential redaction; live API smoke remains outstanding.

- [ ] 11. THE-2879: per-worker budget/max_turns/timeout, `paused_budget`,
      hard-budget pass-through and thegn-side interrupt, budget raise
      (`WorkerRuntime::raise_budget_by`, MCP gated by `agents_may_raise_budget`),
      per-env and global slot leases with reaper (schema v137), metered daily cap,
      worker spend on the top bar and budget alerts. The `thegn worker budget`
      CLI verb and its HTTP/MCP routes remain: no `thegn worker` surface exists in
      this checkout yet.

- [ ] 13. THE-4593: ledger branch column (schema v149), orphaned/stale/uncollected
      marking, the `thegn agent list` cloud section, and local
      `thegn worker adopt|archive` are implemented. Open: following a Claude Code
      cloud session to its end (Claude Code documents no session state, list or
      stop call), a registered Claude Cloud worker adapter that records its own
      dispatches, the live panel, and removing remote worker branches.

- [ ] 12. THE-2887 adds Codex Cloud and OpenAI Agents provider registration,
      config, admission, capabilities, billing, and channel gating. Its Linear
      project maps to Thegn hosted execution — pools and recovery; capability-row
      and Codex Cloud billing confirmation against the epic remains outstanding.
