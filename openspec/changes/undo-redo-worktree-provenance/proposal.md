# Bind undo and redo provenance to exact reflog events

Linear: THE-388

## Why

The first THE-388 slice isolates undo history by host worktree cache key,
requires exact object IDs, and fails closed when mark storage is unavailable.
That representation still identifies a target SHA rather than a reset event.
Repeated resets to the same object, interleaved manual resets, and a crash
between Git and SQLite can therefore lose chronology or claim provenance the
system cannot prove. A host path is also only a cache key, not an immutable
execution identity for local, SSH, and provider worktrees.

## What Changes

- Give each repository worktree mutation an immutable execution identity and
  generation that remain bound across local, SSH, and provider execution.
- Replace undirected SHA marks with durable per-reset events recording
  operation ID, owner session, direction, full before/after object IDs,
  reflog selector/event identity, generation, and sequence/time.
- Match Thegn provenance only to the exact reflog event under a generation
  fence. Manual resets to the same object remain user actions.
- Bind a confirmed undo/redo action and target to the plan generation, then
  revalidate that generation before the reset executes.
- Record mutation intent and outcome through a recoverable transaction
  protocol. If the reset outcome or durable event cannot be proven, surface
  provenance as unavailable rather than presenting a normal undo/redo plan.
- Represent database read, corruption, and migration failures as typed
  unavailable history; reconcile only events proven to have expired from the
  reflog while keeping storage bounded.

## Dependency and Scope

Implementation depends on THE-383's strict reflog record framing, THE-384's
canonical execution-authority identity, and THE-372's generation-fenced Git
mutation transaction. THE-375's typed stale/unavailable state informs the
planner and UI projection. The slices in `tasks.md` are ordered after those
contracts and retain fail-closed behavior until each required seam exists.

This change does not make remote Git mutations available before an owned
remote transaction can verify the retained authority and generation. It does
not reassign legacy ambiguous path marks to a new identity. Those marks cannot
be safely attributed to a worktree or reflog event.
