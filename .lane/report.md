Verdict: done

## Fixed

- `crates/thegn-core/src/devcontainer_overlay.rs`: `resolve_under` returned `resolved.to_string_lossy()`, silently replacing non-UTF-8 bytes in a config/build/Compose path and handing providers a different path instead of refusing. It now returns an error when the resolved path is not valid UTF-8. Test: `devcontainer_overlay::tests::referenced_files_refuses_non_utf8_config_path`.
- `crates/thegn-core/src/devcontainer_privilege.rs`: `mount_source` inspected only the first `source`/`src` key (and only the object `source` key), while the mount shorthand parser assigns the last matching key. A duplicate key or object alias could hide `/run/docker.sock` from the merged-configuration privilege check. `mount_sources` now collects every source-like field, the in-repo lookup uses `contains`, and the regression matrix covers duplicate shorthand keys, mixed `source`/`src` object fields, and a `src`-only object. Test: `devcontainer_privilege::tests::merged_duplicate_or_alias_mount_sources_are_checked`.
- `crates/thegn-core/src/devcontainer_select.rs`: `selector_matches` compared selectors against `to_string_lossy()` path and folder names, so a selector containing U+FFFD could select a differently named non-UTF-8 variant directory. Path comparison now requires valid UTF-8 and folder comparison uses `OsStr`. Test: `devcontainer_select::tests::selector_does_not_match_non_utf8_variant_via_lossy_replacement`.
- `openspec/specs/devcontainer/spec.md` and `openspec/changes/gate-devcontainer-privileges/specs/devcontainer/spec.md`: documented the non-UTF-8 reference refusal, exact selector matching, and merged mount alias/duplicate-source inspection.
- Review fix-up: restored the env-before-lifecycle call order in both overlay entry points and kept `container_env_exports_precede_poststart_commands` as coverage of that existing behavior; dropped the compose auto-cache change and its test.

## Findings

### Inspect privilege fields with wrong JSON types fail open

**Severity:** medium. `crates/thegn-core/src/devcontainer_privilege.rs:199`.
`requests_from_inspect` validates only that `HostConfig` is an object; wrong-typed privilege fields are silently ignored. For example `{"HostConfig":{"Privileged":"true"}}` or `{"HostConfig":{"PidMode":1}}` return `Ok(vec![])`, which `compare` reports as `Allowed`, contradicting the parser's fail-closed contract that an uninterpretable inspect result is never "no requests". Validate every privilege-bearing field's JSON type (allowing null as absent, as Docker does for `DeviceRequests`) and return an error on mismatch, as `requests_from_merged` does.

### Non-Unix selected identity only records file length

**Severity:** medium. `crates/thegn-core/src/devcontainer_select.rs:180`.
On Windows the `#[cfg(not(unix))] identity_for_path` returns only `(metadata.len(), 0)`, so a same-length file replacement or parent topology swap passes `revalidate_selected_identity`; the same-content regression `selected_identity_refuses_same_content_config_replacement` is `#[cfg(unix)]` and does not cover this platform. Record the Windows file index/volume serial (or equivalent path-chain identity) and reject when unavailable.

### `relative_path` does not normalize separators on Windows

**Severity:** low. `crates/thegn-core/src/devcontainer_select.rs:433`.
The doc says the relative config path uses `/` separators, but it returns the raw `strip_prefix` path, which uses `\` on Windows. Selectors written as `.devcontainer/gpu` therefore do not match on Windows and `trim_end_matches("/devcontainer.json")` never trims. Normalize separator components when building the relative path and compare selectors component-wise.

### Help page and spec say all symlink components are refused, but in-repo symlinks are accepted

**Severity:** low. `docs/help/sandbox-devcontainers.md:40`, `openspec/specs/devcontainer/spec.md:507`.
`resolve_under` and `check_compose_containment` intentionally accept a symlink whose canonical target stays inside the repository (covered by `referenced_files_accepts_a_symlink_that_stays_inside_the_repository` and `compose_containment_accepts_an_in_repo_symlink_and_refuses_one_that_escapes`), while the help text and the requirement say symlink components are refused. This is the same discrepancy already recorded as a violation of the reference policy under `openspec/specs/devcontainer/spec.md:507` (`In-tree symlink references violate the reference policy`). Reconcile the policy with the implementation rather than weakening the documentation.

### GPU count parser accepts invalid negative counts

**Severity:** low. `crates/thegn-core/src/devcontainer_privilege.rs:385`.
`parse_gpu_count` accepts any `i64`, so `--gpus=count=-2` becomes a `DeviceRequest` with `count == -2` instead of an unparseable run arg. Docker only defines `all` (`-1`) and non-negative counts. Reject negative values other than `-1`.

### Compose `configs`/`secrets` file references are omitted from the closure digest and containment checks

**Severity:** low. `crates/thegn-core/src/devcontainer_overlay.rs:1228`.
`compose_file_references` collects `env_file`, `build`, `extends.file`, and `include`, but not top-level `configs.<name>.file` or `secrets.<name>.file`. The closure digest built in `closure_digest` (`crates/thegn-host/src/devcontainer_provider.rs:1029`) therefore omits those files: editing one leaves the recorded digest unchanged, and its path is not checked for absolute/escaping/symlink containment. Resolve these file references through the same Compose path policy and include them in the returned closure.

## Checked

Read all three area files, their tests, `devcontainer.rs` mount/parser and substitution helpers, `sandbox_mounts.rs` mount admission, `sandbox.rs` compose/auto-cache mount planning, host `devcontainer_provider.rs` digest/identity use, `devcontainer_startup.rs` revalidation, `repo_trust.rs` CLI eligibility, `openspec/specs/devcontainer/spec.md`, `openspec/changes/gate-devcontainer-privileges/specs/devcontainer/spec.md`, and `docs/help/sandbox-devcontainers.md`; selection/read TOCTOU checks, compose path containment, lifecycle trust-key shapes, env-name validation, shell quoting, and privilege comparison otherwise looked sound. Per lane rules no cargo/just/nix/rustc command was run; the ratchet script was run after the fix-up.
