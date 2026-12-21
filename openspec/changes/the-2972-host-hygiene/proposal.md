# THE-2972: Host hygiene for lane fleets

Prune must account for active fleet and merge-queue ownership, and `.thegn/`
metadata must not force deletion of an otherwise clean worktree. Doctor must
show the process's cgroup CPU placement on Linux and nice level on macOS.

Builder disk listing, reclaim, and admission policy depend on THE-2966 job and
slot ownership facts and remain follow-up work.
