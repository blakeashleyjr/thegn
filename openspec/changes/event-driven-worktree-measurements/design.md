# Design — event-driven worktree measurements

The existing active-worktree diff watcher is the change source. It already
filters filesystem events to changes that can affect Git status, and it sends
the LOC watch request. The same accepted event also signals the disk lane.

LOC's startup kick examines cached background paths once per process. Its
existing Git-state sentinel avoids tokei when the cached report remains valid.
After that pass, only a watcher event or worktree lifecycle kick can schedule
work. A watcher event recounts the active path after the existing debounce.

Disk's startup and lifecycle kicks remain. Watch events select only the active
path. A ten-minute ticker backoff covers sentinel misses, and the lazy gate
walks only if the path changed or the last real walk is at least ten minutes
old. No 15-second pump remains.

The scanner and watcher remain off the event loop for filesystem and Git work.
