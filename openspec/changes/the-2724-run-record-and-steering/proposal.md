# Record and steer agent runs

Linear: THE-2724

## Why

An agent's work is currently spread across its pane, the worktree diff,
notifications and (for some launches) a dispatch row. There is no durable,
portable record that joins those facts, and the focused-worktree panel cannot
show what the agent did over time. When a run needs intervention, the user
also has no single route to stop it, send it a follow-up, or continue its
current work in an isolated worktree.

## What Changes

- Give each thegn-launched agent run a stable identity and persist a bounded
  run record containing lifecycle and step events, observed commands and test
  results, transcript, diff snapshot, available cost data, and links to its
  worktree and session. Export the record as a versioned bundle that can be
  shared as a file.
- Show the focused worktree's run history and live step timeline in the right
  panel, with transcript and evidence detail available from a selected run.
- Add run actions to the command palette and linked run notifications: stop a
  run, steer it with a user message where its harness supports input, or fork
  its current worktree state into a new worktree.
- Use THE-2714 lifecycle reports as run signals and extend their correlation
  so events attach to the exact run. Missing or unsupported evidence remains
  explicitly unavailable.

## Non-goals

- Uploading bundles to a hosted service or making worktree contents public.
- Treating agent-authored prose as proof that a command or test ran, or
  estimating token or cost values that the provider did not report.
- A general session-replay engine, remote run-control protocol, or automatic
  review and merge of a fork.
- Requiring an agent integration for ordinary worktree, shell, or palette use.

## Impact

- Roadmap: **S 247** (wall-clock runtime), **S 255** (per-agent activity
  timeline), **S 257** (transcript viewer), and **S 258** (session replay).
- Specs: `agent` (run identity, evidence, export and controls), `panel`
  (focused-worktree timeline), and `command-palette` (run actions). Linked
  notifications use existing notification navigation and carry run identity.
- This is a behavior change with durable run metadata and evidence, so it
  requires a SQLite schema migration and `user_version` bump assigned at fold.
