# THE-250C follow-up handoff

## Decision

The base branch already refuses Compose launches when the resolved sandbox spec requests hardening Compose cannot apply, pins the inspected effective config for launch, stamps policy labels, recreates stale-policy projects, and inspects runtime containers for protected host access. This slice tightens runtime attestation: the engine inspect response must map one-to-one to every container ID in the Compose project listing. Missing, extra, ambiguous, or mismatched IDs now downgrade the reported isolation to host-process.

Review of source commit `17292b360a` found that ID matching also accepted an inspected ID that was a prefix of the listed ID. That direction cannot establish identity. Matching now accepts only an exact ID or a listed ID that is a prefix of the inspected ID, as expected when the project listing abbreviates engine IDs.

## Evidence and checks

- Runtime ID matching and fail-closed tests: `crates/thegn-core/src/sandbox_compose.rs`, `runtime_attestation_fails_closed_for_missing_or_malformed_inspection`.
- OpenSpec requirement updated: `openspec/specs/sandbox/spec.md`.
- `rustfmt --edition 2024 crates/thegn-core/src/sandbox_compose.rs`: passed.
- `git diff --check`: passed.
- Mac bridge `cargo check -p thegn-core`, `cargo clippy -p thegn-core --all-targets -- -D warnings`, and targeted nextest were attempted after review; all failed before starting because SSH could not access the configured repository (`Please make sure you have the correct access rights and the repository exists`). No local build was run.

## Remaining work / open questions

- Add truthful capability tables for each supported engine and Compose variant.
- Confirm on supported Compose engines that inspect IDs are full IDs or unambiguous prefixes of the IDs returned by `compose ps --quiet`.
- Broaden runtime attestation to verify all isolation settings that can be expressed for an allowed lower-trust Compose launch, and exercise stale-project recreation against supported engine variants.
- Remote Compose remains host-process isolation because local inspection cannot attest its runtime.

## THE-250D audit and follow-up

The inherited Compose refusal gate covered per-pane CPU and memory maxima but
missed the per-pane `memory_high` and `memory_swap` controls. OCI Compose
launches do not apply active values for these controls. `compose_cannot_enforce`
now uses the shared limit resolvers, so disabled `off` values do not trigger a
false refusal. `compose_refusal_tracks_unenforced_policy_and_requested_features`
covers active values and the disabled values. The OpenSpec requirement now
names both controls explicitly.

The other requirements in this issue were already present on the base branch:
the launch chokepoint refuses unsupported Compose policy before the Compose
path (`sandbox.rs::launchable_guarded`,
`sandbox_tests.rs::compose_policy_refusal_tracks_unenforced_policy_and_requested_features`);
protected binds and blocked environment are checked before `up`
(`sandbox_compose.rs::effective_compose_binds_refuse_protected_sources_and_accept_worktree_and_named_volume`,
`sandbox_compose.rs::blocked_compose_environment_refuses_before_up`); an
uninspectable local Compose launch reports host-process and runtime ID
attestation fails closed (`sandbox_compose.rs::unverified_compose_is_reported_as_host_process`,
`sandbox_compose.rs::runtime_attestation_fails_closed_for_missing_or_malformed_inspection`);
and sealed reuse checks policy, labels, mounts, and Apple inspection shape
(`sandbox_tests.rs::sealed_container_reuse_requires_exact_mounts_and_a_matching_seal_label`,
`sandbox_tests.rs::sealed_apple_reuse_refuses_a_missing_mounts_array`). The
owner-selected `standard` default, credential passthrough, gitconfig mount,
`nat`, and `on_missing = warn` defaults were not changed.

Source: `crates/thegn-core/src/sandbox.rs` and
`crates/thegn-core/src/sandbox_tests.rs`, based on `7e91e4a26d`.
`rustfmt --edition 2024 --check` and `git diff --check` passed. Mac bridge
`cargo check -p thegn-core`, clippy, and the targeted nextest were each attempted.
All three failed before shipping the worktree: the default SSH run rejected
`~/.ssh/config` permissions; a protected temporary config retry then
failed because the sandbox could not connect its control socket or resolve
the Mac build host. No local build was run. Compile, clippy, and test gates remain open.

## THE-250-S3 lane result

Added capability rows for the Docker, rootless Podman, and rootful Podman
backend modes. They allow the current shared container-ID and runtime-policy
inspection path, while explicitly denying claims that Compose enforces resolved
sandbox hardening. Runtime attestation now routes through the capability table;
unknown backend variants return unverified and therefore open isolation reports
host-process. The new smoke matrix covers the three rows, runtime comparison,
stale-policy recreation, and open-profile isolation reporting.

- Source: `crates/thegn-core/src/sandbox_compose.rs`.
- Requirement: `openspec/specs/sandbox/spec.md`.
- Test added: `compose_variant_smoke_matrix_keeps_unproven_isolation_open`.
- `git diff --check`: passed. The required lint ratchets emitted no `ERROR`
  lines and printed `ratchets-done`.
- No build or test command was run, per the lane restriction. Compile and test
  results remain unverified.
- Open question: the table identifies engine/backend modes, not the version or
  provider behind an external `podman compose` wrapper. CLI variant discovery
  and live Docker/Podman smoke execution remain to be done before claiming
  provider-version-specific inspection compatibility.
