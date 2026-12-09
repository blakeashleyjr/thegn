# Account-qualified tracker commands

## Why

THE-3038: two configured Linear accounts can own colliding issue keys, but
worktree creation, plain session tracking, agent tracking, and generic issue
writes need a way to preserve the selected account.

## What Changes

- `wt new --from-issue` accepts `--account`, resolves a unique Linear team
  prefix only after successful checks of every eligible account, and persists
  the selected `IssueRef` with the worktree link.
- `session open --track` and `agent run --track` accept `--account` and include
  it in roster identity while preserving id-only identity when omitted.
- Generic `issues.comment` and `issues.update` calls route declared `account`
  and `repo` parameters through the query string on POST.

## Out of scope

- Changing issue account configuration or tracker authentication.
- Changing tracker behavior outside these CLI and control API entry points.
