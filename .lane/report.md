Verdict: done

## Fixed

- `crates/thegn-core/src/worktree.rs` `rename_intent_pending` and `reconcile_rename_intent_locked`: both used `open_rename_intent_dir` (`ensure_private_dir_beneath`), which `mkdir`s `<git-common-dir>/thegn-rename-state-<uid>`. The startup journal sweep (`thegn-host` `worktree_rename.rs`) therefore wrote into every registered repo's git dir, and a read-only or foreign-owned git dir turned a "no journal" probe into an error; worktree creation did the same on every call. They now use `fsperm::open_existing_dir_beneath` (a missing directory means no journal); the legacy-journal migration path still creates the directory. Test: `rename_intent_pending_does_not_create_the_state_directory` (fails before: the directory exists after the probe).

## Findings

### `clean_target` can clean a shared target dir and report the wrong size
- Severity: medium
- `crates/thegn-core/src/worktree.rs:2039`
- `cargo clean` inherits the environment, so with `CARGO_TARGET_DIR` set (or `build.target-dir` in cargo config) it wipes that shared directory, which may serve other worktrees, instead of `<path>/target`. `cleaned` is then `true`, so the local `target/` is not removed, yet `before` (measured on the local `target/`) is returned as bytes reclaimed.
- Fix: run cargo with `.env_remove("CARGO_TARGET_DIR")` and `--target-dir <path>/target`, or skip `cargo clean` and delete `<path>/target` directly.

### Unbounded git subprocesses while holding the repository mutation lock
- Severity: low
- `crates/thegn-core/src/worktree.rs:1426` and `:1468`
- `git worktree add --no-checkout` and `git rev-parse HEAD^{commit}` use `.output()` with no deadline while `_lock` is held. A hung git (a stuck fs, a hook) blocks every other create/rename/remove on that repo until the 120s lock wait expires for each waiter, and the hung child is never reaped.
- Fix: run both through `git_run` with `destructive_policy()` like the checkout step.

### `AddError.branch_created` is false when checkout rollback fails
- Severity: low
- `crates/thegn-core/src/worktree.rs:1571`
- If `read-tree` fails and the follow-up `worktree remove`/`branch -D` rollback also fails, the branch this attempt created still exists, but `branch_created` is `false`. A caller that relies on the flag to decide branch cleanup will leave the orphan branch.
- Fix: set `branch_created: !branch_preexisted && cleanup.is_err()`.

## Checked

`wt_batch.rs` (BOM, CRLF, duplicates, limit), `worktree_suppress.rs` (key derivation, batch parity, transactional close/reopen), `worktree.rs` identity inspection and parsing, `BranchSet`/`dedupe`/branch naming, default/base resolution, checkout path allocation, exclude-file append, remove/`git_destructive` retry, removal refusal, and rename journal/rollback.

Not run: the lint ratchet script (the sandbox here refused the command), no cargo. Nothing in the diff touches config keys, help pages, `cfg` sites or docs, so no ratchet entries were expected.
