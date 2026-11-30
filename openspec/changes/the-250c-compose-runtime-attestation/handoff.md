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
launches do not apply these controls. `compose_cannot_enforce` now refuses a
Compose launch when either resolved value is set, and
`compose_refusal_tracks_unenforced_policy_and_requested_features` covers both
fields. The OpenSpec requirement now names them explicitly.

Source: `crates/thegn-core/src/sandbox.rs` and
`crates/thegn-core/src/sandbox_tests.rs`, based on `7e91e4a26d`.
`rustfmt --edition 2024` and `git diff --check` passed. Mac bridge clippy and
targeted nextest were attempted, but could not ship the worktree: SSH rejected
`/home/blake/.ssh/config` permissions and could not read the configured remote
repository. No local build was run. These compile/test gates remain open.
