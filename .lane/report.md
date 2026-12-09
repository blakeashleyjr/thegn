# DEPS-LATEST build gate report

## Compiler errors

- `crates/thegn-core/src/config_compat.rs` (`E0308`): TOML 1.2's document serializer accepts `toml::ser::Buffer`, not `String`. Serialize through a `Buffer`, then collect the rendered output with `to_string()` and retain the normalized-size check.
- `crates/thegn-core/src/push_inbox.rs` (`E0599`): HMAC 0.13 exposes `new_from_slice` through `KeyInit`. Imported `KeyInit` alongside `Mac` so envelope signing uses the current API.
- `crates/thegn-core/src/sandbox_build.rs` (`E0277`, two sites): SHA-2 0.11 digesters do not implement `io::Write`. Added a bounded, chunked reader helper that calls `Digest::update`, preserving the byte count used by context limits and file-change checks.
- `crates/thegn-core/src/semantic.rs` (`E0616`, two sites): tree-sitter 0.27 makes `QueryMatch.captures` private. Updated the unchanged integration code to call its public `captures()` accessor, as confirmed in `tg/lanes-trial`.

## Other gate output

- Cargo reported the unused workspace dependency `thegn-plugin-sdk`. It is already present on `tg/lanes-trial` and is not used by any workspace manifest, so it is unrelated to this lane's dependency upgrade and was left unchanged.
- The output contained no failing-test panic messages.
- Hook installation/removal messages and the legacy checkout-hook detector did not report source changes or code failures.

## Checks and uncertainty

- Did not run Cargo, Just, Nix, rustc, builds, or tests, as requested.
- `git diff --check` passed before commit.
- The central gate was not rerun after the fixes. No further diagnostics can be ruled out from the supplied output alone.
