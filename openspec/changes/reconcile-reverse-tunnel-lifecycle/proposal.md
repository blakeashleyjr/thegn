# Reconcile reverse-tunnel lifecycle on worktree switches

Keep reverse-tunnel ports and their limits aligned with the selected worktree
configuration, including when its resident bridge remains connected. A
supervisor cancellation must also release the host writer and close the exec
transport.

This records the lifecycle behavior delivered for THE-3521 alongside the
existing process-wide reverse-tunnel admission change.
