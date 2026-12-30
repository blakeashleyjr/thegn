# Enforce `own_prs_only` before the PR queue merges

Linear THE-4107. The help promises that a pull request you did not author is
never written to, but only agent dispatch checked authorship. With the default
settings, a teammate's queued pull request had auto-merge enabled and its head
branch deleted.

## Scope

- Require fresh forge proof of authorship before a direct merge or auto-merge
  while `own_prs_only` is on, and prove it again just before the forge write.
- Without that proof, leave the entry `ready` with a note to merge it yourself.
- The proof comes from the forge only. Unlike agent dispatch, a merge needs no
  local checkout at the pull request's head.

## Impact

Forges that cannot prove authorship (all but GitHub and GitHub Enterprise) stop
at `ready` while `own_prs_only` is on, which is the default.
