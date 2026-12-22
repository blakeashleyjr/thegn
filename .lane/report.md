Verdict: done

## Fixed

- `crates/thegn-core/src/i18n_locale.rs` — `parse_or_default` recognized `C`/`POSIX` (including `C.UTF-8`) as the portable default only for `LC_ALL` and `LANG`, so `LC_MESSAGES=C` or `LC_MESSAGES=C.UTF-8` fell into BCP-47 parsing and emitted a spurious invalid-language diagnostic while reporting `Source::Default`; now `LocaleSource::LcMessages` is included too, covering `POSIX.UTF-8` as well. Test: `i18n_locale::tests::posix_c_locale_is_the_default_without_a_diagnostic` (extended with the `LC_MESSAGES` case). Spec: `openspec/changes/extend-localization-surfaces/specs/localization/spec.md` now names `LC_MESSAGES` in the portable-default scenario.
- `crates/thegn-core/src/identity.rs` — `set_active`/`clear_active` accepted `Bind::Workspace` with `None` or an empty slug and wrote to `identity:ws:`; now a shared `bind_scope` rejects that with an error, matching `bundle::set_active`/`clear_active`. The read side is completed too: both `active_name` and `bound_in_order_checked` ignore the workspace scope for a missing or empty slug, so a pre-existing `identity:ws:` row cannot be applied to a slug-less lookup. Test: `identity::tests::workspace_bind_without_a_slug_is_an_error` (extended to seed the legacy row and assert both readers ignore it). Spec: `openspec/specs/identities/spec.md` now records the workspace slug requirement and the ignored unscoped row.
- `crates/thegn-core/src/host_probe.rs` — `parse_headroom`'s optional `LOAD1_MILLI` and `CONTAINERS` counters parsed through `u64`; a valid decimal larger than `u64::MAX` failed parsing and silently became `0` (and `load1_available=false`), making a huge load/container count look like an idle/empty host instead of saturating at `u32::MAX`. The overflow guard now accepts one optional leading `+`, consistent with Rust's unsigned-integer syntax, while malformed values stay unavailable. Test: `host_probe::tests::out_of_range_counts_do_not_wrap` (extended with `2^64` values, leading-plus overflow, and malformed values).
- `crates/thegn-core/src/image.rs` — the earlier delivery-family matcher was reverted after review: `select_delivery` again matches preferences by exact `strategy.cap()` and the added family test was removed, preserving explicit preference order such as `["ssh-stream", "registry", "rsync"]` meaning stream, registry, then rsync.

## Findings

### Malformed `manifests` field is silently treated as a plain manifest
Severity: low
File: `crates/thegn-core/src/image.rs:174`
How it goes wrong: `parse_manifest_index` calls `v.get("manifests").and_then(|m| m.as_array())`; when the key is present with a non-array value (for example `{"manifests": null}` or `{"manifests": {}}` from a corrupt/proxy response), `None` is indistinguishable from a plain single manifest and the document's own digest is pinned as the per-arch digest under `fallback_arch` instead of failing.
Suggested fix: match on `v.get("manifests")` directly: absent ⇒ plain-manifest fallback, present ⇒ require `as_array()` or return an error.

### `host_key_opts_str` does not quote or reject values for its string consumers
Severity: low
File: `crates/thegn-core/src/hostkey.rs:149`
How it goes wrong: it joins argv tokens with spaces for values passed as a single env var / git config string. There are two production consumers: the sandbox bootstrap `core.sshCommand` (`crates/thegn-core/src/envplan.rs`, `SandboxBootstrap` with an empty context) and `push_home_closure_p2p` at `crates/thegn-host/src/agent.rs:6114`, which uses `LoopbackTunneled` with an empty `HostKeyContext` for `NIX_SSHOPTS`. A future `HostKeyContext` value containing whitespace, shell metacharacters, or ` -o ...` would be re-tokenized or interpreted by a shell; shell quoting alone is insufficient for the `NIX_SSHOPTS` consumer because `agent.rs:6054` documents older Nix versions splitting on whitespace, and `nix_sshopts_refuses_paths_nix_would_split` at `agent.rs:5974` covers that behavior. Today both callers pass empty contexts, so this is latent.
Suggested fix: make validation/rendering consumer-appropriate — reject values that cannot survive Nix's whitespace splitter for `NIX_SSHOPTS` (and reject shell hazards, or shell-quote per token, for `core.sshCommand`) rather than relying on a space join.

### `sanitize_text` capacity math can overflow for a large `max_chars`
Severity: low
File: `crates/thegn-core/src/inbox.rs:91`
How it goes wrong: `String::with_capacity(s.len().min(max_chars * 4))` multiplies before clamping; a public caller passing `max_chars = usize::MAX` (even with a one-byte input) panics on multiply overflow in debug builds. Current in-tree callers pass small constants.
Suggested fix: use `max_chars.saturating_mul(4)`.

### `account::set_active` also stores phantom workspace bindings
Severity: low
File: `crates/thegn-core/src/account.rs:1702`
How it goes wrong: same bug just fixed in `identity`: `Bind::Workspace` with `slug = None` or `Some("")` writes to `account:<provider>:ws:`, which `active_name_checked` only reads when a slug is present; a caller can get `Ok(())` while no account takes effect. There is no `account::clear_active` in the workspace. The in-tree host callers currently always derive a non-empty slug.
Suggested fix: reject a workspace bind without a non-empty slug in `account::set_active` (as `bundle::bind_scope` does). If a clear API is added later, give it the same validation.

## Checked

Read and found sound apart from the items above: `host_probe.rs` `Linger` probe parsing, required key/zero checks, ceiling arithmetic/saturation, live gate; `hostkey.rs` policy table and argv ordering; `i18n.rs` once-only init, Fluent fallback, interpolation control stripping; `i18n_format.rs` plural/number/date edge cases; `i18n_parity.rs` Fluent key fold against both shipped catalogs; `i18n_pseudo.rs` transform and fallback; `identity.rs` path/operand validation, canonical encoding/digests, bounded display labels, tilde resolution; `image.rs` digest parsing/serde invariant, image-ref forms, manifest index resolution, delivery capability filtering; `inbox.rs` sanitizer/stripping and caps, URL filtering, source refs, newest-first dedup, delta/snapshot seen-set and baseline diff logic; read `docs/help/inbox.md`, `docs/help/configuration.md`, `docs/help/cli.md`, and the placement/localization specs. The known autoscale `known_hosts` finding from commit `2456696ccb` is still open and not duplicated here.

## Uncertainties

No build or test command was run per lane rules. I checked added call signatures by hand (`resolve_locale`'s six arguments, `clear_active`'s four arguments, `Db::get_ui_state`/`set_ui_state`, `host_caps`/`FULL_LOCAL` test fixtures, and the `Option::filter` closures on `Option<&str>`) and `git diff --check` is clean. The lane ratchet extraction prints many pre-existing `ERROR` lines from unrelated host/svc files (including stale-entry errors caused by unexpanded `just` variables); none reference the touched files and the `ignored-result` ratchet reports no violation in `thegn-core`.
