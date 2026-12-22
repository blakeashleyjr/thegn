Verdict: done
Lane status: implementation-ready

## Fixed

- `crates/thegn-core/src/merge_strategy.rs`: `union`'s line splitter conflated an empty file with a single-newline file, so an unchanged `"\n"` returned `""`, adding a blank line to an empty file dropped it, and deleting a shared blank line was accepted instead of failing closed; split now distinguishes them and trailing-newline emission keys off the output line list. Tests: `merge_strategy::tests::text_union_treats_a_single_newline_as_one_blank_line` (three of its four assertions fail before the fix; the fourth guards the preserved trailing newline).
- `crates/thegn-core/src/metrics.rs`: `parse_labels` accepted duplicate label names (last value won), letting a malformed Prometheus line through and skewing label filters; duplicate inserts now reject the line. Test: extended `metrics::tests::rejects_malformed_label_blocks` with `m{a="1",a="2"} 5`.
- `crates/thegn-core/src/migrate_brand.rs`: `run_startup_migration` treated a set-but-empty `THEGN_DIR` as relocating the app home, while `util::thegn_dir()` treats it as unset, so `THEGN_DIR=""` skipped the default `~/.superzej` migration; now only a non-empty `THEGN_DIR` skips it. Test: `migrate_brand::tests::empty_thegn_dir_still_migrates_the_default_app_home` (uses `IsolatedState::with_env` so the fixture covers Windows env roots too).
- `crates/thegn-core/src/migrate_brand.rs`: `plan_root` and `record_migrate_result` used `Path::exists()` for the new root, which follows symlinks and misses a dangling symlink there; such a path was treated as absent (rename warning) instead of an existing new root (both-exist notice). Now uses `path_entry_exists` on both sides. Test: `migrate_brand::tests::dangling_new_symlink_counts_as_both_existing` (`#[cfg(unix)]`).
- `crates/thegn-core/src/migrate_brand.rs`: `rename_db_files` moved `superzej.db`, `-wal`, `-shm`, and `-journal` independently, so an orphaned `superzej.db-journal` could be renamed onto an unrelated `thegn.db` (rolling back its pages), and a destination sidecar collision could overwrite or pair with the moved base. Sidecars now move only after a successful main DB rename, and any existing destination sidecar aborts the whole group before the base moves, preserving the originals and reporting the conflict. Tests: `rename_db_files_moves_db_and_journal_together`, `orphan_journal_stays_away_from_existing_new_db`, `destination_journal_collision_blocks_db_rename`; `full_migration_happy_path_and_idempotence` remains tolerant of the SQLite busy probe consuming stale sidecars.

## Findings

### Brand-migration DB path rewrite omits queue, tab-group, and attention path columns
- Severity: medium
- File: `crates/thegn-core/src/migrate_brand.rs:238`
- How it goes wrong: `PATH_COLUMNS` rewrites `worktrees`, `worktree_disk`, `undo_marks`, and `issue_links`, but not `merge_queue.worktree`, `tab_groups.worktree`, or `session_attention.worktree_path`. A queue row or resumable tab group whose worktree lived under `~/.superzej/worktrees/repo/wt-a` keeps that path after migration while the `worktrees` row is rewritten to `~/.thegn/...`, so queue lookups/sweeps and tab restore point at a vanished directory.
- Suggested fix: add those path-bearing columns to `PATH_COLUMNS` (checking column existence via `pragma_table_info`, since older migrated schemas may lack newer tables/columns).

### Brand-migration DB path rewrite hardcodes `/` and does not match Windows paths
- Severity: medium
- File: `crates/thegn-core/src/migrate_brand.rs:257`
- How it goes wrong: `old_prefix = format!("{old_root}/")` assumes POSIX separators. On Windows `home.join(".superzej").to_string_lossy()` is `C:\Users\u\.superzej`, producing `C:\Users\u\.superzej/`, which never matches cached paths stored with backslashes, so no row is rewritten and no warning is emitted.
- Suggested fix: build both prefixes with `std::path::MAIN_SEPARATOR` (and test under Windows-style path strings through a pure helper).

### Brand-migration cross-filesystem hint only recognizes Linux/macOS EXDEV
- Severity: low
- File: `crates/thegn-core/src/migrate_brand.rs:185`
- How it goes wrong: the manual-move hint checks `e.raw_os_error() == Some(18)`. On Windows a cross-volume rename fails with `ERROR_NOT_SAME_DEVICE` (17), so the user gets the bare move failure without the `mv` guidance.
- Suggested fix: test `e.kind() == std::io::ErrorKind::CrossesDevices` (already used elsewhere in the workspace).

### Prometheus parser accepts trailing garbage after the sample value
- Severity: low
- File: `crates/thegn-core/src/metrics.rs:29`
- How it goes wrong: `parse_sample_line` takes the first token of `rest` as the value and ignores everything after it, so a malformed line such as `m 1 garbage` or `m 1 2 3` is accepted as sample `m=1`; the module contract says malformed lines are ignored and only one optional timestamp is allowed.
- Suggested fix: after the value token, reject more than one remaining token and reject a timestamp token that does not parse as a finite integer/number.

## Checked

- Read `merge_lifecycle.rs`, `merge_queue_view.rs`, `merge_sweep.rs`, `model_credential_consent.rs`, `models.rs`, `msg.rs`, and the call sites in `thegn-host`/`thegn-core` plus relevant docs/specs; all behavior matched the documented decision tables, status tiers, expiry arithmetic, consent policy, timeline merge, and terminal sanitizer. Also reviewed remaining `merge_strategy.rs` JSON/issue-sort paths, `metrics.rs` parser boundaries, and `migrate_brand.rs` busy probe/notice throttle/worktree repair and found them sound.
- No compile uncertainties after the fix pass: the new tests use existing `tempfile`, `Path` joins/writes, and `IsolatedState::with_env`/`root`, and `rename_db_files` keeps its signature and `Vec<String>` return.
- Builds/tests were not run per lane instructions (no cargo/just/nix/rustc). No compile uncertainties noted: `Option::is_none_or` and `OsString::is_empty` are already used in the crate.
- `git diff --check` passed. The prescribed ratchet script reports pre-existing `stale entry` ERRORs across many crates because the extracted justfile lines retain literal `{{...}}` placeholders; no ERROR mentioned the three touched files.
- No OpenSpec/help edits: these fixes restore existing documented behavior.
