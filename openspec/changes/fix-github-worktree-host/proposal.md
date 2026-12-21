# GitHub issue routing and iroh call-home follow-ups

Linear: THE-3438

## Why

A GitHub issues backend anchored to a GitHub Enterprise worktree, with no
host-qualified `--repo` and no `GH_HOST`, let `gh` resolve the repository from
the worktree's git remote (returning enterprise URLs) while the adapter still
expected `github.com`, so every row failed URL admission and the whole list or
read errored. Separately, `create_issue` forwarded blank or multi-line titles
to `gh issue create --title`, while `update_issue` rejected them locally.
The same issue also closes two iroh call-home gaps: a new authenticated
registration left its replaced connection open, and silent pre-auth
connections had no concurrency cap.

## Scope

When no repository or `GH_HOST` names a host and the backend is anchored to a
worktree, derive the expected host from the remote `gh` would pick (a
`gh-resolved` remote, then `upstream`, `github`, `origin`, then the rest),
translating SSH host aliases with `ssh -G` the way `gh` does. github.com and
anything unusable keep the existing default. `create_issue` applies the same
non-empty single-line title check as `update_issue` before spawning `gh`.
Iroh call-home refuses pre-auth connections above its configured pending
handshake limit. A successful registration for an existing sandbox closes the
replaced connection while retaining the new connection.

## Non-goals

Response URLs still never choose their own host; an explicit repository scope
or `GH_HOST` still decides, and an unqualified `--repo` still means github.com.

## Impact

Enterprise worktrees list, search and read issues without setting `GH_HOST`.
Invalid create titles fail with the typed policy error instead of a `gh` error.
