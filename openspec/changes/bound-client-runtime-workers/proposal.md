# Bound the interactive client runtime workers

Linear: THE-3057

## Why

The interactive host uses a Tokio multi-thread runtime for I/O-bound terminal
work. Its worker and blocking-pool ceilings must remain explicit and small, and
long-lived supervisors must not occupy shared Tokio blocking workers.

## What changes

- The client runtime is capped at four async workers and eight blocking
  workers, for a maximum of twelve Tokio runtime threads.
- Long-lived clone and CI detail supervisors use named native threads.
- Clipboard paste admission is single-flight and clipboard helper reads have a
  fixed deadline.
- Runtime worker sizing is guarded at the production builder site.

## Impact

- No user configuration, stored format, CLI verb, or help surface changes.
- `docs/runtime-workers.md` records the updated client runtime budget.
