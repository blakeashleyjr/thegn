Verdict: implementation-ready (nothing compiled or run; the lint ratchets could not be run in this sandbox, see below)

## Changes (fix pass)

1. `crates/thegn-client/tests/via/mod.rs`: rewritten. The service module is now imported as `svc_iroh` and the external crate is always `::iroh`, so `SecretKey::from_bytes` resolves.
2. `crates/thegn-client/src/platform/iroh_transport.rs`: dropped `AsyncReadExt as _` from the timed-out WebSocket test.
3. Relay-backed variant:
   - `Cargo.toml`: new test-only feature `iroh-test-relay = ["iroh", "iroh/test-utils"]`.
   - `iroh_transport.rs`: under that feature only, `IrohTransport::trust_test_relay()` and a `trust_test_relay` field make `bind` use `CaTlsConfig::insecure_skip_verify()`. Production TLS is untouched.
   - `tests/via/mod.rs`: new `Via::IrohRelay`. It starts `iroh::test_utils::run_relay_server`, binds the host endpoint on that relay with the same test-only TLS skip, and gives the client a relay-only address (it asserts there are no IP addresses). `Served::relay_accepts()` reads the relay's accept counter. `over_each_transport!` also generates `over_iroh_relay::*`, so every attach and views test runs over it.
   - `tests/attach_integration.rs`: new test `requests_reach_the_daemon_and_use_the_relay_when_one_is_configured`. It asserts the relay accepted connections (and `None` for unix).
   - `justfile`: the client nextest line now uses `--features iroh-test-relay`, and a client clippy line with that feature was added (nit).
4. `crates/thegn-client/src/invitation.rs`: `thegn-invite:` followed by `{` is parsed as compact JSON. Otherwise the text is base64url, as before. The base64 decode moved into `decode_base64url`.
5. `rejects_invitation_with_credentialed_relay` now sets `"v": 2`.
6. Errors no longer carry serde text or address text. JSON errors report only the category, line and column, and bad socket addresses report only the index.
7. Restored the spike tests' assertions: the QR text size limit at 4 KiB and over, the null/mistyped field cases, and base64url that decodes to non-JSON.
8. Bookkeeping:
   - `openspec/changes/gui-client-iroh-transport/{proposal.md,tasks.md}` now mention THE-3970, the parser, and the open relay verification task.
   - `delivery/index.json` has THE-3970 as an owner and a corrected summary.
   - `delivery/issues.json` has a THE-3970 entry, appended last so numeric order holds.
   - The nit in `test/shared-frontend-io-ratchet.txt` now names both platform transports.

## Tests added

- `parses_current_host_qr_text_with_compact_json`: prefixed compact v2 JSON, with a relay, equals plain JSON and the legacy base64url form.
- `errors_never_expose_secrets_from_malformed_input`: neither Display nor Debug leaks secrets for a wrong-typed relay field, a malformed address, or an unknown field. The address error reports its index.
- The three restored tests carry the QR-limit, typed-field and non-JSON assertions.
- `requests_reach_the_daemon_and_use_the_relay_when_one_is_configured` (see above).

## Unsure

- `via/mod.rs`: `relay_server.metrics().server.accepts.get()` is copied from the svc tests at `tests.rs:7460`. I assumed the counter returns `u64`. I could not read the iroh source here (cargo registry reads are blocked).
- `via/mod.rs`: `ca_tls_config`, `CaTlsConfig::insecure_skip_verify`, `RelayMap: FromIterator<RelayUrl>` and `test_utils::run_relay_server` are used as the svc crate uses them. The client's feature `iroh-test-relay` enables `iroh/test-utils`.
- The relay accept counter proves both endpoints connected to the relay. The relay-only dial address (asserted to carry no IPs) proves the first connection can only go through it. After that, Iroh could hole-punch to a direct path.
- `put_pairing` is called without importing `ControlStore`, as the old fixture did (it is a `dyn` store).
- I could not run the lint ratchets script (the sandbox blocked the command). Run it centrally.
- Not done: refreshing the two stale lockfiles. The `Cargo.lock` / `mobile/spike/core/Cargo.lock` rule means the primary does that.
