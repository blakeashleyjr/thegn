# THE-3329 handoff — reviewer fix pass

Base commit: `bf20e9cd3bee9f949fcec218fa3c75fe6ef2caba`.
The fix-pass changes are in the worktree and intentionally uncommitted per lane instructions; therefore no final commit hash exists yet.

## Decisions and source paths

- Moved non-UTF-8 regression fixtures onto `plugin::platform::non_utf8_path_for_test`, retaining the env and CI regression tests without adding `#[cfg(unix)]` outside the platform seam. Sources: `crates/thegn-svc/src/plugin/env.rs`, `crates/thegn-svc/src/plugin/ci_provider.rs`, `crates/thegn-svc/src/plugin/platform/mod.rs`.
- `resolve_env_with` refuses the internal ambient-inheritance marker in plugin env maps. Only `trusted_native` state set by host trust admission enables ambient inheritance. Source: `crates/thegn-svc/src/plugin/env.rs`.
- `LoadedPlugin::effective_cwd` anchors discovered directory paths to an absolute path. Relative directory-plugin cwd targets are canonicalized and required to remain within the canonical plugin directory; drive-relative and root-relative forms are refused. Both spec validation and `resolve_launch_in` enforce this. Sources: `crates/thegn-svc/src/plugin/loader.rs`, `crates/thegn-svc/src/plugin/sandbox.rs`, `crates/thegn-svc/src/plugin/sandbox_tests.rs`.
- OpenSpec now documents trusted-native non-UTF-8 environment inheritance, cwd confinement, CI local-path refusal, selector validation, the 256-row cap, and that CI provider selection remains unavailable. User help documents cwd confinement. Sources: `openspec/specs/plugin-runtime/spec.md`, `docs/help/plugins.md`.

## Evidence and gates

- The preceding commit `bf20e9c` records failing-first evidence for its four original regressions. That evidence was not rerun during this pass.
- Added reviewer regressions: `directory_manifest_cannot_opt_into_ambient_environment`, `relative_discovery_root_produces_absolute_directory_plugin_launch_cwd`, and `directory_plugin_relative_cwd_cannot_escape_through_parent_components`. The existing `trusted_native_launch_keeps_non_utf8_ambient_variables` and `non_utf8_local_worktree_is_refused_without_a_round_trip` now use the platform fixture.
- No Rust tests, build, or compile checks were run because the lane explicitly forbids them. The required lane ratchet command printed `ratchets-done` and emitted no `ERROR` lines. `git diff --check` was clean.

## Open items

- The required per-worktree state handoff directory is read-only, so this record is kept in the repository as a fallback.
- This session exposes no AgentMemory write tool. `agentmemory status` reports a connected service but critical health with noop provider and no key; the available CLI has no memory-write command. A GET of `/openapi.json` returned 404. No memory entry could be recorded.
- The final commit hash and source citation must be added to AgentMemory by the integrator after commit; this lane is required to leave the worktree uncommitted.
- No unresolved implementation choice identified by source inspection. Compilation remains unverified because builds/tests were prohibited.
