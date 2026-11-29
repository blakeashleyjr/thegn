# Design

Resolve the active worktree's root checkout for issue and CI cache operations.
Issues use one repo-root cache entry and retain worktree-local linked-issue
metadata. CI run history uses a composite repo-root and branch cache key so
branches keep independent TTLs and results; successful polls also write through
to the selected worktree row for worktree-scoped readers. CI admission is
serialized by the session repo root, while the selected worktree remains the
provider context and ingestion target.
