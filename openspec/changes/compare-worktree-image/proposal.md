# Compare a worktree image with its committed version

Add a safe repository boundary for loading the image committed at the active
worktree's HEAD. The baseline is pinned to one commit and one exact tracked
blob, so a later HEAD change can be handled as an explicit refresh.

This change implements the bounded baseline reader only. The paired viewer and
its synchronized controls are tracked as follow-up work until the host preview
surface is wired to this boundary.
