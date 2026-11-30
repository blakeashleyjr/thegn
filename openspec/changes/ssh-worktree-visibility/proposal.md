Linear: THE-2796

# SSH worktree visibility

`env status` currently rejects SSH placements as if they had no remote sandbox,
and `fleet list` only reads provider inventory. Add bounded SSH status facts to
both command surfaces so SSH worktrees are visible at launch. Persisted
last-attach time is not available in the current worktree record and remains a
follow-up.
