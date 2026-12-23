Verdict: partial

Changed files:

- `crates/thegn-core/src/config_resolve.rs`: Added optional repository context to `explain`; the core trace now includes effective workspace queue and sandbox mount values and the clamped repo sandbox value.
- `crates/thegn-core/src/redact.rs`: Added `redact_config_origin` for the effective value and every trace value.
- `crates/thegn-host/src/cmd/config.rs`: Removed the CLI-only workspace patch and now calls the core resolver and redactor. The JSON and text output use the resolved origin.
- `crates/thegn-host/src/cmd/mcp.rs`: Added startup repository context to `explain_config` and replaced its local redaction code with the core helper.
- `openspec/specs/sandbox/spec.md`: Documented the matching CLI and MCP workspace trace behavior.
- `test/ignored-result-ratchet.txt`: Removed the now-stale `config.rs` entry after removing the old best-effort cleanup test that was its only match.

Tests added:

- `explain_reports_workspace_override_in_value_and_trace`: proves core `explain` returns the override and a `Workspace` trace entry.
- `config_explain_reports_workspace_override`: proves the CLI explanation prints the override and `workspace` trace.
- `mcp_explain_config_reports_workspace_override`: proves MCP explanation prints the same override and trace.

Verification:

- No compile or test command was run, as required by the lane instructions.
- `git diff --check` passed.
- The requested ratchet script ran, but reported existing repository-wide failures, including `tracked files match committed ignore rules (THE-718 claim is unavailable)`, ignored-result violations in unrelated files, and numerous stale ratchet entries. It also identified the `config.rs` ignored-result entry made stale by this change; that entry was removed. No ratchet allowlist was widened.

Uncertainty:

- Compilation remains unverified because builds and tests are forbidden for this lane. I checked the signatures and visibility of the new resolver calls, `Config::repo_sandbox`, workspace overlay application, and `repo::main_worktree` against their definitions.

Deliberately not done:

- Did not repair unrelated ratchet failures because they are outside THE-3985 scope.
- Did not change user help text because its existing explanation already says it names the winning layer, which now includes `Workspace`.
