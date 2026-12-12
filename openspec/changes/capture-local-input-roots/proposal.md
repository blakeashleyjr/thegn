# Capture verified local input roots

## Why

Local command admission needs a reproducible root for a dirty developer
worktree. Capturing must not expose protected credentials or accept a mixed
tree when files change during the read.

## What changes

- Add a Git-aware capture API to `thegn-cas` that builds canonical directory
  objects and verifies their content digests.
- Capture tracked edits, deletions, executable bits, eligible untracked files,
  and safe relative symlinks while honoring Git and explicit exclusions.
- Reject unsafe or unresolved symlink chains and report concurrent input
  changes so callers can retry.

## Impact

This change provides the local immutable root construction primitive described
in `docs/rfcs/job-spec-v0.md`. Durable pin publication and attempt isolation
remain separate integration work.
