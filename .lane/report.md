Verdict: done

## Fixed

- `crates/thegn-core/src/worktree.rs` `rename_intent_pending` and `reconcile_rename_intent_locked`: both used `open_rename_intent_dir` (`ensure_private_dir_beneath`), which `mkdir`s `<git-common-dir>/thegn-rename-state-<uid>`. The startup journal sweep (`thegn-host` `worktree_rename.rs`) therefore wrote into every registered repo's git dir, and a read-only or foreign-owned git dir turned a "no journal" probe into an error; worktree creation did the same on every call. They now use `fsperm::open_existing_dir_beneath` (a missing directory means no journal); the legacy-journal migration path still creates the directory. Review fix pass: when the directory exists, reconcile re-opens it via `open_rename_intent_dir`, which fchmods the held directory to 0700 before reading or migrating (keeps the owner-only requirement of `openspec/specs/workspace/spec.md:366-379`) and errors if that fails; the probe stays stat-only. The `create_reconciles_malformed_journal_refuses` fixture now creates the private directory itself via `open_rename_intent_dir`. New test `reconcile_tightens_a_non_private_state_directory_before_reading` covers a 0777 state directory for successful and failed (journal retained) recovery. Test: `rename_intent_pending_does_not_create_the_state_directory` (fails before: the directory exists after the probe).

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

### `AddError.branch_created` is false after a verified checkout removal when branch deletion fails
- Severity: low
- `crates/thegn-core/src/worktree.rs:1545-1571`
- Only one case is a confirmed leak: `read-tree` fails, the checkout removal is generation-verified and succeeds, but deleting the branch this attempt created then fails. The branch is left behind while `branch_created` is `false`. `cleanup.is_err()` also covers failing to take the mutation lock and the registration-generation mismatch; in the mismatch case another operation may have removed the worktree and recreated the branch, so reporting `branch_created: true` there would let host rollback (`worktree_lifecycle.rs:2323-2352`, `:2425-2432`) delete a replacement branch. Do not use `!branch_preexisted && cleanup.is_err()`.
- Fix: return a lock-held, identity-checked rollback outcome that separates a verified residual branch (set `branch_created: true`) from unknown or replaced state (leave it `false` and report the state).

## Checked

`wt_batch.rs` (BOM, CRLF, duplicates, limit), `worktree_suppress.rs` (key derivation, batch parity, transactional close/reopen), `worktree.rs` identity inspection and parsing, `BranchSet`/`dedupe`/branch naming, default/base resolution, checkout path allocation, exclude-file append, remove/`git_destructive` retry, removal refusal, and rename journal/rollback.

Not run: the lint ratchet script (the sandbox here refused the command), no cargo. Nothing in the diff touches config keys, help pages, `cfg` sites or docs, so no ratchet entries were expected.
