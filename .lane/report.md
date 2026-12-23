Verdict: partial

## Changed
- `nix/thegn-web.nix` (new): stdenv derivation running `gui/web/build.sh` (vendored via `importCargoLock` on `gui/Cargo.lock`, `cargoRoot = "gui"`, `WASM_BINDGEN` set to the nix CLI, binaryen for wasm-opt); installs `dist/*` to `$out`.
- `nix/gui-source.nix`: new `withWeb ? false` argument keeps `gui/web` in the filtered source (existing GUI build unchanged).
- `flake.nix`: `thegnWeb` binding (wasm-bindgen from `pkgs.wasm-bindgen-cli_0_2_130 or pkgs.wasm-bindgen-cli`), passed to the server image; `packages.thegn-web` (Linux).
- `nix/thegn-server-image.nix`: takes `thegnWeb`; entrypoint exports `THEGN_SERVE_BROWSER_BUNDLE_DIR` defaulting to it (operator env still wins). No Rust change was needed: the env overlay already exists (`config.rs:6858`).
- `docs/help/native-client.md`: one note about the image.
- `gui/web/tests/serve-smoke.mjs` (new): Playwright load check against a served URL.

## Tests
None runnable. `serve-smoke.mjs` proves only: page loads, title, canvas appears, no `#status.error`, no page errors.

## Unsure (nothing was evaluated or built)
- `flake.nix`: whether nixpkgs has `wasm-bindgen-cli_0_2_130`; otherwise the unpinned `wasm-bindgen-cli` is used and build.sh fails on a version mismatch. A true pin may need `buildWasmBindgenCli` with hashes, which I cannot compute here.
- `nix/thegn-web.nix`: `cargoSetupHook` with `cargoRoot = "gui"` and a build run from `gui/`; `rustToolchain` (default profile) as the cargo/rustc supplier; offline build of the `cdylib` with the vendored deps; `build.sh` writing `gui/web/dist` inside the unpacked source.
- The lint ratchets script was not run (the sandbox refused the compound command). Run it.

## Not done
- Acceptance "smoke test runs in CI": no CI workflow wiring, and no pair/attach/type/reconnect scenario (needs a live daemon). tasks.md 7.1 and 7.3 are NOT ticked (no evidence available).
- Pairing from the `/pair` link and `https://<server>/` loading are unverified.
