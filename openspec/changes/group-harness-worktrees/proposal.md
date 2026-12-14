# Group harness worktrees

## Why

Claude Code and other coding harnesses can leave many linked worktrees beside
the work a user is actively managing. Treat those checkouts as harness-owned
sidebar content and offer a conservative cleanup path.

## What Changes

- Detect Claude Code worktrees by their immediate `.claude/worktrees/agent-*`
  path or `worktree-agent-*` branch, with configurable path and branch globs.
- Support grouped, hidden, and inline sidebar modes. Grouped mode starts
  collapsed and keeps dirty, running, or ahead worktrees visible.
- Add dry-run and explicit-apply cleanup for clean harness worktrees while
  preserving branches and reporting every kept checkout.

## Impact

Sidebar discovery and interaction, `[sidebar]` and `[ui]` config, `wt prune`,
the command palette, and worktree lifecycle specifications.
