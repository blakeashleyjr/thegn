# GitHub issues: admit the worktree remote's host; validate create titles

Linear: THE-3438

## Why

A GitHub issues backend anchored to a GitHub Enterprise worktree, with no
host-qualified `--repo` and no `GH_HOST`, let `gh` resolve the repository from
the worktree's git remote (returning enterprise URLs) while the adapter still
expected `github.com`, so every row failed URL admission and the whole list or
read errored. Separately, `create_issue` forwarded blank or multi-line titles
to `gh issue create --title`, while `update_issue` rejected them locally.

## Scope

When no repository or `GH_HOST` names a host and the backend is anchored to a
worktree, derive the expected host from the remote `gh` would pick (a
`gh-resolved` remote, then `upstream`, `github`, `origin`, then the rest),
translating SSH host aliases with `ssh -G` the way `gh` does. github.com and
anything unusable keep the existing default. `create_issue` applies the same
non-empty single-line title check as `update_issue` before spawning `gh`.

## Non-goals

Response URLs still never choose their own host; an explicit repository scope
or `GH_HOST` still decides, and an unqualified `--repo` still means github.com.

## Impact

Enterprise worktrees list, search and read issues without setting `GH_HOST`.
Invalid create titles fail with the typed policy error instead of a `gh` error.
