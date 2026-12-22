Verdict: done

## Fixed

- `crates/thegn-core/src/sandbox.rs`, `crates/thegn-core/src/sandbox_tests.rs`, `openspec/specs/sandbox/spec.md`: systemd's `EnvironmentFile=` property emitted the generated env-file path raw, so an `XDG_STATE_HOME` containing whitespace, quotes or a backslash produced a split/broken unit property even though `ExecStopPost=` already quoted that same path. Both properties now go through `systemd_unit_path` (unquoted when plain, otherwise double-quoted with backslash and quote escaping). Test `sandbox::tests::systemd_environment_file_path_with_spaces_is_quoted` proves the `EnvironmentFile=` path is quoted, points at the real file, and matches the quoted cleanup property.
- `crates/thegn-core/src/sandbox.rs`, `crates/thegn-core/src/sandbox_tests.rs`, `openspec/specs/sandbox/spec.md`: `env_file_record` checked only values for CR/LF and never validated the key, so a host-sourced secret whose name contained a newline or `=` could split or forge a record in a 0600 OCI/systemd env-file (`write_secret_env_file_as` silently dropped only post-hoc). Keys are now checked for record safety (`env_file_key_safe`), `split_env_file_unsafe_secrets` omits unsafe names with the keys-only warning, and `env_file_record` refuses them defensively. Test `sandbox::tests::private_env_file_rejects_record_breaking_names` proves bad names are rejected/omitted while safe secrets are still written.
- `crates/thegn-core/src/sandbox.rs`, `crates/thegn-core/src/sandbox_tests.rs`, `config/config.toml.example`: `oci_prefix_for` matched every `is_oci()` backend in its podman `--url`/`--connection` arm, so configuring `[sandbox] oci_host` with the Apple or reserved OCI backends injected invalid podman connection flags into every container command (`container --connection ...`). The connection flag is now limited to Podman, PodmanRootful and Docker; other engines ignore it like non-OCI backends. Test `sandbox::tests::oci_prefix_injects_remote_daemon_connection` now asserts Apple/Wsl/Smol stay at their plain binary prefix.
- `crates/thegn-core/src/sandbox.rs`, `crates/thegn-core/src/sandbox_tests.rs`: `bwrap_bind_dest` accepted a root equal to the destination itself, so two mounts sharing a symlinked destination treated each other as a visible root and kept the symlinked bind instead of dropping it (bwrap then fails `Can't mount on symlink destination`). Roots equal to the destination are now excluded. Test `sandbox::tests::bwrap_bind_dest_table` adds a duplicate-destination root case that must `Drop`.

## Findings

### Stopped or created owned container blocks every subsequent OCI launch
- Severity: high
- `crates/thegn-core/src/sandbox.rs:4620`
- After a user stops a worktree's keep-alive container (`podman stop`/`thegn sandbox ctl stop`) or a failed create leaves it in `created` state, `container_status` returns `(false, false)` because `judge_inspect` requires `RUNNING`. `ensure_noncompose` only removes a stale container inside `if running`, so it proceeds to `run --name <existing>` and every later launch fails with a generic "could not start podman container" / name-in-use error until the user manually removes the container. Suggested fix: when `running` is false, probe presence with `container_inspect_presence`; if present, verify the worktree owner label (refusing foreign/legacy/unknown as the running branch does), then remove it best-effort before create or start it after revalidating mounts.

### Container footprint double-counts stores behind the podman-docker shim
- Severity: medium
- `crates/thegn-core/src/sandbox.rs:3748`
- `container_footprint` loops Podman, PodmanRootful and Docker without `docker_resolves_to_podman` deduplication. On hosts where `docker` resolves to the podman shim (common on NixOS), both backends report `Present` and the same `ps -a`, images, volumes and `system df` are added twice, inflating container counts and disk totals. Suggested fix: detect the shim via `docker_resolves_to_podman()` (as `running_containers_with` does) and skip the Docker pass when it resolves to podman, or reuse a single deduplicated listing.

### Remote control-plane probes use the local 5s timeout instead of REMOTE_PROBE_TIMEOUT
- Severity: medium
- `crates/thegn-core/src/sandbox.rs:4312`, `4143`, `4443`, `4460`, `7704` (and `container_inspect_presence`)
- `REMOTE_PROBE_TIMEOUT` is documented as the ceiling for probes over a remote transport (local timeout plus connection setup), but `remove_container`, `container_owner`, remote `container_status_for_create` inspect/image probes, `container_inspect_presence` and `stats` all pass `PROBE_TIMEOUT` (5s) even when `spec.placement` is SSH/K8s/provider. A slow SSH connection over 5s makes a healthy remote container read as missing/stale, leading to refused launches or repeated create attempts that then hit name-in-use. Suggested fix: derive the control timeout from `spec.placement.is_local()` (10s remote) for every `output_control_owned`/`run_control_owned` call.

### `local_uid_gid` uses unbounded `id` subprocesses and fails open to root
- Severity: low
- `crates/thegn-core/src/sandbox.rs:7671`
- `local_uid_gid` runs `id -u` and `id -g` with unbounded `Command::output()` and ignores their exit status; if `id` is missing from PATH, fails, or hangs, PodmanRootful/Docker create silently omits `--user uid:gid` and the container runs as its image default (root), leaving root-owned files in the host bind-mounted worktree. Suggested fix: read `geteuid`/`getegid` via `nix::unistd` on Unix (already used in this file) and fail closed/warn if no uid/gid can be determined instead of silently dropping `--user`.

### HostnamePolicy remediation names the wrong user action
- Severity: low
- `crates/thegn-core/src/sandbox.rs:852`
- `RefusalClass::HostnamePolicy.remediation` says "remove the hostname override, or choose a profile that allows it", but this refusal is raised for active `network_allow`/`network_block` lists on a backend/provider that cannot enforce them (the hostname override is a VPN setting). Suggested fix: say to remove the hostname allow/block lists, set `network = "none"`, or use a provider with an egress policy API.

## Checked

Read the full module and its tests, docs (`docs/help/sandbox*.md`), and `openspec/specs/sandbox/spec.md`; checked backend/name/digest tables, mount resolution and launch admission, bwrap/systemd/OCI argv construction and masks, secret env carrier splitting/file/cleanup/sweep logic, container status/owner/reuse/drift checks, orphan GC/prune ownership filters, VPN spec/hostname bounds, stats/list parsers and permission ratchets; also found the stdin payload redaction split/overlap defect but left it untouched because sibling lane `tg/hunt2-sec-core-87` (`71dc4b7444`) already fixes it in this repo.

## Uncertainties

- No `cargo`, `just`, `nix`, `rustc` or tests were run per instructions. Compile checks by reading: the new `systemd_unit_path`/`env_file_key_safe` helpers are module-private and called only from existing module sites; `str::starts_with(['#', ';'])` / `Path::as_path` patterns match existing uses in the repo; the new tests use existing `EnvGuard`, `backend_enter_argv_guarded`, `write_secret_env_file_as`, `EnvFileSyntax` and `bwrap_bind_dest` signatures.
- The env-file key check is intentionally stricter than the old code for unusual names containing whitespace or leading `#`/`;`; those cannot be represented safely as record keys in either env-file syntax and are now omitted with the keys-only warning.
- Ran the lint ratchet script; no new `ERROR` names any file changed here (the worktree already reports pre-existing stale ratchet entries and unrelated ignored-result/db-open violations in untouched files).
