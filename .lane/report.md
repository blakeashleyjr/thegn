Verdict: partial

## Changes

- `crates/thegn-core/src/config_resolve.rs`: added `found` to `KeyOrigin`, added resolver entry points for explicit repository approvals and already-admitted config, and extended repo explanation for sandbox, CI, merge, git, and notification values. Mount paths are normalized before comparison.
- `crates/thegn-core/src/redact.rs`: made the dotted-path value redactor public so host `config get` uses the canonical implementation.
- `crates/thegn-host/src/build_cache.rs`: passed `None` for the optional repository context to the cache doctor provenance lookup, preserving global provenance.
- `crates/thegn-host/src/cmd/config.rs`: use admitted config and persisted approvals, validate resolved key existence including JSON null, expose redacted trace and `cascade_value` in JSON, terminal-sanitize effective and trace values, remove the dead redaction wrapper, and reuse the core path redactor.
- `crates/thegn-host/src/cmd/mcp.rs`: resolve the startup worktree once and use admitted config in the production explain closure; terminal-sanitize effective and trace values; import the new loaded resolver in the test module.
- `openspec/specs/sandbox/spec.md`: document the JSON trace fields and preserved `cascade_value`.
- `.lane/commit-msg.txt`: replaced the deleted original message with a fix-up message.

## Tests

- Updated `mcp_explain_config_reports_workspace_override` to call `explain_key_loaded`, covering the resolver path used by the production closure and asserting the Workspace value and trace label.
- No tests were run, as required by the lane constraints. The requested runtime override, symlink binding, approval transition, fail-closed refusal, additional repository families, and hostile granted repo string regressions are not all covered yet.

## Uncertainty and limits

- `crates/thegn-core/src/config_resolve.rs`: the repo provenance logic is not fully layer-faithful for every sandbox field. In particular, repo sandbox trace attribution still needs dedicated coverage for profile-only changes and clamp outcomes; the workspace-refusal policy is not carried as a structured field in `KeyOrigin`.
- `crates/thegn-core/src/config_resolve.rs`: only representative supported repository families are resolved. Other repo-scoped families may still report the preference value as effective.
- `crates/thegn-host/src/cmd/mcp.rs`: the modified MCP test exercises the loaded resolver helper and not the complete router closure wiring with a startup checkout fixture.
- No compiler or test run was allowed, so compilation is unverified. I checked changed resolver call sites and inspected the referenced APIs, but cannot claim a build result.

## Deliberately not completed

- The full requested regression matrix and all remaining repo-scoped families were not implemented in this pass; doing so needs further static changes and coverage.
- The ratchet command completed and printed pre-existing repository-wide errors, including ignored-result violations and stale ratchet entries across unrelated files. I did not edit those unrelated files or widen ratchet allowlists.
