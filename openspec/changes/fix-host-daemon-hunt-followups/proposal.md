# Fix thegn-host daemon service hunt follow-ups

## Why

The HUNT-host-50 bug hunt found daemon control-service defects that it did not fix (THE-3426):

- `sessions.wait` resolved a session twice; a session that ended between the two lookups answered
  404 or Conflict instead of `exited`.
- `merge.list` ran git on any caller-supplied path to find its repository, contrary to the rule that
  the control plane never runs git against an unregistered path.
- The shared-layout authority maps (`shared_layouts`, `layout_owners`) were never pruned when a
  session ended, so a long-running daemon grew them without bound.
- `sessions.search` awaited each live actor with no deadline, so one wedged actor hung the request.
- `worktrees.create` ignored a failed registry write, so a caller could get an error (or success)
  for a worktree that existed on disk but not in the registry.

A sixth finding, that `[daemon] input_hold_*` escaped config validation, did not reproduce: the
schema bound is already enforced by strict duration validation and by `config validate`.

## What Changes

- `sessions.wait` resolves the session once and every condition works off that answer.
- `merge.list` resolves the repository root from the registry; an unregistered path reads as an
  empty queue without running git.
- Each shared-layout call drops the authority entries of sessions that have left the live table.
- `sessions.search` bounds each actor round trip, skips an actor that misses it and reports the
  reply as truncated.
- `worktrees.create` treats the registry write as part of the create: a failure rolls the worktree
  back and is reported.
- `worktrees.create` writes the env pin with the registration and lists other incomplete setup in an
  optional `warnings` reply field (THE-5365).

## Impact

- Code: `crates/thegn-host/src/daemon/service.rs`.
- Specs: `control-plane`, `terminal-search`.
