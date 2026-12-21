# THE-3348 snapshot store path and listing behavior

The local hibernation snapshot store needs a stable root across host and CLI
processes, and stray filesystem entries must not block listing valid snapshots.

This change specifies relative directory resolution, malformed state-home
fallback behavior, and safe listing of snapshot directories.
