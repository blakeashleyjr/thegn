# THE-2456 harness-seam qualification handoff

## Revision and disposition

Source review pinned to `29260c2194488917d0fb7c9a02b820d37f2f8a1c` (`docs(agent): qualify harness registry and resume contract`). This handoff accompanies a documentation/metadata-only follow-up in the same issue worktree. No Rust implementation was changed in that pass; a later lane wired the workspace MCP ceiling and diagnostics recorded in 4.1–4.3, but those source changes and tests have not been executed. Verdict: partial; archive remains open. THE-117 remains closed for the shipped implementation. THE-2456 owns the residual fixes and all unexecuted qualification.

This checked-in note is the durable, revision-pinned record. `.lane/report.md` is local scratch and is gitignored. After this follow-up is committed, pin refreshed qualification to that commit and attach these results to THE-2456.

## Source findings and scenarios

| Requirement/scenario | Source evidence and outcome | Residual / owner |
| --- | --- | --- |
| Registry and capability contract (1.1–1.4) | Core registry and conformance tests are present: `registry_is_closed_and_ids_unique`, `caps_agree_with_ops`, `home_facts_match_the_pre_seam_provider_table`, `headless_templates_match_the_pre_seam_match_arms`, `every_resume_impl_quotes_its_id`, `session_layout_matches_its_own_fixture`, and parser/delegation tests. None executed in this lane. | Core 95% coverage gate and tests remain unverified. THE-2456. |
| Bounded session discovery and usage walker (2.1) | `crates/thegn-svc/src/sessions.rs::discover` collects matching entries into vectors and sorts before `truncate(MAX_SESSIONS)`; afterward each selected file is read fully with `std::fs::read`. `collect_session_files` skips directories but does not require regular files, so matching FIFO/symlink entries are accepted. `crates/thegn-svc/src/usage.rs::collect_transcripts` remains a separate Claude-specific token-rollup walker. Existing discovery tests are present but unrun. | Implement genuinely bounded enumeration and reads, reject non-regular entries/symlinks as specified, refactor token rollup onto the shared walker, and add bounded-read/non-regular fixtures. THE-2456. |
| Login carry and doctor probe (2.2–2.3) | Registry lookup and `HomeSpec` based source paths exist; doctor has per-harness probe source. No runtime login-carry or doctor invocation was performed. | Runtime evidence remains outstanding. THE-2456. |
| Session catalog/transport availability (3.1–3.2) | Catalog and CLI implementation source exists. `agent.sessions` is declared for `SurfaceSet::ALL`; no HTTP, gRPC, MCP, or plugin invocation was performed. | Verify filtered CLI JSON; MCP serving-worktree restriction; HTTP/gRPC read gating; plugin `host.call` against the catalog. Run catalog ratchets. THE-2456. |
| Exact native resume, empty/missing/invalid/option-like ID (3.3) | `agent_open` filters empty resume strings before command construction; `command_for_with` checks ID shape and builds the harness command, but does not resolve the ID against discovered sessions. The existing malformed-ID test directly exercises the command helper, not launch boundary/no-child behavior. | Reject explicit empty, well-formed missing, and option-like IDs before spawn; add launch-boundary no-child regressions. Keep automatic missing-store cold fallback. Verify native exact resume and missing/invalid IDs. THE-2456. |
| Codex discovery-to-resume round trip (3.3) | `sessions.rs::discovers_codex_rollouts_and_ignores_non_rollout_files` pins a rollout filename stem as the ID; command composition forwards the supplied ID. This does not prove native CLI resume reopens that conversation. | Return the native conversation ID and add a realistic rollout discovery-to-resume regression. THE-2456. |
| Automatic resurrection and cold fallback (3.4–3.5) | `worktree_launch.rs::resume_command_override` discovers by worktree with `harness: None`, then passes the newest ID to the configured agent. Existing pure decision tests and cold-launch test are present but unrun. | Filter by effective launch harness before selecting newest; add a mixed-harness worktree case with the other harness's record newer. Preserve/execute the missing-store cold-fallback test. THE-2456. |
| MCP scope intersection and workspace clamp (4.1–4.3) | Core scope intersection tests include `serve_scopes_inner_level_cannot_widen_the_outer`, `serve_scopes_fail_closed_on_unparseable_level`, and `serve_scopes_full_ladder_intersects`. Source now wires one workspace-aware resolver into startup intent, serving and doctor, with verified checkout roots, fail-closed refusal/identity handling, captured alias identities, and an absent-ceiling default; fixture tests cover checkout layouts, hostile metadata, alias admission, `tools/list`/`tools/call`, and doctor report/JSON forms. None of these source tests or runtime scenarios has been executed. | Deferred verification only: run the MCP/doctor fixtures and workspace scope narrowing/reporting scenarios, confirm read/write narrowed to read across `tools/list`, `tools/call` and both doctor forms, and verify workspace cannot add scope outside the outer grant. `config/config.toml.example` and `docs/cli.md` match the intended behavior. THE-2456. |
| Discovery diagnostics and published surfaces (5.1) | CLI `agent sessions` emits filtered records/JSON, but unknown harness and registered harness without store collapse to an empty successful list. `cmd/session.rs` ordinary `session open` sets `resume: None`; direct native resume is available through control-plane launch. | Add fixtures for unknown-harness error and absent-capability explanation. Cover filtered CLI JSON, MCP worktree restriction, HTTP/gRPC read gates, plugin `host.call`, session listing and exact resume. Published agent help must explain session listing/exact resume and scope keys `[mcp.serve].scopes`, `[profiles.<p>.mcp_serve].scopes`, `[workspace.<slug>.mcp_serve].scopes`, and `--scopes`. THE-2456. |
| Extension docs (5.2) | `docs/extending/harness.md` exists and describes the seam. Published-doc validation was not run. | Validate docs in the follow-up. THE-2456. |

## Gates and outcomes

The lane forbids builds, tests, and `just`; therefore the following outcomes are **not run**, not passes:

- Unit/regression tests and core coverage, including `control_wire_matches_the_committed_snapshot`.
- Catalog and help ratchets.
- Strict OpenSpec validation.
- `just ci`.
- Runtime scenarios: CLI/MCP/HTTP/gRPC/plugin surfaces, doctor, login carry, exact native resume, empty/missing/invalid/option-like launch refusal, automatic cold fallback, workspace scope narrowing/reporting, and mixed-harness resurrection.

The offline `python3 scripts/delivery_state.py validate` command was run and
failed. It reported 26 existing changes beyond the seven-day archive
reconciliation window, issue inventory ordering inversions (`THE-2945` before
`THE-2942` and `THE-3072` before `THE-2874`), and a plugin snapshot missing the
generated control `Scope` enum. Both ordering inversions are also present at
the pinned baseline. These unrelated delivery errors were not changed here.
JSON parsing for `delivery/index.json` and `delivery/issues.json` and
`git diff --check` passed. The required lane ratchets printed no `ERROR` lines
and ended with `ratchets-done`.

Run each in a follow-up permitting execution. Record command, revision, and actual result. Archive only when required checks pass or an approved OpenSpec residual names an owner. Then synchronize the task ledger, archive copy, delivery metadata, and THE-2456 tracker evidence. THE-117 remains closed.
