# Add a worktree privacy scrubber

Implement deterministic privacy replacement rules in `thegn-core` and expose
them through `thegn scrub`. The command scopes writes to safe text files in the
current worktree, uses the configured guard to identify candidate files, and
supports a read-only check mode.

The first implementation covers environment and host-derived rules, custom
literal replacements, tracked-file fallback, bounded guard execution, and
atomic file replacement. Lane output hooks remain part of this change and must
be completed before delivery.
