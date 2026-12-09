# GIX-091 build gate report

## Supplied gate diagnostic

- `crates/thegn-core/src/schema_compat.rs`: `Schema`, `SchemaObject`, and `ArrayValidation` had an inline recursive cycle. `SchemaObject.array` contained `ArrayValidation` inline, whose `items: SingleOrVec<Schema>` can contain `SchemaObject` inline through `Single`. Changed the field to `Option<Box<ArrayValidation>>` and box the parsed value. This adds indirection at the cycle without changing schema contents or validator behavior; existing `obj.array` accesses continue through `Box` deref.

No failing test names or panic messages were supplied, so there was no test failure to attribute or repair. The diagnostic is from the dependency-refresh schema compatibility addition in this branch, rather than a gix call site, but it prevented this branch's central gate from compiling.

## GIX-091 files and API mappings

### `crates/thegn-svc/src/git/native_diff.rs`

- `ConfigSnapshot::trusted_path`: old `Option<Result<Cow<Path>, _>>` handling (`Some(Ok(path))`, `Some(Err(_))`, `None`) -> gix 0.91 `Result<Option<PathBuf>>` handling (`Ok(path)`, `Err(_)`). The matching test expectation was updated to the same signature.
- Filter driver shutdown: old consuming `State::shutdown(self, mode)` -> gix-filter 0.37 mutable `State::shutdown(&mut self, mode)`. The taken state is mutable and still waits for child processes.
- `Tree::repo`: old public `old.repo` field -> gix 0.91 `old.repo()` accessor.
- Tree diff callback result: removed the explicit `anyhow::Error` annotation where inference now suffices.
- `gix::path::from_bstr`: now returns a result; the status path conversion propagates its error with context.
- Blob platform resource IDs: old required `ObjectId` with a null ID representing absence -> `Option<ObjectId>`, with `Some(id)` for known objects and `None` for worktree-root lookup/absence.
- `Platform::set_resource` and `prepare_diff`: new `ExnResult` errors are mapped via `into_error()` into the existing anyhow error path.
- `prepare_diff::Operation::InternalDiff`: old `{ algorithm }` plus `Outcome::interned_input()` -> `{ algorithm, change }` plus `change.patch_input()`.
- `prepare_diff::Operation::NeitherExists`: added explicit handling for the new both-resources-absent case, returning the existing per-path error boundary so the caller can use CLI fallback.
- Added regression coverage for a staged addition removed from disk, asserting the native path errors and the CLI-backed rows match.

### `crates/thegn-svc/src/git/native_diff/filter_route.rs`

- `gix::objs::Find::try_find` and `FindHeader::try_header`: old `gix::objs::find::Error` return signatures -> the gix 0.91 `gix::Result` alias, matching the traits in gix-object 0.67.

### `crates/thegn-core/src/schema_compat.rs`

- Recursive schema storage: `Option<ArrayValidation>` -> `Option<Box<ArrayValidation>>`; parser construction now boxes `ArrayValidation`. This is the only change for the supplied clippy diagnostic and does not alter parsed values.

## Verification limits and open questions

- Per instruction, no cargo, just, nix, rustc, build, or test command was run.
- The gix signatures were previously checked against installed gix 0.91 / gix-diff 0.71 / gix-filter 0.37 / gix-object 0.67 crate sources.
- The supplied output reports only the recursive-type clippy error and no failing tests. The central gate still needs to be rerun on the build VM.
- Open question: the report only contains the gate output provided in this task; it does not establish whether additional diagnostics appear after this compile error is fixed.
