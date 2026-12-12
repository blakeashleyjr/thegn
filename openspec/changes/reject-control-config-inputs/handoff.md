# THE-2798 handoff

## Implementation

- `crates/thegn-core/src/config_validate.rs`: shared semantic validation rejects control characters in `worktrees_dir` and `repo_roots`, and checks nonempty `[host.<name>.ssh].host` values against `[user@]host` characters. Diagnostics include the key.
- `crates/thegn-core/src/config_write.rs`: `set_key[_checked]`, `set_string_array`, and `upsert_host` refuse unsafe values before writing. The host wizard's existing `[user@]host:port` input remains supported by storing the validated host and numeric port separately.
- `crates/thegn-host/src/cmd/config_health.rs`: doctor regression test verifies the existing shared health collector reports all three findings.
- `crates/thegn-host/src/cmd/doctor.rs`: invalid path values are shown as a safe placeholder, and invalid SSH destinations are skipped by remote doctor probes.
- Tests cover strict validation, config writes, and doctor config health. No dependency or sandbox-default changes.
- Review fixes: reject an SSH username beginning with `-` (it can be parsed as an ssh option), and preserve the host writer's `host:port` input by storing its numeric port separately from the strict host field.

## Verification

`rustfmt --edition 2024` and `git diff --check` completed locally. Per the lane instructions, compile, clippy, and test commands were sent through the Mac bridge, but each stopped before execution: `macrun.sh` could not push base commit `b17ea2701fc2f37dfecce215cc8b31318b7f9288` to the Mac build host and reported “Please make sure you have the correct access rights and the repository exists.” Commands attempted:

- `cargo nextest run -p thegn-core validate_rejects_control_characters_in_path_settings_and_ssh_host`
- `cargo nextest run -p thegn-core config_writer_rejects_unsafe_path_and_host_values`
- `cargo nextest run -p thegn-core upsert_host_writes_reach_and_ssh_and_keeps_siblings`
- `cargo nextest run -p thegn-host doctor_reports_control_characters_in_path_and_host_settings`
- `cargo check -p thegn-core`
- `cargo clippy -p thegn-core --all-targets -- -D warnings`
- `cargo clippy -p thegn-host --all-targets -- -D warnings`

## Open items

- Retry the listed Mac bridge checks when its repository access is restored; this work is not compile-verified yet.
- The requested review commit could not be created: this environment exposes `.git` as read-only, and `git commit` failed creating the worktree index lock. The review changes remain in the worktree.
- The local issue-context recipe reported THE-2798 outside its reviewed active inventory. The Linear issue read was unavailable because the thegn daemon was not reachable.
- CodeGraph initialization reported a duplicate `schema_versions.version` row; caller tracing was completed with `rg` and direct inspection of `validate_normalized` and doctor config health.
- AgentMemory tools are not exposed in this session, so the implementation record is retained here. Source baseline: `036af9442000e8c4fb14b10956a5682e85f60831`.
