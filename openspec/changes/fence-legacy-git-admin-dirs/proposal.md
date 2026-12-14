# Fence sibling worktree and submodule git dirs on the legacy binds

## Why

The legacy git binds (every remote placement, and the `mode = "full"`
structural fallback: main checkout, detached HEAD, top-level branch) give the
sandbox the whole git common dir read-write and pin only the current
worktree's control files. Other worktrees' admin dirs
(`<common>/worktrees/<sibling>/`) and submodule git dirs
(`<common>/modules/<sub>/`) stayed writable, so a sandbox could repoint a
sibling's `commondir` at a planted common dir, or write a submodule's `config`
or `hooks/`, and have host git run it in that sibling worktree or submodule
(THE-3653). The `commit-only` family was not affected: its common dir is
read-only with only the current admin dir carved out.

## What Changes

- `git_policy::shared_admin_fences` names `<common>/worktrees` and
  `<common>/modules`. `legacy_git_mounts` binds both read-only after the
  writable common dir, re-opens only the current worktree's admin dir
  (`<common>/worktrees/<name>`) read-write, then appends the control pins as
  before.
- Locally a missing fence dir is created; a symlinked or non-directory one
  fails closed (common dir and admin dir read-only). Remote placements create a
  missing one over the remote exec, drop one that still cannot be created, and
  fail closed on a symlinked one.
- systemd emits `ReadWritePaths=` for a writable mount nested under any
  read-only mount it lowers to `ReadOnlyPaths=`, so the re-opened admin dir
  wins over the `worktrees/` fence.

## Impact

- Code: `thegn-core` `config_sandbox::git_policy`, `sandbox`.
- Docs: `docs/help/sandbox-backends.md` ("Git write policy").
- Behaviour: under the legacy binds a sandbox can no longer run
  `git worktree add/prune` or update submodules of a main checkout.
- Residual: the current linked worktree's own `<admin>/modules/` stays
  writable (as in `commit-only`, whose residuals already require host git in a
  sandboxed worktree to ignore submodules); a remote fence dir that cannot be
  created is not bound.
