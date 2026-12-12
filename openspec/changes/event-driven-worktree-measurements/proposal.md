# Make worktree measurement lanes event-driven

Linear: THE-2379

## Why

The background LOC and disk lanes perform recurring work even when tracked
worktrees have not changed. Large worktrees make both full-tree scans costly.

## What changes

- LOC is counted on first sight and when the watched worktree's Git/filesystem
  state changes; unchanged cached reports are retained.
- Disk sizes are refreshed on a filesystem-change signal, with a ten-minute
  quiet backoff for sentinel misses.
- The startup scan and displayed cached results remain unchanged.

## Impact

- No config keys, defaults, or rendered UI change.
- Measurement I/O remains on the background lanes.
