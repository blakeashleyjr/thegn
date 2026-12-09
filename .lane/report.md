# GIX-091 build gate report

## Supplied gate errors

The gate output contained no gix diagnostics and no failing tests (the failing-tests and panic sections were empty). I compared each reported core source file with `tg/lanes-trial`; none has a GIX-091 change in this worktree. These errors belong to the dependency-refresh/core work or the moving integration branch, so I left those files unchanged:

| Diagnostic | Cause and disposition |
| --- | --- |
| `config_compat.rs:89`: TOML serializer expects `&mut Buffer`, got `&mut String` | The current core config compatibility serializer still uses the String-backed call shown on `tg/lanes-trial`. This is unrelated to gix; left for its owning change. |
| `push_inbox.rs:87`: `Hmac::new_from_slice` lacks `KeyInit` in scope | The current integration version imports `hmac::Mac` but not `KeyInit`. This file has no GIX-091 diff; left for its owning change. |
| `sandbox_build.rs:42,179`: `Sha256` does not implement `io::Write` | The digest is passed as the destination of `io::copy` at both sites. GIX-091 does not change this code path; left for its owning dependency-refresh change. |
| `semantic.rs:309-310`: `QueryMatch::captures` is private | The current integration source uses the field form shown in the diagnostic, and this file has no GIX-091 diff; left for its owning change. |

The hook installation/removal messages and unused workspace dependency warning are not Rust compile errors from GIX-091. No failing-test names or panic messages were supplied, so there is no test failure to attribute or repair.

## GIX-091 source/API changes present in this lane

### `crates/thegn-svc/src/git/native_diff.rs`

- `ConfigSnapshot::trusted_path`: old `Option<Result<Cow<Path>, _>>` pattern -> gix 0.91 `Result<Option<PathBuf>>`; updated the corresponding test.
- Filter driver shutdown: consuming `State::shutdown(self, mode)` -> mutable `State::shutdown(&mut self, mode)`; still waits for child processes.
- `Tree::repo`: old public `old.repo` field -> `old.repo()` accessor.
- Tree diff callback: removed the now-unneeded explicit `anyhow::Error` type annotation.
- `gix::path::from_bstr`: now returns a result; propagate it with context.
- Blob platform resource IDs: old required `ObjectId` with a null ID for absent/worktree resources -> `Option<ObjectId>`; pass `Some(id)` for known objects and `None` when unknown/absent.
- Platform `set_resource` and `prepare_diff` errors: map the new `ExnResult` using `into_error()` into the existing anyhow error boundary.
- `prepare_diff::Operation::InternalDiff`: old `{ algorithm }` plus `Outcome::interned_input()` -> `{ algorithm, change }` plus `change.patch_input()`.
- `prepare_diff::Operation::NeitherExists`: handle the new both-resources-absent state as a per-path error, retaining the caller's CLI fallback behavior.
- Added `staged_addition_removed_from_disk_falls_back_to_cli_rows` to cover the absent-resource case and verify CLI parity.

### `crates/thegn-svc/src/git/native_diff/filter_route.rs`

- `gix::objs::Find::try_find` and `FindHeader::try_header`: old `gix::objs::find::Error` return type -> gix 0.91 `gix::Result`, matching the updated traits.

### `crates/thegn-svc/src/git/mod.rs`

- The repo execution identity digest now uses `thegn_core::util::hex_lower` because the upgraded digest output does not implement `LowerHex`. This formatting change preserves lowercase hexadecimal output and is carried by the dependency refresh.

## Verification limits and open questions

- Per instruction, no cargo, just, nix, rustc, build, or test command was run.
- The gix signatures were checked against the installed gix 0.91 and adjacent crate sources in the earlier lane migration work; the supplied gate output did not reach/report any gix diagnostic.
- The central gate should be rerun after the unrelated core errors are resolved. This report cannot establish whether further diagnostics are hidden behind those compile failures.
- No GIX-091 source correction was indicated by the supplied gate output; this commit restores the required lane report and records why the listed failures were not changed.
