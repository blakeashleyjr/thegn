# Share issue-feed polling across repository worktrees

Issue tracker lists and CI run history should be scoped to the focused
repository, not to the individual worktree. Issue results share one repo-root
entry. CI results use repo-root plus branch keys so the same branch poll serves
sibling worktrees while different branches retain independent results and TTLs.

Issue: THE-2775C.
