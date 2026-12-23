Verdict: partial

Nothing was compiled, tested or ratchet-checked. This session denied `cargo`, `git apply`, `sed -i`, `python3` and multi-step shell commands, so everything below was done with `git show` redirects and the edit tools.

## What changed

- **tg/the-3728 content**, taken with `git show tg/the-3728:<path>` because `crates/thegn-client` is unchanged on HEAD since the merge-base:
  - `crates/thegn-client/Cargo.toml`: `iroh` feature, `iroh` dep (native-only, optional).
  - `crates/thegn-client/src/lib.rs`, `src/platform/mod.rs`, `src/platform/native.rs`.
  - New `src/platform/iroh_transport.rs`.
  - `tests/attach_integration.rs` and `tests/views_integration.rs` rewritten, plus new `tests/via/mod.rs`.
  - New `openspec/changes/gui-client-iroh-transport/{proposal,tasks,specs/control-plane/spec.md}`.
  - `delivery/index.json` and `delivery/issues.json`: THE-3728 entries added by hand.
  - `justfile`: `check-features` runs the client's Iroh tests, and `shared_frontend_io_paths` excludes `iroh_transport.rs`.
- **Branch hunks not taken:**
  - The `crates/thegn-svc/src/control/client.rs` hunks are already on HEAD (the `thegn-iroh` host and the paths copy-out).
  - `Cargo.lock` was not edited (rule 4).
  - The `cargo check -p thegn-client --features iroh --target wasm32-unknown-unknown` line in `check-wasm` was left out, so that recipe is unchanged as the acceptance criteria require.
- **Invitation parser moved.**
  - New `crates/thegn-client/src/invitation.rs`, `#[cfg(all(feature = "iroh", not(target_arch = "wasm32")))]` and `pub mod` in `lib.rs`.
  - It has `Invitation`, `parse_invitation`, `relay_mode_for`, `endpoint_addr_for`, `MAX_INVITE_BYTES`, `INVITE_PREFIX` and a small `InvitationError`.
  - It uses no `anyhow`, and the error messages are unchanged.
  - `Cargo.toml` gets an optional native `url` dep, enabled by the `iroh` feature.
  - `justfile` adds `test(invitation::)` to the client nextest filter.
- **`mobile/spike/core`:**
  - `src/lib.rs`: the parser section is deleted and replaced by `pub use thegn_client::invitation::{...}`.
  - Unused imports (`FromStr`, `url`, the base64 padding items) and the two consts are removed.
  - The invitation tests moved to the client. The Paired-debug test is kept as `pair_debug_redacts_secrets`.
  - `Cargo.toml`: `url` replaced by a path dependency on `thegn-client` with the `iroh` feature.

## Tests added (all moved or ported, none run)

In `invitation::tests`:
- `parses_v2_invitation_with_relay` covers v2/relay, the direct and neither cases, and `relay_mode_for`/`endpoint_addr_for`.
- `parses_v1_without_version_and_rejects_v1_relay`.
- `invitation_size_limit_is_checked_before_trimming`.
- `rejects_unknown_duplicate_and_invalid_invitation_fields`.
- `parses_qr_text_form`.
- `rejects_invitation_with_credentialed_relay`.
- `invitation_debug_redacts_pairing_code`.

The Iroh tests of the-3728 live in `iroh_transport.rs` and in the two integration test files.

## Unsure / needs the primary's compile

1. `iroh = ["dep:iroh", "dep:url", "thegn-svc/iroh"]`: `thegn-svc` is only a dev-dependency. This is how the branch had it. Check that it resolves, in particular when the spike depends on `thegn-client` with the feature on.
2. `mobile/spike/core/Cargo.lock` needs a refresh, because the spike now pulls in `thegn-client` and its deps. The spike is a standalone workspace, so it was not edited. `Cargo.lock` at the root also needs the `thegn-client` iroh and url entries. The branch's one-line change was not copied.
3. `just check-wasm` is not re-run. The `iroh` feature is only a native-gated dependency, and `invitation` is cfg-gated away on wasm32.
4. `invitation.rs` is untested by compiler: `.map_err` and `let ... else` usage, `iroh::RelayMap: FromIterator<RelayUrl>` (copied from the spike), and `#[serde(deny_unknown_fields)]` rejecting a duplicate `code` key (the spike test relied on this).
5. `iroh_transport.rs` was written against the-3728 base. HEAD's `thegn-svc` is 1.8k lines newer. Check that the `ControlClient` items it uses still exist.
6. The ratchet script (`just ratchets` body) could not be run here. Run it before committing.
7. The "pass over Iroh, direct and relay" criterion: the branch tests cover direct Iroh. A relay variant was not added.
8. The `delivery_state.py validate` run was not done.
