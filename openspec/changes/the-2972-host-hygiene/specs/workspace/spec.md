# Worktree pruning deltas

Pruning keeps worktrees referenced by queued or running fleet lanes and by
merge-queue rows. `.thegn/` metadata-only dirt is disposable after canonical
containment validation; Git worktree removal remains non-forced.
`--merged-into A,B` treats a branch as merged when its tip is contained in
either selected base and protects those base branches from removal.
Optional branch deletion uses Git's merged-only check and preserves the branch
if Git cannot prove it is merged.
