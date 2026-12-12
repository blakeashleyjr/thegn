# Reap interactive sessions when removing an SSH worktree

Removing an SSH placed worktree must stop interactive sessions that outlive
their local SSH clients. The remote `dtach` socket must be removed as well, so a
later worktree cannot attach to a stale shell. Cleanup runs before remote files
are removed, is idempotent, and is bounded and best-effort when the host cannot
be reached.

The non-TTY `wt rm` refusal already exits non-zero on the base branch.
