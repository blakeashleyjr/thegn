Verdict: done

## Fixed

- `crates/thegn-core/src/i18n_locale.rs` — `parse_or_default` recognized `C`/`POSIX` (including `C.UTF-8`) as the portable default only for `LC_ALL` and `LANG`, so `LC_MESSAGES=C` or `LC_MESSAGES=C.UTF-8` fell into BCP-47 parsing and emitted a spurious invalid-language diagnostic while reporting `Source::Default`; now `LocaleSource::LcMessages` is included too, covering `POSIX.UTF-8` as well. Test: `i18n_locale::tests::posix_c_locale_is_the_default_without_a_diagnostic` (extended with the `LC_MESSAGES` case). Spec: `openspec/changes/extend-localization-surfaces/specs/localization/spec.md` now names `LC_MESSAGES` in the portable-default scenario.
- `crates/thegn-core/src/identity.rs` — `set_active`/`clear_active` accepted `Bind::Workspace` with `None` or an empty slug and wrote to `identity:ws:`, which readers (`active_name`, `bound_in_order*`) never consult; now a shared `bind_scope` rejects that with an error, matching `bundle::set_active`/`clear_active` and protecting the sentinel row. Test: `identity::tests::workspace_bind_without_a_slug_is_an_error`.
- `crates/thegn-core/src/host_probe.rs` — `parse_headroom`'s optional `LOAD1_MILLI` and `CONTAINERS` counters parsed through `u64`; a valid decimal larger than `u64::MAX` failed parsing and silently became `0` (and `load1_available=false`), making a huge load/container count look like an idle/empty host instead of saturating at `u32::MAX`; `count` now saturates any all-decimal oversized value. Test: `host_probe::tests::out_of_range_counts_do_not_wrap` (extended with `2^64` values).
- `crates/thegn-core/src/image.rs` — `select_delivery` preference matching used `strategy.cap()`, which maps `SshStream { rsync: true }` only to `Rsync`; a `delivery = ["ssh-stream"]` preference therefore matched only the non-rsync variant and reordered the default rsync stream behind it. `DeliveryStrategy::matches_pref` now treats both `SshStream` variants as matching an `SshStream` preference while preserving the default rsync-first order within the family. Test: `image::tests::selection_ssh_stream_pref_keeps_rsync_variant_in_the_family`.

## Findings

### Malformed `manifests` field is silently treated as a plain manifest
Severity: low
File: `crates/thegn-core/src/image.rs:174`
How it goes wrong: `parse_manifest_index` calls `v.get("manifests").and_then(|m| m.as_array())`; when the key is present with a non-array value (for example `{"manifests": null}` or `{"manifests": {}}` from a corrupt/proxy response), `None` is indistinguishable from a plain single manifest and the document's own digest is pinned as the per-arch digest under `fallback_arch` instead of failing.
Suggested fix: match on `v.get("manifests")` directly: absent ⇒ plain-manifest fallback, present ⇒ require `as_array()` or return an error.

### `host_key_opts_str` does not quote values containing whitespace
Severity: low
File: `crates/thegn-core/src/hostkey.rs:149`
How it goes wrong: it joins argv tokens with a space for `NIX_SSHOPTS`/`core.sshCommand`; a `HostKeyContext` value containing a space or ` -o ...`, such as a `known_hosts` path under a directory with spaces, is re-tokenized when the shell runs ssh, truncating the path or injecting extra ssh `-o` options. Today the only caller is `SandboxBootstrap` with an empty context, so this is latent.
Suggested fix: shell-quote each rendered value (or reject whitespace/newlines in context values) before joining.

### `sanitize_text` capacity math can overflow for a large `max_chars`
Severity: low
File: `crates/thegn-core/src/inbox.rs:91`
How it goes wrong: `String::with_capacity(s.len().min(max_chars * 4))` multiplies before clamping; a public caller passing `max_chars = usize::MAX` (even with a one-byte input) panics on multiply overflow in debug builds. Current in-tree callers pass small constants.
Suggested fix: use `max_chars.saturating_mul(4)`.

### `account::set_active`/`clear_active` also store phantom workspace bindings
Severity: low
File: `crates/thegn-core/src/account.rs:1702`
How it goes wrong: same bug just fixed in `identity`: `Bind::Workspace` with `slug = None` or `Some("")` writes to `account:<provider>:ws:`, which `active_name_checked` only reads when a slug is present; a caller can get `Ok(())` while no account takes effect. The in-tree host callers currently always derive a non-empty slug.
Suggested fix: reject a workspace bind without a non-empty slug (as `bundle::bind_scope` does) in both `account::set_active` and `account::clear_active`.

## Checked

Read and found sound apart from the items above: `host_probe.rs` `Linger` probe parsing, required key/zero checks, ceiling arithmetic/saturation, live gate; `hostkey.rs` policy table and argv ordering; `i18n.rs` once-only init, Fluent fallback, interpolation control stripping; `i18n_format.rs` plural/number/date edge cases; `i18n_parity.rs` Fluent key fold against both shipped catalogs; `i18n_pseudo.rs` transform and fallback; `identity.rs` path/operand validation, canonical encoding/digests, bounded display labels, tilde resolution; `image.rs` digest parsing/serde invariant, image-ref forms, manifest index resolution, delivery capability filtering; `inbox.rs` sanitizer/stripping and caps, URL filtering, source refs, newest-first dedup, delta/snapshot seen-set and baseline diff logic; read `docs/help/inbox.md`, `docs/help/configuration.md`, `docs/help/cli.md`, and the placement/localization specs. The known autoscale `known_hosts` finding from commit `2456696ccb` is still open and not duplicated here.

## Uncertainties

No build or test command was run per lane rules. I checked added call signatures by hand (`resolve_locale`'s six arguments, `clear_active`'s four arguments, `Db::get_ui_state`/`set_ui_state`, `host_caps`/`FULL_LOCAL` test fixtures, and the `matches_pref` method call on `&DeliveryStrategy`) and `git diff --check` is clean. The lane ratchet extraction prints many pre-existing `ERROR` lines from unrelated host/svc files (including stale-entry errors caused by unexpanded `just` variables); none reference the touched files and the `ignored-result` ratchet reports no violation in `thegn-core`.
