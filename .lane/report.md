Verdict: partial

Fix pass for the reviewer's five items. Nothing was built, run or linted (no cargo/nix/node here; the ratchet script was refused by the sandbox, so run it).

## Changed (this pass)
- `crates/thegn-svc/src/control/http.rs`: the `/pair` page, unless the fragment has `manual=1`, does `HEAD /`; on a 200 `text/html` it `location.replace("/#pair=<code>")` (same origin, fragment only, code unspent). No bundle, a non-HTML reply or a fetch error leaves the manual token page. Test `pair_page_is_self_contained_and_unauthenticated` (tests.rs) also asserts the forwarding script.
- `crates/thegn-host/src/daemon/mod.rs`: `configured_browser_bundle_dir(configured, packaged)`. Precedence: configured value (config file, overridden by `THEGN_SERVE_BROWSER_BUNDLE_DIR`) > `off` disables > empty falls back to `THEGN_SERVE_PACKAGED_BROWSER_BUNDLE_DIR`. Invalid configured or packaged paths still refuse startup. New unit test `browser_bundle_selection_prefers_config_and_honours_off` covers default, no-fallback, configured override, `off`, and invalid paths.
- `nix/thegn-server-image.nix`: entrypoint exports only `THEGN_SERVE_PACKAGED_BROWSER_BUNDLE_DIR` (no longer the overriding env var). `--no-pair-url` unchanged.
- `crates/thegn-core/src/config_daemon.rs`, `config/config.toml.example`, `docs/help/native-client.md`, `openspec/specs/control-plane/spec.md`: document the fallback, `off`, precedence, and the `/pair` forwarding (two new scenarios + the bundle requirement).
- `gui/web/tests/serve-smoke.mjs` (rewritten) + `test/web-client-smoke.sh` (new): disposable daemon started with only the packaged-bundle env (no `browser_bundle_dir`), one session that appends typed lines to a file, a read+write link from `thegn pair new`. The script loads that `/pair` link through a forwarding proxy and asserts: forward into the client, code leaves the address bar, `/v1/pair` 200, GPU-ready (`#status.hidden`, no `#status.error`), authenticated `/v1/sessions` 200, attach websocket with frames, typed text appears in the session file, all connections cut, new attach websocket with frames, typed text after reconnect. Errors redact `tg?1_` tokens; no URL is printed.
- `.github/workflows/ci.yml`: new `web-client-smoke` job (non-PR): `nix build .#thegn-web` and `.#thegn-nobridge`, `npm install` playwright@1.54.2 into `gui/web/tests`, install Chromium, run `bash test/web-client-smoke.sh`, upload screenshots.
- `flake.nix`: `wasm-bindgen-cli_0_2_130` selected directly; stale comment fixed.

## Unsure / unverified
- Whether headless Chromium gets a usable GPU with the swiftshader flags; if `GfxReady` fails the smoke fails at `#status.hidden`.
- That a click on the canvas then typing reaches the single session (no DOM to inspect; depends on the GUI focusing the only session).
- That the client reconnects on its own after a cut and opens a new `/attach` websocket that streams frames (assumed from the 7.2a reconnect/resnapshot work).
- `test/web-client-smoke.sh` could not be `chmod +x`'d here (CI calls it via `bash`; the primary should set the bit). `thegn pair new` output format assumed to contain the `http://host:port/pair#t=tgp1_…` link (matches `PairingUrl::web_form`).
- The smoke uses `.#thegn-nobridge` plus the packaged-bundle env, not the OCI image itself, and plain HTTP (no TLS reverse-proxy fixture).
- New env var `THEGN_SERVE_PACKAGED_BROWSER_BUNDLE_DIR` is read directly with `std::env::var` like neighbouring daemon code; a ratchet may want it listed.

## Not done
- tasks.md 7.1 and 7.3 stay unticked: ticking needs real passing runs (existing 7.1 coverage retained: `cli_serve_tcp_pairs_and_requires_a_token`, `cli_serve_refuses_an_invalid_configured_browser_bundle_before_listening`, `assembled_router_normalizes_fallback_and_serves_browser_assets`, `env_overlay_covers_every_knob`). Record the CI run and tick them after the primary's gates pass.
- TLS same-origin fixture.
