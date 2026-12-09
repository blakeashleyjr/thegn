# GIX-091 build gate report

## Gate result and attribution

The supplied gate output contains no diagnostic in a file changed by GIX-091 and no failing test details. The compile errors below come from files unchanged between `tg/lanes-trial` and this worktree. They are attributable to the dependency refresh already present in the base branch, not to the gix migration. No source fix was appropriate in this lane because its scope is limited to the gix 0.91 API migration.

- `crates/thegn-cas/src/lib.rs`: `WireDigest` lacks `schemars::JsonSchema` for the serde `try_from` schema. The file is unchanged from `tg/lanes-trial`; this reflects the schemars 1.x update. No fix made in GIX-091.
- `crates/thegn-core/src/config.rs`, `config_duration.rs`, `config_validate.rs`, and `calendar/recur.rs`: old schemars 0.x schema types and `schemars::r#gen` paths no longer exist in schemars 1.x. These files are unchanged from `tg/lanes-trial`; no fix made in GIX-091.
- `crates/thegn-core/src/search.rs`: `neo_frizbee::match_list` is unavailable in the upgraded neo_frizbee API. This file is unchanged from `tg/lanes-trial`; no fix made in GIX-091.
- The supplied failing-tests section has no test names or panic output, so there is no test failure to attribute or repair from the provided evidence.

No gix feature was added, and no behavior changes were made as part of this gate follow-up.

## GIX-091 files and API mappings

### `crates/thegn-svc/src/git/native_diff.rs`

- `ConfigSnapshot::trusted_path`: old `Option<Result<Cow<Path>, _>>` handling (`Some(Ok(path))`, `Some(Err(_))`, `None`) -> gix 0.91 `Result<Option<PathBuf>>` handling (`Ok(path)`, `Err(_)`). The matching test expectation was updated to the same signature.
- Filter driver shutdown: old consuming `State::shutdown(self, mode)` -> gix-filter 0.37 mutable `State::shutdown(&mut self, mode)`. The taken state is now mutable and still waits for child processes.
- `Tree::repo`: old public `old.repo` field -> `old.repo()` accessor.
- Tree diff callback result: removed the explicit `anyhow::Error` annotation where inference now suffices.
- `gix::path::from_bstr`: now returns a result; the status path conversion propagates its error with context.
- Blob platform resource IDs: old required `ObjectId` with a null ID representing absence -> `Option<ObjectId>`, with `Some(id)` for known objects and `None` for worktree-root lookup/absence.
- `Platform::set_resource` and `prepare_diff`: new `ExnResult` errors are mapped via `into_error()` into the existing anyhow error path.
- `prepare_diff::Operation::InternalDiff`: old `{ algorithm }` plus `Outcome::interned_input()` -> `{ algorithm, change }` plus `change.patch_input()`.
- `prepare_diff::Operation::NeitherExists`: added explicit handling for the new both-resources-absent case, returning the existing per-path error boundary so the caller can use CLI fallback.
- Added regression coverage for a staged addition removed from disk, asserting the native path errors and the CLI-backed rows match.

### `crates/thegn-svc/src/git/native_diff/filter_route.rs`

- `gix::objs::Find::try_find` and `FindHeader::try_header`: old `gix::objs::find::Error` return signatures -> the gix 0.91 `gix::Result` alias, matching the traits in gix-object 0.67.

## Verification limits and open questions

- Per instruction, no cargo, just, nix, rustc, build, or test command was run.
- The gix signatures above were checked against the installed gix 0.91 / gix-diff 0.71 / gix-filter 0.37 / gix-object 0.67 crate sources.
- The integration gate must be rerun after the dependency-refresh schemars and neo_frizbee migrations are addressed. The provided output does not include any gix diagnostic or failing-test details, so it cannot establish whether the full integration gate passes after those unrelated failures are fixed.
