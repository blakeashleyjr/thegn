Verdict: done

## Fixed

- `crates/thegn-core/src/devcontainer_features.rs`: `install_script` rendered every ref as `registry/repo:tag`, so a digest-pinned feature (`ghcr.io/x/y@sha256:…`, stored in `tag` by `parse_ref`) became the malformed ORAS ref `ghcr.io/x/y:sha256:…`; it now uses `@` when the stored tag contains a colon (valid OCI tags cannot). Test: `devcontainer_features::tests::install_script_keeps_digest_selector_for_pinned_feature`.
- `crates/thegn-core/src/devcontainer_features.rs`: `parse_ref` only treated a first segment containing `.` or `:` as a registry, so `localhost/team/feat:2` became `ghcr.io` + `localhost/team/feat`; `localhost` is now recognized as a registry host. Test: `devcontainer_features::tests::parse_ref_treats_bare_localhost_as_registry`.
- `crates/thegn-core/src/devcontainer.rs`: `strip_jsonc` deleted block comments without a separator, so `1/*two*/2` became `12` and parsed as a different value; block comments now leave a space. Test: `devcontainer::tests::block_comments_do_not_merge_adjacent_tokens`.
- `crates/thegn-core/src/devcontainer.rs`: `strip_jsonc` silently dropped the rest of the document after an unterminated block comment, so `{"image":"alpine"} /*` parsed successfully; it now returns `ParseError::Json` and `parse` propagates it. Test: `devcontainer::tests::unterminated_block_comment_is_rejected`.
- `openspec/specs/devcontainer/spec.md`: documented that block comments separate tokens and an unterminated block comment is a parse failure, and that an explicit `localhost/` feature registry is preserved and a digest-selected feature ref keeps its `@` selector when rendered for ORAS.

## Tests

- `install_script_keeps_digest_selector_for_pinned_feature`: asserts the generated script contains `_tg_ref=ghcr.io/x/y@sha256:abc` and not the colon-form ref.
- `parse_ref_treats_bare_localhost_as_registry`: asserts `localhost/team/feat:2` splits into registry `localhost`, repository `team/feat`, tag `2`.
- `block_comments_do_not_merge_adjacent_tokens`: asserts `[1/*two*/2]` is rejected while a valid comment between object fields still parses.
- `unterminated_block_comment_is_rejected`: asserts both `parse` and `strip_jsonc` reject an unclosed `/*`.

## Findings

### Feature option exports run before the installer's own fetch/extract commands
Severity: medium
`crates/thegn-core/src/devcontainer_features.rs:204`
`install_script` emits `export OPTION=value` for every option before `FEATURE_INSTALL_BODY`, which still needs `mktemp`, `oras`/`curl`, `sed`, `grep`, `tar`, and `chmod` from the original environment. A feature option named `path` maps to `PATH`, so `"path": "/opt/tool"` exports `PATH=/opt/tool` before `mktemp -d` and aborts the install under `set -e`; `HOME`/`TMPDIR` can similarly redirect the fetch before `install.sh` runs. Scope the option exports (and standard user exports) to `./install.sh` only, for example with command-scoped environment assignments or a subshell containing the exports and `./install.sh`, because merely moving the exports just before `install.sh` would still leave the parent shell's `EXIT` cleanup trap using the feature-provided `PATH`, which can prevent `rm` from cleaning up the temporary directory.

### `detect` documentation describes a different selection and I/O contract
Severity: low
`crates/thegn-core/src/devcontainer.rs:218`
The doc comment says `detect` returns the first sorted `.devcontainer/<name>/devcontainer.json` variant and returns the path "without reading it", but it calls `select_and_parse`, which reads and parses the selected file and returns `None` when multiple variants are ambiguous. Update the doc comment to match selection semantics (or add a path-only selection helper for `detect`).

### `classify_keys` does not guarantee the documented sorted order
Severity: low
`crates/thegn-core/src/devcontainer_inventory.rs:117`
`FieldInventory` promises every list is sorted and deduplicated, and `classify_keys` says it preserves lexicographic order, but it only deduplicates and preserves the caller's iteration order. Passing `["zeta", "alpha"]` yields unsorted lists; all current callers pass a `BTreeSet`, so this is currently latent. Collect the keys into a `BTreeSet` or sort each bucket before returning.

## Checked

Read all three files in the area plus `devcontainer_select.rs`, `devcontainer_overlay.rs`, host feature-step callers, `sh_quote`/`sh_quote_is_bare`, `docs/help/sandbox-devcontainers.md`, and `openspec/specs/devcontainer/spec.md`; verified argument parsing, mount/port/lifecycle normalization, substitution budget/allowlist paths, `devcontainer_id` byte handling and overflow fallback, feature step id reservation, and shell quoting looked sound.

## Uncertainty and not done

- Could not run cargo, just, nix, rustc or tests as instructed, so the four regressions were compiled in-head only; `strip_jsonc` changed from `String` to `Result<String, ParseError>` and its only workspace caller (`parse`) was updated (`rg strip_jsonc` confirmed).
- The lane ratchet command printed `ERROR` lines for pre-existing stale entries in unrelated ratchet lists (for example `test/api-bypass-ratchet.txt` and `test/frontend-db-ratchet.txt`); no ERROR referenced the changed devcontainer files, `openspec/`, or `.lane/`, and my diff adds no `let _ =`, `.ok();`, raw git command, brand token, or new `cfg` site.
- Deliberately left the three findings above unfixed to stay within the four-fix limit; did not edit `CHANGELOG.md`, `Cargo.lock`, or version numbers.
