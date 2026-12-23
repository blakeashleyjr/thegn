Verdict: partial

Nothing was built or run. Two shell commands were refused by the sandbox, so
the primary must do these:
- the lint ratchet command from the brief (it was never run, so no `ERROR`
  check was done);
- `chmod +x test/check-android-test.sh` (the justfile runs it via `bash`, so
  the exec bit is cosmetic).

## Changes
- `Cargo.toml`: workspace `tokio-tungstenite` now has only `handshake`. The
  comment is rewritten.
- `crates/thegn-svc/Cargo.toml`: adds `connect` and `rustls-tls-webpki-roots`
  on the dependency, so svc behaviour is unchanged.
- `crates/thegn-client/Cargo.toml`: comment saying the dependency is TLS-free.
- `flake.nix`: `aarch64-linux-android` added to the default toolchain targets,
  and the `mobileRustToolchain` comment updated.
- `justfile`:
  - new `check-android` and `check-android-test` recipes;
  - `check-cross` calls `just check-android` and its header comment is updated;
  - `lint` depends on `check-android-test`.
- `.github/workflows/ci.yml`: check-cross job gets a "Require Android rust-std"
  step and a comment update.
- `test/check-android-test.sh`: new, copied from the wasm test.
- `docs/just-recipes.md`: `check-cross` row updated, `check-android` row added,
  stale "(list empty until A2a)" removed.
- `openspec/changes/add-native-client/tasks.md`: A8 line rewritten and ticked.

## Tests
- `test/check-android-test.sh`: outside `nix develop`, `just check-android`
  exits 0, prints the SKIP, and never runs rustc.
- Not added: the optional `client_websocket_is_tls_free` Rust test.

## Unsure / not verified
- Whether `handshake` alone covers `native.rs`. It uses only
  `client_async_with_config`, `WebSocketStream` and the `tungstenite` re-export.
  If the check fails, add `"connect"` to the client's features.
- `Cargo.lock` should not change, because svc still enables rustls. If it does,
  the primary commits it.
- Other users of the workspace dependency: only svc and client declare it.
- The negative probe (`std::os::linux` use) and the `cargo tree` check were not
  run. The issue's "unix-only API" probe is wrong as written, because Android
  is `target_family = "unix"`. Use `std::os::linux`.
- I did not write the `just agent-context` handoff note.
- I did not run `openspec-validate` or `delivery_state.py validate`. No new
  change directory was added.

## Choice on TLS
TLS-free thegn-client WebSocket (no ring), so no NDK is wired. The arm64 Linux
VM has no NDK host build anyway.
