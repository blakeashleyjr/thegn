# GIX-091 gate report

## Supplied gate results

The supplied gate has no Clippy diagnostics. I did not run `cargo`, `just`, `nix`, `rustc`, a build, or a test locally, as required.

The three reported test failures are in the Schemas 1 dependency migration merged into this lane, not in the gix 0.84-to-0.91 call-site migration:

| Failing test | Cause | Disposition |
| --- | --- | --- |
| `thegn-core::plugin_api_wire::wire_schema_matches_the_committed_snapshot` | The merged dependency work changed the schema generator to apply Schemars 1 draft-07 transforms to definitions (`take_definitions(true)`) after the plugin snapshot was generated. The supplied assertion shows generated schema differs from `docs/api/plugin-api-0.6.json`. | Left for the Schemars/schema-snapshot change. Regenerate and review the snapshot with the prescribed snapshot update on the build-capable environment. No wire behavior was changed by GIX-091. |
| `thegn-svc::control_schema::control_wire_matches_the_committed_snapshot` | Same Schemars transform/snapshot mismatch for the control schema after switching to `take_definitions(true)`. | Left for the Schemars/schema-snapshot change. Regenerate and review `docs/api/control-v1.json` on the build-capable environment. No wire behavior was changed by GIX-091. |
| `thegn-job-spec::contract::schemas_and_a_terminal_result_are_available_without_a_daemon` | The test locates the rejected `JobStatus` arm by `properties.kind.enum[0]`; the regenerated Schemars 1 result schema represents the same single-value tag with `const`, so the `.find(...).unwrap()` at line 314 finds no arm. This is in the dependency/schema migration and not a gix path. | Left for the job-spec schema migration owner to update the lookup against the actual generated representation and verify the fixture's required fields. No test was weakened or removed. |

These failures do not identify a gix compile or behavior regression. Snapshot regeneration cannot be completed from this lane under the no-build/no-test instruction; the two snapshots must be regenerated against the exact merged generator before the integration gate can pass. The job-spec assertion needs an explicit schema-shape correction as part of the Schemars migration.

## GIX-091 API migration review

### `crates/thegn-svc/src/git/native_diff.rs`

- `ConfigSnapshot::trusted_path`: old `Option<Result<Cow<Path>, _>>` handling (`Some(Ok(path))`, `Some(Err(_))`, `None`) -> gix 0.91 `Result<Option<PathBuf>>`; invalid/unreadable values still count as unset via `unwrap_or_default()`.
- Filter driver shutdown: old consuming `State::shutdown(self, mode)` -> gix-filter 0.37 mutable `State::shutdown(&mut self, mode)`; the state remains mutable and shutdown still waits for processes.
- `Tree::repo`: old public `old.repo` field -> gix 0.91 `old.repo()` accessor.
- Merge-base result: old direct object id -> gix 0.91 `Result<Option<ObjectId>>`; absence is now mapped to the existing contextual error.
- `gix::path::from_bstr`: now fallible; propagate conversion failure with context.
- Blob resource IDs: old required `ObjectId`, including null id for absence/worktree lookup -> `Option<ObjectId>`; known IDs use `Some(id)` and absent/unknown IDs use `None`.
- `Platform::set_resource` and `prepare_diff`: gix 0.91 `ExnResult` errors are converted with `into_error()` into the existing `anyhow` boundary.
- `prepare_diff::Operation::InternalDiff`: old `{ algorithm }` and `Outcome::interned_input()` -> `{ algorithm, change }` and `change.patch_input()`.
- `prepare_diff::Operation::NeitherExists`: handled as a path-local error so the established CLI fallback remains available.
- The new regression test covers a staged addition removed from disk and checks that the CLI-backed rows remain the observable result.

### `crates/thegn-svc/src/git/native_diff/filter_route.rs`

- `gix::command::prepare`: old infallible `Into<Command>` conversion -> fallible `Command::try_from(...)`; conversion errors are mapped to `io::Error` in the existing callback error path.
- `gix::objs::Find::try_find` and `FindHeader::try_header`: old `gix::objs::find::Error` return type -> gix 0.91 `gix::Result`, matching the updated traits.

### `crates/thegn-svc/src/git/mod.rs`

- Repo execution identity digest formatting: the digest crate's new output no longer implements `LowerHex`; use `thegn_core::util::hex_lower`, preserving lowercase hexadecimal output. This is part of the dependency refresh adjacent to the gix migration, not a gix API change.

### `crates/thegn-svc/src/git/plumbing.rs`

- `chunks_exact(6)` -> `as_chunks::<6>().0` to satisfy the Rust lint raised during the dependency/toolchain refresh. This is not a gix API change and preserves processing of complete six-field records.

No GIX-091 changes were needed in `branch_meta.rs`, `read_budget.rs`, `native_diff/status_route.rs`, `thegn-host/src/panel_header_cache.rs`, or `thegn-host/src/fd_limit.rs`; none has a diff from the gix bump base.

## Verification limits and open items

- No build or test command was run.
- The gix 0.91 and adjacent crate signatures were checked against the locally installed 0.91 sources during the migration work; the supplied central gate reports no gix diagnostic.
- Open integration items: regenerate both API schema snapshots from the merged Schemars generator and update the job-spec `JobStatus` lookup to recognize the generated `const` discriminator. The central gate must be rerun after those dependency-migration fixes.
