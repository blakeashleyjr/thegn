# Let device policies fence by workspace

Linear: THE-4214

## Why

Phone policies currently name exact worktree paths. New lane and agent worktrees
under the same repository are invisible until the phone is paired again.

## What changes

- Device policies may name exact workspace (repository root) paths.
- On device authentication, registered worktrees whose stored repo root exactly
  matches a policy workspace are added to the effective worktree allowlist.
- `thegn pair phone` accepts repeatable `--workspace` values and still requires
  at least one worktree or workspace.

## Security boundary

Workspace membership comes only from the daemon's worktree registry. Paths are
compared exactly after trailing slashes are removed; no prefix matching or path
canonicalization is performed. A registry lookup failure keeps only explicit
worktree entries.
