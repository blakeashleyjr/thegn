# Share issue-feed polling across repository worktrees

Issue tracker list results and refresh admission should be scoped to the
focused repository, not to the individual worktree. The existing issue cache
already has a repository-root key; the host refresh path must use it
consistently so a successful poll serves sibling worktrees until the configured
TTL expires.

Issue: THE-2775C.
