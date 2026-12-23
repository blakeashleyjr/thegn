Verdict: implementation-ready (fix pass; nothing was compiled or run)

## Changes

- `gui/Cargo.lock`: hand-edited to match the TLS-free `tokio-tungstenite` (`handshake` only). Removed the `rustls`, `rustls-pki-types`, `tokio-rustls`, `webpki-roots` edges from `tokio-tungstenite` and `tungstenite`, then the packages nothing else reaches: `ring`, `rustls`, `rustls-pki-types`, `rustls-webpki`, `tokio-rustls`, `webpki-roots` (0.26.11 and 1.0.12), `untrusted`, `subtle`, `getrandom 0.2.17`. I grepped that `cc`, `once_cell`, `zeroize`, `wasi` and `windows-sys 0.52.0` still have other dependents.
- `justfile`: `check-android` no longer keys on `IN_NIX_SHELL`. It skips loudly when cargo or rustc is not on PATH, or when the target's rust-std is missing, and otherwise runs the exact three-package `cargo check`. Fixed the "both legs" comment and the test recipe comment.
- `test/check-android-test.sh`: rewritten with stub `rustc` and `cargo`. Cases: no cargo/rustc (SKIP, exit 0), rustc present with the target missing (SKIP, cargo never called), target present (exact cargo argv), failing cargo (recipe fails).
- `crates/thegn-core/tests/crate_boundaries.rs`: new `android_crates_never_reach_core_svc_host`. It walks `members()` transitively from proto, term and client. `members()` reads every target table, so this is a superset of the Android normal graph, and it fails on any path to `thegn-core`, `thegn-svc` or `thegn-host`.
- `openspec/changes/add-native-client/specs/architecture-gates/spec.md`: the requirement now covers the Android check and the graph exclusion.
- `docs/just-recipes.md`: aligned the table by hand. I read each row's width with `wc -L`, so rows 93-95 match their neighbours. I restored the 143-char Purpose width with a `(PORTABLE_CRATES list)` mention on `check-wasm` and added the missing `;` there. I could not run prettier.

## Unsure / unverified

- I could not run `test/check-android-test.sh`, the ratchet script, prettier or any cargo command, because the shell required approval. Run `bash test/check-android-test.sh` and the ratchets.
- The `gui/Cargo.lock` edit is by hand. `cargo metadata --locked` in `gui/` should confirm that no rewrite is needed.
- `crate_boundaries.rs`: `stack` is `Vec<&str>` and `stack.push(dep)` takes `&String`, relying on deref coercion. This should compile.
- The test script's `rustc` stub only answers `--print sysroot`. `just` is assumed to need only `bash` on PATH.
- The Linux VM or CI receipt, the target-filtered `cargo tree`, and the negative compile probe are still for the primary.
