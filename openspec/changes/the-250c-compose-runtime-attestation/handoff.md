# THE-250C follow-up handoff

## Decision

The base branch already refuses Compose launches when the resolved sandbox spec requests hardening Compose cannot apply, pins the inspected effective config for launch, stamps policy labels, recreates stale-policy projects, and inspects runtime containers for protected host access. This slice tightens runtime attestation: the engine inspect response must map one-to-one to every container ID in the Compose project listing. Missing, extra, ambiguous, or mismatched IDs now downgrade the reported isolation to host-process.

## Evidence and checks

- Runtime ID matching and fail-closed tests: `crates/thegn-core/src/sandbox_compose.rs`, `runtime_attestation_fails_closed_for_missing_or_malformed_inspection`.
- OpenSpec requirement updated: `openspec/specs/sandbox/spec.md`.
- `rustfmt --edition 2024 crates/thegn-core/src/sandbox_compose.rs`: passed.
- `git diff --check`: passed.
- Mac bridge `cargo check -p thegn-core`, clippy, and targeted nextest were attempted but did not start. `macrun.sh` could not ship the base commit because SSH rejected `/home/blake/.ssh/config` permissions; bypassing that config could not resolve the configured Mac host. No local build was run.

## Remaining work / open questions

- Add truthful capability tables for each supported engine and Compose variant.
- Confirm on supported Compose engines that inspect IDs are full IDs or unambiguous prefixes of the IDs returned by `compose ps --quiet`.
- Broaden runtime attestation to verify all isolation settings that can be expressed for an allowed lower-trust Compose launch, and exercise stale-project recreation against supported engine variants.
- Remote Compose remains host-process isolation because local inspection cannot attest its runtime.
