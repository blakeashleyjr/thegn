Verdict: partial

Nothing was compiled or tested (no cargo/just allowed). The change is complete in intent but unverified.

## Per-file changes

- Deleted: `crates/thegn-svc/src/control/grpc.rs`, `crates/thegn-svc/proto/.../control.proto`, `crates/thegn-svc/build.rs`, `docs/api/grpc.md`.
- `crates/thegn-proto/src/capability.rs`: removed `Surface::Grpc`; bits renumbered Http=1, Cli=2, Mcp=4, Plugin=8; `ALL`/`OPERATOR`/`STREAMING` recomputed; grpc rows removed from `SURFACE_GAPS` and `GAP_DISPOSITIONS`; tests updated.
- `crates/thegn-host/src/cmd/api.rs`: dropped the gRPC ledger (coverage column) and doc mention. `COVERAGE_SCHEMA_VERSION` not bumped.
- `crates/thegn-host/src/daemon/mod.rs`: removed `GrpcControl` and tonic `Routes` merges; listening banner no longer says gRPC; tests rewritten, with a `#[cfg(unix)]` `legacy_grpc_fallback` helper emulating the old tonic fallback.
- `crates/thegn-svc/src/control/{http,mod,routes,auth,stream_guard,open_fields}.rs`: removed the grpc module, the grpc content-type branch in `normalize_http_rejection`, and comments.
- `crates/thegn-svc/src/control/tests.rs`: removed about 45 gRPC tests and helpers; added `route_to_host_token_is_refused_on_session_verbs` (HTTP twin).
- `crates/thegn-core/src/config_daemon.rs`: removed `ServeTransportPolicy::grpc_scheme()`.
- `crates/thegn-host/src/cmd/doctor.rs`: removed the `"grpc"` JSON key and its asserts.
- `crates/thegn-host/src/main.rs`: doc text.
- `crates/thegn-host/tests/serve_iroh_relay_process.rs`: removed `grpc_me`, `assert_grpc_refused` and `stolen_device_bearer_is_refused_on_grpc`; `bound_peer_remains_usable_over_iroh_http` now uses HTTP over Iroh.
- `crates/thegn-host/tests/static_commands_process.rs`: coverage expects 4 surfaces.
- Manifests: `thegn-svc` and `thegn-host` Cargo.toml (no tonic/prost/feature), root `Cargo.toml` (tonic* removed; `prost`/`protox` kept for thegn-cas and thegn-guest-proto), `justfile` (check-features).
- Ratchets: `surface-gaps`, `control-locality`, `ignored-result`, `network-dependency`; `docs/api/surface-gaps.md`; `THIRD_PARTY_NOTICES.md`; `test/mutating-verbs.tsv`; `config/config.toml.example`.
- Docs: `docs/help/{cli,daemon-and-sessions,merge-queue,device-pairing-security}.md`, `docs/cli.md`, `docs/extending/{control-api,capability}.md`, `DEVELOPMENT.md`, `CONTRIBUTING.md`.
- OpenSpec: `control-plane/spec.md` (gRPC coverage requirement replaced by "The gRPC transport is retired"; other wording de-gRPC'd) and `capability-catalog/spec.md`.

## Tests added and what they prove

- `route_to_host_token_is_refused_on_session_verbs` (`tests.rs`): a route-to-host token on `/v1/sessions/s1/split` gets 403 with no API calls.
- `bound_peer_remains_usable_over_iroh_http` (renamed, relay test): a bound Iroh peer still gets 200 on `/v1/me` and `/v1/sessions`.
- Existing capability tests were adjusted. `static_commands_process` asserts four surfaces.

## Unsure it compiles or is correct

- `Cargo.lock` is not regenerated: tonic and its transitive crates must drop out. I did not edit it.
- `test/dup-crates-ratchet.txt` likely needs `just ratchet-update`. The prettyplease and itertools entries were tied to `tonic-prost-build`.
- `test/network-dependency-ratchet.txt`: other tonic-only transitive deps may remain listed.
- The lint-ratchet one-liner was NOT run (it needs awk and `/tmp` writes, which were blocked). Run it.
- `daemon/mod.rs`: closure types in `with_browser_bundle` and the `legacy_grpc_fallback` handler types are unchecked. Possible unused-import or dead-code warnings after the removals (clippy `-D warnings`).
- `tests.rs`: leftover helpers may now be dead code. I checked usage by `rg` only.
- `docs/help/device-pairing-security.md`: proof markers cite `device_token_from_tcp_is_401` and two sibling tests, which exist.
- `Surface` bit values changed. Anything persisting or snapshotting raw bits would break; I found none.
- Doctor JSON lost its `grpc` key. Consumers of that key would break; I found none in the repo.

## Deliberately not done

- `COVERAGE_SCHEMA_VERSION` was not bumped.
- The legacy-daemon tolerance in `daemon/client.rs::classify_scope_reply` is kept on purpose, so newer clients still handle older tonic-fallback daemons.
- Remaining "gRPC" wording is comment-only in:
  - `capability.rs`
  - `control_wire.rs` (including the test name `grpc_style_filter_validation_...`)
  - `control.rs`
  - `control_audit.rs`
  - `lead_confine.rs`
  - `ipc.rs`
  - `control/mod.rs`
  - `daemon/health.rs`
- Other openspec specs (terminal-search, model-proxy, container-management, pr-queue and others) and the historical docs (ARCHITECTURE, PORTFOLIO, remote-access-audit, runtime-workers, provider-beam, adr) still mention gRPC.
- No openspec change delta or delivery index entry was added.
- `CHANGELOG.md`, `Cargo.lock` and version numbers were untouched, per the brief.

Skipped or unchecked: all builds, tests and ratchets, plus the comment and other-spec sweep listed above.
