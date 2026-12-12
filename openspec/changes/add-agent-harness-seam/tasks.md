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

This section records a source and test inventory for the archive qualification.
Existing tests are named as evidence, not as executed results. The lane did not
run test/build or `just` commands, and no runtime scenario is marked verified.
The full review and residuals are in `.lane/report.md`.

| Item | Current evidence | Qualification / residual |
| --- | --- | --- |
| 1.1 | `crates/thegn-core/src/harness.rs`; `registry_is_closed_and_ids_unique`, `caps_agree_with_ops` | Present in source; tests not run. |
| 1.2 | `harness.rs`; `home_facts_match_the_pre_seam_provider_table`, `headless_templates_match_the_pre_seam_match_arms`, usage delegation tests; `crates/thegn-host/src/daemon/agent_open.rs` | Current registry and dispatch present; tests not run. |
| 1.3 | `harness.rs`; `every_resume_impl_quotes_its_id`, `session_layout_matches_its_own_fixture`, `caps_agree_with_ops`, parser tests | Conformance cases present; 95% gate not run. |
| 1.4 | `crates/thegn-core/src/agent_task.rs`; headless template tests; `crates/thegn-svc/src/usage.rs` | Delegation is visible in source; existing behavior tests not run. |
| 2.1 | `crates/thegn-svc/src/sessions.rs`; `discovers_claude_sessions_with_summary_and_unlinked_flag`, `discovers_codex_rollouts_and_ignores_non_rollout_files`, `absent_store_yields_nothing_and_never_errors` | Bounded generic walker present; fixture tests not run. |
| 2.2 | `crates/thegn-host/src/daemon/agent_open.rs`; `crates/thegn-core/src/harness.rs` | Registry lookup and home facts present; no runtime login-carry exercise. |
| 2.3 | `crates/thegn-host/src/cmd/doctor.rs` | Harness probe source exists; no doctor invocation performed. |
| 3.1 | `crates/thegn-core/src/capability.rs`, `crates/thegn-svc/src/control/routes.rs`, `http.rs`, `grpc.rs`, `crates/thegn-host/src/cmd/{agent,mcp}.rs` | Catalog declares `SurfaceSet::ALL`; no `agent.sessions` gap found. Catalog/transport tests not run. |
| 3.2 | `crates/thegn-host/src/cmd/agent.rs`; `docs/help/cli.md` | CLI command and help listing present; no CLI invocation performed. |
| 3.3 | `crates/thegn-host/src/daemon/agent_open.rs`; `resume_resolves_to_the_harness_resume_form`, `an_invalid_resume_id_is_refused_and_never_interpolated` | Exact native command and malformed-ID refusal are covered in source tests. Explicit well-formed but nonexistent IDs are not checked against discovery before command construction; THE-2456 must resolve or accept this residual. Tests not run. |
| 3.4 | `crates/thegn-core/src/config.rs`, `crates/thegn-host/src/handlers/worktree_launch.rs`; `resume_composes_the_harness_resume_form`, `resume_without_a_session_launches_cold` | Opt-in and cold fallback paths are present; fixture tests not run. |
| 3.5 | `crates/thegn-core/src/agent_task.rs`; `auto_resume_requires_opt_in_capability_and_a_session`, `auto_resume_declines_a_harness_without_resume_support` | Pure decision tests present; tests not run. |
| 4.1 | `crates/thegn-host/src/cmd/mcp.rs`, `crates/thegn-core/src/control.rs` | Current scopes use config resolution plus final flag intersection; no branch rebase was performed. |
| 4.2 | `crates/thegn-core/src/control.rs`; `serve_scopes_inner_level_cannot_widen_the_outer`, `serve_scopes_fail_closed_on_unparseable_level`, `serve_scopes_full_ladder_intersects` | Scope-intersection cases present, including the full ladder; tests not run. |
| 4.3 | `crates/thegn-host/src/cmd/mcp.rs`, `crates/thegn-host/src/cmd/doctor.rs`, `config/config.toml.example` | Startup, doctor output, and configuration comments are present; no command was run. |
| 5.1 | `docs/help/cli.md`, `docs/help/configuration.md`, `docs/help/ai-usage.md`, `docs/help/agent-integrations.md`, `config/config.toml.example` | CLI command and config example keys are documented. `ai-usage.md` does not appear to explain `agent.sessions` or explicit native resume; review this help-page coverage before archive. |
| 5.2 | `docs/extending/harness.md` | Harness extension recipe exists and describes current session/resume surfaces; published-doc validation not run. |
| 5.3 | `just ci` | Not run: prohibited by this lane's no-`just`/no-build/test constraint. Do not archive while this gate remains outstanding. |

THE-2456 owns all unexecuted qualification gates and the explicit-unknown-session
question. THE-117 remains closed; its delivery index lifecycle has not been
changed because the archive checks are incomplete.
