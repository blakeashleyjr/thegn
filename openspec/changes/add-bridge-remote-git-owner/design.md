# Design

The host resolves the worktree through the existing placement registry and
selects the already authenticated bridge for that route. `git.owner.acquire`
inspects Git's canonical `GitWorktreeIdentity`, verifies the requested
registered path, takes `thegn-git.lock` with a bounded wait, and inspects again.
The owner retains the acquired lock path and the filesystem identity captured
from the held lock handle itself, so a replacement during acquisition cannot
become the recorded identity. The response carries an opaque connection-scoped
capability, canonical path, and `WorktreeGeneration` derived from the Git admin
instance stamp.

`git.owner.verify` re-inspects the retained canonical path and compares the
full identity, including generation, then checks the retained lock path without
following symlinks against the held-handle identity. A missing lock file, a
replacement inode at the lock path, any symlink substitution (including one
resolving to the held inode), or an identity query that cannot establish a match
fails admission. Missing, released, sibling, replaced, or stale records fail
before a caller can dispatch a mutation. Release removes the record and drops
the RAII lock. Bridge disconnect clears all records, so crash teardown releases
the advisory lock automatically.

Acquire holds the connection's owner table only to reserve the single owner
slot and, later, to install the result. The Git inspections and the bounded
lock wait run with the table unlocked and poll the connection's cancel flag, so
disconnect teardown (cancel, then clear) never queues behind a contended
repository; install rechecks cancel and the closed flag under the table lock.

Owner RPCs run on the bridge's bounded worker lane. They are typed owner
operations only; the generic `exec` surface is unchanged. The end-to-end remote
Git mutation proof remains with the parent transaction issue.
