Verdict: partial

Fix pass for THE-3967. Nothing was built or run; the ratchet script and cargo gates were not run (the compound shell command was refused in this session).

## Changes by review item

1. `crates/thegn-svc/tests/control_schema.rs`: removed the two `include_str!` proto assertions; HTTP/schema assertions and test names kept.
2. `docs/superpowers/specs/control-api.md`: removed `grpc` from every Routes-table Surfaces cell (hand edit; column padding is now ragged, but `generated_routes_table_matches_the_committed_doc` normalizes cells). Rewrote the transport bullet, transport-mode table, revocation, pending-approval, event-filter, attach, bounds, git-commit and idempotency prose. `control-transport-security.md` and `docs/ARCHITECTURE.md` lost their gRPC/`grpcs`/`GRPC_CAPS` wording. **Still needed at the gate:** regenerate with `THEGN_UPDATE_SNAPSHOTS=1 cargo test -p thegn-svc control::route_docs` to confirm the table is byte-exact.
3. prost: `openspec/specs/control-plane/spec.md` now states that CAS's own `prost` use is outside this retirement and needs a separate owner-approved change. **Open:** the original criterion "host builds without tonic and prost" is not met (thegn-cas requires prost). The owner must explicitly accept this correction; I did not change CAS.
4. control-plane spec: wait now requires an explicit `condition.kind` (missing/empty/unknown rejected); split `dir` defaults to `right` only when omitted, empty/unknown rejected. No code change.
5. Reconciled `platform-portability` (dropped `control-grpc`; the rot scenario now names `profiling`), `terminal-search`, `container-management`, `model-proxy`, `issue-tracking`, `pr-queue` and `openspec/config.yaml`.
6. `crates/thegn-host/src/cmd/api.rs`: `COVERAGE_SCHEMA_VERSION` 1 -> 2. `static_commands_process.rs` now asserts `schema_version == 2` next to the existing four-surface-name check.
7. `crates/thegn-host/src/daemon/mod.rs`: new test `retired_grpc_service_is_refused_on_unix_and_tcp_listeners` sends a raw `application/grpc` POST with an empty frame to `/thegn.control.v1.Control/Me` over a Unix and a TCP `axum::serve`, with and without the browser bundle, via `with_browser_bundle` + `normalize_assembled_router`. It asserts an HTTP/1.1 4xx and no `grpc-status` or `application/grpc` content type. The legacy-daemon fallback simulation is kept. The Iroh test is unchanged.
8. **Outstanding (coordinator):** regenerate `Cargo.lock`, reconcile `test/network-dependency-ratchet.txt`, regenerate `THIRD_PARTY_NOTICES.md`, check the duplicate-crate baseline (`prettyplease`, `itertools`).
9. **Outstanding (fold):** no OpenSpec change directory, `delivery/index.json` or `delivery/issues.json` entry for THE-3967 was created; the unverified gates above should be recorded there.
10. Nits: `docs/extending/capability.md` now says four per-surface tests. Not done: stale "gRPC projection queued" comments in `crates/thegn-proto/src/capability.rs` and gRPC mentions in `control.rs`/`control_wire.rs` (comment-only).

## Compile uncertainty

- `daemon/mod.rs` new test: assumes `tokio` has `io-util`, `net` (other tests in the crate use both) and that `IpcListener`/`IpcConnectInfo` are used as in the neighbouring test. One line exceeds 100 columns; run rustfmt. POST to the bundle's `ServeDir` is assumed to return a 4xx (likely 405); if it returns something else the assertion text needs adjusting.
- The routes table was hand-edited, not generated.
