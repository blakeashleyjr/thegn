# MCP state output scope and shape

## Why

THE-2942: MCP state reads need to stay inside the serving worktree, return stable and redacted JSON, report bounded results without changing tool payload paths, and preserve typed fetch failures.

## What Changes

- Scope applicable reads and session output access to the serving worktree while retaining the worktree inventory exception and authorized writes.
- Redact credentials from both textual and ANSI terminal snapshots.
- Bound oversized MCP state output by trimming complete response units while retaining JSON shape and types.
- Preserve stable control error classes in JSON-RPC failures and clarify unknown versus policy-hidden tool errors.

## Out of scope

- Changing control API authorization policy or session lifecycle behavior.
- Changing the Lead's daemon-authorized write paths.
