# Tasks — agent harness seam

## 1. The seam (thegn-core)

- [ ] 1.1 New `thegn_core::harness`: object-safe `Harness` trait, `HarnessCaps`
      bitset, `HomeSpec`, `SessionLayout`, `SessionRecord`, closed `HARNESSES`
      registry with `harness(id)` lookup. No `async fn` (provider-trait
      ratchet); no I/O.
- [ ] 1.2 `claude` and `codex` impls absorbing the existing knowledge
      (`account::PROVIDERS` row, `headless_command` arm, `parse_claude_usage` /
      `parse_codex_rollup`, session-store layout); `aider` (headless only) and
      `antigravity` (usage only) with honest cap bits.
- [ ] 1.3 Cross-harness conformance tests (every RESUME impl quotes its id;
      every SESSIONS impl's globs match its fixture; caps ⇔ ops agreement) +
      per-impl unit tests moved with the code (95% core line gate).
- [ ] 1.4 Delegate the scattered sites through the seam, behavior-identical:
      `agent_task::headless_command`, `usage::parse_*`, and keep their existing
      tests green unchanged.

## 2. I/O drivers (thegn-svc / thegn-host)

- [ ] 2.1 Generic session-store walker in `thegn-svc` driven by
      `SessionLayout` (bounded file count, mtime-sorted); refactor the usage
      gather/token rollup walkers onto it.
- [ ] 2.2 `daemon/agent_open.rs::bare_provider` → registry lookup; sandbox
      login-carry reads the auth-critical list from `HomeSpec`.
- [ ] 2.3 `thegn doctor`: one probe row per configured harness (binary on
      PATH, home present, auth marker, session store found), following the
      Probe shape contract.

## 3. Session history + resume

- [ ] 3.1 Capability row `agent.sessions` (Read): `Verb` variant + `Verb::ALL`,
      `required_scope` arm, `cap(...)` row, `ControlApi` method, HTTP route —
      implement on HTTP/CLI/MCP; record a `SURFACE_GAPS` entry for gRPC/plugin
      if not mirrored (catalog tests enforce either way).
- [ ] 3.2 `thegn agent sessions [--worktree <w>] [--harness <id>] --json`
      following the one-emitter JSON convention.
- [ ] 3.3 `AgentLaunch.resume: Option<String>`; validate the id shape, resolve
      through `Harness::resume_command`, refresh the pinned `control_schema`
      snapshot.
- [ ] 3.4 Per-`[[agents]]` `resume = false` config key; resurrection
      auto-resume with cold-launch fallback; document the key in
      `config/config.toml.example`.
- [ ] 3.5 Unit tests: resume command resolution, invalid-id refusal,
      auto-resume fallback ordering (pure decision logic in core).

## 4. Scoped MCP control

- [ ] 4.1 Rebase on the in-flight MCP write-tools branch (scoped state tools);
      do not fork its `--scopes` machinery.
- [ ] 4.2 Config keys `[mcp.serve] scopes` + profile/workspace overlays;
      clamp-only resolution (pure, unit-tested: inner may only narrow;
      unparseable level contributes the empty set); `--scopes` intersects last.
- [ ] 4.3 Startup + `thegn doctor` print the effective scope set and the
      clamping level; document the keys in `config/config.toml.example`.

## 5. Docs + gates

- [ ] 5.1 Update `docs/help/ai-usage.md` / agent help pages for `agent
sessions`, `resume`, and the scoped-serve keys (help ratchet: any new
      action id must be claimed and mentioned).
- [ ] 5.2 `docs/extending/`: how to add a harness (the seam recipe).
- [ ] 5.3 Run `just ci` once at the end (includes openspec validate, catalog
      ratchets, control-schema snapshot, coverage).

## THE-2456 qualification evidence

This section records the archive qualification status as of source revision
`29260c2194488917d0fb7c9a02b820d37f2f8a1c`. Existing tests are named as
source evidence, not as executed results. This lane did not run tests, builds,
or `just` commands; no runtime scenario or gate is marked verified. The durable,
revision-pinned handoff for THE-2456 is `qualification.md`; `.lane/report.md`
is local scratch and is not durable across a clean checkout.

| Item | Current evidence | Qualification / residual |
| --- | --- | --- |
| 1.1 | `crates/thegn-core/src/harness.rs`; `registry_is_closed_and_ids_unique`, `caps_agree_with_ops` | Present in source; tests not run. |
| 1.2 | `harness.rs`; `home_facts_match_the_pre_seam_provider_table`, `headless_templates_match_the_pre_seam_match_arms`, usage delegation tests; `crates/thegn-host/src/daemon/agent_open.rs` | Current registry and dispatch present; tests not run. |
| 1.3 | `harness.rs`; `every_resume_impl_quotes_its_id`, `session_layout_matches_its_own_fixture`, `caps_agree_with_ops`, parser tests | Conformance cases present; 95% gate not run. |
| 1.4 | `crates/thegn-core/src/agent_task.rs`; headless template tests; `crates/thegn-svc/src/usage.rs` | Delegation is visible in source; existing behavior tests not run. |
| 2.1 | `crates/thegn-svc/src/sessions.rs`; `discovers_claude_sessions_with_summary_and_unlinked_flag`, `discovers_codex_rollouts_and_ignores_non_rollout_files`, `absent_store_yields_nothing_and_never_errors`; `crates/thegn-svc/src/usage.rs::collect_transcripts` | Residual: the 500-file cap is applied after collecting and sorting an unbounded set, selected files are read in full, and matching non-directory entries are not restricted to regular files (FIFO may stall; symlink may escape the store). Token rollup still uses its own Claude-specific `collect_transcripts`, so the walker-refactor requirement is incomplete. Add bounded traversal/read tests and non-regular-file rejection before claiming 2.1. No tests run. Owner: THE-2456. |
| 2.2 | `crates/thegn-host/src/daemon/agent_open.rs`; `crates/thegn-core/src/harness.rs` | Registry lookup and home facts present; no runtime login-carry exercise. |
| 2.3 | `crates/thegn-host/src/cmd/doctor.rs` | Harness probe source exists; no doctor invocation performed. |
| 3.1 | `crates/thegn-core/src/capability.rs`, `crates/thegn-svc/src/control/routes.rs`, `http.rs`, `grpc.rs`, `crates/thegn-host/src/cmd/{agent,mcp}.rs` | Catalog declares `SurfaceSet::ALL`; no `agent.sessions` gap found. Catalog/transport tests not run. |
| 3.2 | `crates/thegn-host/src/cmd/agent.rs`; `docs/help/cli.md` | CLI command and help listing present; no CLI invocation performed. |
| 3.3 | `crates/thegn-host/src/daemon/agent_open.rs`; `crates/thegn-core/src/harness.rs`; `resume_resolves_to_the_harness_resume_form`, `an_invalid_resume_id_is_refused_and_never_interpolated` | Residual: the launch caller drops explicit `Some("")` and starts cold; nonempty IDs are shape-checked and mapped to a command without proving the session exists; accepted option-like IDs can reach native CLI argument position. The malformed-ID test calls the command helper directly and does not prove launch refusal/no child. Add launch-boundary empty, missing, and option-like regressions with no-child assertions. Discovery currently returns a Codex rollout filename stem rather than the native conversation ID; qualify discovery-to-resume using a realistic rollout and the native ID. Keep the missing-store automatic-resurrection cold-fallback test. No tests run. Owner: THE-2456. |
| 3.4 | `crates/thegn-core/src/config.rs`, `crates/thegn-host/src/handlers/worktree_launch.rs`; `resume_composes_the_harness_resume_form`, `resume_without_a_session_launches_cold` | Opt-in and cold fallback paths are present; fixture tests not run. Residual: automatic resurrection candidates are not filtered by the effective launch harness before selecting the newest worktree record. Add a mixed-harness worktree case where the other harness has the newer record. Owner: THE-2456. |
| 3.5 | `crates/thegn-core/src/agent_task.rs`; `auto_resume_requires_opt_in_capability_and_a_session`, `auto_resume_declines_a_harness_without_resume_support` | Pure decision tests present; tests not run. |
| 4.1 | `crates/thegn-host/src/cmd/mcp.rs`, `crates/thegn-host/src/cmd/doctor.rs`, `crates/thegn-core/src/repo.rs`, `crates/thegn-core/src/control.rs`; `mcp_serve_scope_resolution_uses_verified_workspace_checkout`, `mcp_workspace_scope_refuses_hostile_git_metadata`, `mcp_workspace_refused_without_scope_ceiling_keeps_default_grant`, `mcp_serve_alias_workspace_binding_is_read_only_before_admission` | Partial delivery: startup intent, serving and doctor share the workspace scope resolver, verified checkout roots (main checkout, linked worktree, separate Git directory) preserve bindings while refused overlays or unverifiable identities fail closed, alias bindings use captured identities, and an absent workspace ceiling keeps the default grant. These source tests were not run; runtime `tools/list`/`tools/call` and alias admission verification remain deferred. Owner: THE-2456. |
| 4.2 | `crates/thegn-core/src/control.rs`; `serve_scopes_inner_level_cannot_widen_the_outer`, `serve_scopes_fail_closed_on_unparseable_level`, `serve_scopes_full_ladder_intersects` | Core intersection cases are present, including the full ladder, and caller fixtures exercise workspace narrowing against the outer grant; no test was executed. Deferred verification remains. Owner: THE-2456. |
| 4.3 | `crates/thegn-host/src/cmd/mcp.rs`, `crates/thegn-host/src/cmd/doctor.rs`, `config/config.toml.example`, `docs/cli.md`; `mcp_serve_scope_diagnostics_report_the_workspace_clamp` | Startup and doctor use the shared scope resolver and report the effective set plus clamping level; CLI/config docs describe the workspace level and the all-absent default. Diagnostic fixture present but unexecuted, so both human and JSON doctor output remain deferred verification. Owner: THE-2456. |
| 5.1 | `crates/thegn-host/src/cmd/agent.rs`, `crates/thegn-host/src/daemon/service.rs`, `crates/thegn-host/src/cmd/session.rs`; `docs/help/cli.md`, `docs/help/configuration.md`, `docs/help/ai-usage.md`, `docs/help/agent-integrations.md` | Residual: unknown harness and missing session-store capability collapse to successful empty lists instead of the specified error/absent-capability explanation. Surface evidence still required for filtered CLI JSON, MCP serving-worktree restriction, HTTP/gRPC read gates, and plugin `host.call` catalog behavior. Control-plane direct native resume is available; ordinary CLI `session open` sets `resume: None`. Published agent help still needs explicit coverage for session listing, exact resume, and scope keys `[mcp.serve].scopes`, `[profiles.<p>.mcp_serve].scopes`, `[workspace.<slug>.mcp_serve].scopes`, and `--scopes`. Fixtures and published-help/catalog ratchets not run. Owner: THE-2456. |
| 5.2 | `docs/extending/harness.md` | Harness extension recipe exists and describes current session/resume surfaces; published-doc validation not run. |
| 5.3 | `just ci`; `control_wire_matches_the_committed_snapshot`; catalog/help ratchets; core coverage; strict OpenSpec validation | No gate was run: this lane forbids `just`, builds, and tests. The control snapshot, catalog/help ratchets, core coverage threshold, strict OpenSpec validation, and `just ci` all remain unqualified. Run them in a follow-up that permits execution and record each outcome. Do not archive while any required gate remains outstanding. |

Additional archive residuals: workspace MCP clamp wiring and diagnostics are
implemented in source, with fixtures covering `tools/list`, `tools/call`,
verified checkout identity, hostile metadata, alias admission and doctor
reporting, but none of those tests or runtime scenarios has been executed.
Unknown harness and absent session-store diagnostics still need fixtures.
THE-2456 owns these implementation and qualification residuals and every
unexecuted gate. THE-117 remains closed as the implementation issue; delivery
metadata keeps its historical mapping while making THE-2456 the owner of open
qualification. Archive and synchronize the ledger, archive copy, and delivery
metadata only after revision-pinned results show every required check passed or
an approved residual with an owner is recorded.
