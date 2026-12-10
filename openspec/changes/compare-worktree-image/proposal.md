# Compare a worktree image with its committed version

Add a safe repository boundary and a host preview workflow for comparing an
image in the active worktree with the blob committed at its HEAD. The baseline
is pinned to one commit and one exact tracked blob, so a later HEAD change can
be handled as an explicit refresh. Both sides use synchronized viewport
transforms, and live file updates affect only the working-copy image.

The reader rejects Git discovery that resolves above the authorized worktree,
does not expose partial oversized blob output, and is intended to be called
from the bounded preview worker. Terminal verification remains outstanding.
