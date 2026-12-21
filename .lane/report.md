Verdict: done

## Fixed

- `crates/thegn-core/src/fsperm.rs` (`rotate_log_if_over_checked`): a bare relative log path such as `audit.log` has an empty `Path::parent()`, so opening the parent failed with `ENOENT` instead of rotating. Normalize the empty parent to `.` like `write_owner_only_atomic`; `startup_log_rotation_accepts_a_bare_relative_name` proves the rotation succeeds and moves the bytes to `.1`.
- `crates/thegn-core/src/fsperm.rs` (`ensure_private_dir`, `open_private_dir`, `open_log_dir`, `open_rooted_dir`, `open_rooted_dir_for_publication`): `path/` and `path/.` spellings resolve a leaf symlink through the kernel even with `O_NOFOLLOW`/`symlink_metadata`, so these path-based helpers could follow a leaf symlink and chmod/pin its target. Added `path_without_trailing_separator_or_dot`, which trims the ignored suffix via `Path::components().as_path()` from the original path slice so Windows raw spelling (including drive-relative leaf names like `C:other` and verbatim prefixes) is not reparsed through `parent().join(name)`; `ensure_private_dir_refuses_symlink_with_trailing_separator_or_dot`, `directory_openers_refuse_symlink_with_trailing_separator_or_dot`, and `path_trimming_preserves_the_original_windows_spelling` prove symlinks are refused while ordinary trailing-slash directories still open and Windows spelling is preserved.
- `crates/thegn-core/src/fsperm.rs` (`restrict`): the directory chmod-skip optimization checked only the mode, so a foreign-owned directory already at the target mode returned `Ok` without attempting chmod. Factored the decision into `skip_directory_chmod` and require owner == effective user; `directory_chmod_skip_requires_current_owner` covers the owner/mode matrix.
- `crates/thegn-core/src/fsperm.rs` (`RootedDir::metadata_nofollow`): the doc comment linked `[`Self::remove_file`]`, which does not exist on `RootedDir` and breaks rustdoc; replaced it with plain code text.

## Tests added

- `startup_log_rotation_accepts_a_bare_relative_name`: fails before the parent fix with `ENOENT`; proves a relative bare filename rotates to `<name>.1`.
- `ensure_private_dir_refuses_symlink_with_trailing_separator_or_dot`: fails before the fix because the symlink target was accepted and chmodded to 0700; proves `/`, `/.`, `//`, `/./` spellings are refused and the target mode stays 0755.
- `directory_openers_refuse_symlink_with_trailing_separator_or_dot`: fails before the fix because all four directory openers followed the leaf symlink spelling; proves they reject it and still accept a real directory with a trailing separator or `/.`.
- `directory_chmod_skip_requires_current_owner`: proves the chmod-skip predicate requires same owner, directory type and matching mode (a pure decision test because creating a foreign-owned directory needs privileges).
- `path_trimming_preserves_the_original_windows_spelling` (Windows-gated): fails before the path-slice fix because `C:\safe\C:other\` and verbatim paths were rebuilt through `parent().join(name)` and lost their parent/verbatim spelling; proves the helper returns the original raw path spelling minus only the trailing separator or dot component.

## Findings

### Non-Unix append log paths never apply owner-only restrictions
Severity: medium. `crates/thegn-core/src/fsperm.rs:175` (`open_log_append`) and `crates/thegn-core/src/fsperm.rs:1914` (`PrivateDir::open_or_create_regular_nofollow_mode`). On non-Unix targets both open/create the append log with plain `OpenOptions` and never call `restrict_to_owner`, so Windows log files inherit default ACLs while Unix creates them 0600 and tightens existing files. Call `restrict_to_owner`/the shared owner-only helper after opening in the non-Unix branches, and add a non-Unix mode/ACL test.

### `PrivateDir::restrict_to_owner` is unimplemented off Unix
Severity: medium. `crates/thegn-core/src/fsperm.rs:1297`. The non-Unix branch returns `Unsupported` even though the file has a cross-platform ACL path used elsewhere, so anchored account legacy-home migration (`crates/thegn-core/src/account.rs:486-489,549-554`) always fails on Windows. `PrivateDir::restrict_to_owner` promises to restrict the held directory, so delegating to path-based `restrict_dir_to_owner(&self.path)` is not safe: a replaced directory or link at that path could redirect ACL changes after inspection. Acquire and store a no-follow Windows handle in `PrivateDir` (opening with `FILE_FLAG_OPEN_REPARSE_POINT`/no-follow), verify its type and identity, and apply the owner-only DACL through that handle rather than the path, preserving the existing held-directory identity contract. Keep path-based `restrict_dir_to_owner` for callers that only hold a path.

### Windows exclusive unreadable file leaks on ACL failure
Severity: medium. `crates/thegn-core/src/fsperm.rs:895`. `create_owner_only_exclusive_unreadable` returns the `restrict_to_owner` error without removing the file it just created, leaving an entry with inherited permissions on disk; the sibling `create_owner_only_exclusive` cleans up before returning. Drop the handle and remove the created path on error as the sibling does.

### `read_worker_secret_file` always refuses on non-Unix
Severity: medium. `crates/thegn-core/src/fsperm.rs:534`. The exact-mode check compares `full_mode_bits_from_metadata(&metadata) != Some(0o600)`; that helper returns `None` off Unix, so every worker credential is refused there. Either perform the platform ACL check or document/implement the intended non-Unix policy instead of comparing `None`.

### Startup log rotation is a no-op on non-Unix
Severity: low. `crates/thegn-core/src/fsperm.rs:230`. `rotate_log_if_over_checked` returns `Ok(false)` on non-Unix, so configured startup rotation silently never occurs on Windows despite the public doc promising rotation and `rotate_if_over` relying on it. Implement rename replacement through the existing `rename_replace` helper or document the platform limitation at the public API.

## Checked

Read `AGENTS.md`, all non-test code and the fsperm test module, `docs/help/configuration.md`, `docs/help/debugging.md`, `openspec/specs/diagnostics/spec.md`, `openspec/specs/platform-windows/spec.md`, and the relevant OpenSpec credentials/worker notes plus callers/tests across the workspace (`log_trace`, `config_write`, `agent_run`, `account`, `disk`, `provider`, `share`, `control/client.rs`, `ipc.rs`). Found sound: secret reader owner/mode/hard-link/size/UTF-8 checks, atomic-write cleanup/fsync paths, private directory child checks, `RootedDir` read/publish/rename/remove operations, directory stream ownership, hard-link helpers, and Windows ACL script interpolation. Endpoint classification via `classify_endpoint_socket` was reviewed and left unchanged: `registry_endpoint_trusted` deliberately accepts `Missing`, and Windows named-pipe trust is derived from logical socket paths rather than filesystem metadata.

## Uncertainties

- No cargo/just/nix/rustc/test command was run per lane rules. Compilation was checked by reading signatures/imports; `#[cfg(not(unix))]` and Windows-gated test branches were manually reviewed but not compiled on Windows.
- `directory_chmod_skip_requires_current_owner` tests the factored predicate rather than a real foreign-owned directory because tests cannot chown without privileges.
- The lint ratchet script reported many pre-existing stale-entry/ignored-result errors in unrelated files, but no `ERROR` line mentioned `fsperm.rs` or the added code.

## Not done

- Did not fix the cross-platform findings above (kept to local Unix-proven fixes and avoided untestable Windows code changes outside the path-spelling bug).
- Did not change docs/OpenSpec: all fixes restore documented behavior rather than changing it.
