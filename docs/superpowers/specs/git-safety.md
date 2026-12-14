# Git safety: how thegn avoids `.git/config` pollution

## Threat model

thegn is a multi-worktree IDE. Git worktrees **share one `.git`**: a linked
worktree's `.git` is a _file_ (`gitdir: <canonical>/.git/worktrees/<name>`), and
all worktrees write the same `<canonical>/.git/{config,objects,refs}`. Each
worktree's interactive process can run sandboxed (podman → docker → bwrap →
none), and thegn can run several agents at once.

Two failure modes have bitten us repeatedly:

1. **`core.worktree` pollution.** A git command that runs with an inherited
   `GIT_DIR`/`GIT_WORK_TREE` pointing at the shared `.git` (e.g. a process
   launched from a git hook, or an in-sandbox agent that `export GIT_DIR=…`)
   writes a stray `core.worktree` (or `user.*`) into the _shared_ `.git/config`.
   Git then silently retargets **every** operation on the main checkout at the
   wrong worktree — phantom whole-repo diffs, "the changes pane shows another
   worktree", a merge that "diverges". `git config --get/--unset` themselves
   abort (`fatal: Invalid path`) once the value points at a missing dir.
2. **Concurrent-agent races.** Multiple thegn/agent processes mutating the same
   `.git` at once (two `git worktree add`, two commits to `main`) clobber the
   shared index/refs or thrash the branch.

## The rule

**All git goes through `thegn_core::util::git_cmd` or `GitLoc`.** Both build
`git -C <dir>` with `GIT_ENV_VARS` scrubbed. Raw `Command::new("git")` is
forbidden everywhere except the one builder in `util.rs` — `just lint` enforces
this with a grep guardrail.

## The layered defense (`crates/thegn-core/src/util.rs` unless noted)

1. **Process env scrub** — `scrub_git_env()` at the top of `main()`
   (`thegn-host/src/main.rs`) removes `GIT_ENV_VARS` before any thread spawns,
   so nothing thegn launches inherits a poisoned git env.
2. **Per-invocation scrub** — `git_cmd(dir)` and the `GitLoc` local builders
   (`remote.rs` `git_command`/`git_command_env`/`sh_command`) `env_remove` the
   same vars on every git/custom-command invocation — robust even if the process
   env is dirty.
3. **Self-heal** — `heal_main_checkout_worktree()` surgically strips a stray
   `core.worktree` from a _main checkout's_ `.git/config` (text edit, because git
   can't read a config whose `core.worktree` is invalid). Runs at startup over
   cwd + session worktrees + the `--git-common-dir` parent (the canonical
   checkout, even when launched from a linked worktree), and again on each
   worktree switch (off-thread) so mid-session pollution by another agent heals.
4. **Sandbox: read-only shared `.git/config`** — `sandbox.rs` mounts
   `<git-common>/config` read-only on top of the writable `.git` (bwrap
   `--ro-bind`, OCI `:ro`, systemd `ReadOnlyPaths`). Objects/refs/index and the
   per-worktree `worktrees/<name>/config` stay writable, so commits work, but no
   sandboxed process can write the shared config. _Tradeoff:_ legitimate
   `git config`/`git remote add` from **inside a sandbox** fails by design.
5. **Sandbox: GIT\_\* env strip** — the sandbox `env_block` carries `GIT_ENV_VARS`,
   so the wrapped script `unset`s them before the shell/agent runs (bwrap/systemd
   inherit the host env; OCI already passes only a whitelist).
6. **Cross-process git lock** — `try_lock_git_mutations{,_within}` and
   `begin_git_mutation(worktree, wait)` take a fallible lock on the Git common
   directory. `try_lock_git_mutations` uses blocking `File::lock` on Unix;
   `try_lock_git_mutations_within` and `begin_git_mutation` bound contention
   waits. The lock is advisory, released on Drop or process death, and required
   local mutations fail closed when acquisition or repository identity
   validation fails. `begin_git_mutation` is reentrant on the owning thread so
   nested helpers share the outer transaction. Local svc write runners and
   worktree lifecycle helpers use this lock; remote writes are refused until an
   authority-side transaction with generation verification is available.
   Ordinary Git processes do not honor this advisory lock, so ref
   compare-and-swap and operation-specific identity checks remain necessary.

## Integration transaction

The selected-fold entrypoint in `thegn-host/src/integrate_persistence.rs`
acquires the repository transaction before pre-fold observations and keeps it
through candidate snapshotting, gate worktree preparation/execution/cleanup,
source and target revalidation, ref compare-and-swap publication, target
checkout resync, and queue projection. The single-branch landing path used by
`thegn land` and queue drain also acquires the transaction before local plan
reads and holds it through gate work, publication, cleanup, and resync.
Cancellation and lock timeout abort before fold work starts. Nested local
mutation helpers reuse the held transaction.

Gate preparation does not run repository-wide `git worktree prune` or force
recreate a stale registration. A temporary gate worktree and its registration
are removed during cleanup. A reused gate worktree intentionally survives
`Workspace::cleanup`; a stale or unverifiable registration is preserved for
repair. The transaction coordinates Thegn processes; ordinary Git still
cannot honor it. The ref compare-and-swap fences target/source ref movement,
but it does not prove preservation against every concurrent index, worktree,
sequencer, or scratch-state mutation.

The transaction begins after callers discover and select candidates (and, for
the CLI, after confirmation). Selected identities are revalidated before dirty
snapshots, and publication revalidates history and refs. This does not establish
that confirmation is bound to an immutable plan across every candidate or
queue-state change. Cross-process ordinary-Git races, transaction-step recovery
under fault injection, Windows reparse behavior, and authority-side remote
serialization still need dedicated acceptance evidence.

## Operational guidance (the part code can't enforce)

- **Each agent works in its own worktree.** Do **not** run multiple agents
  driving git against the canonical checkout — that is what triggers the races
  and pollution. Funnel merges to `main` through one actor.
- **Restart thegn after a rebuild.** A live _old_ binary keeps re-polluting on
  every commit; the fixes (and the startup heal) only take effect once the new
  binary is running and stale agents are stopped.
- Tests run git hermetically (`git_cmd` + `GIT_CONFIG_GLOBAL=/dev/null` + a temp
  `HOME`); never add a test that runs git in the real repo.

See the `thegn-gitconfig-pollution` history for the incident this hardens.
