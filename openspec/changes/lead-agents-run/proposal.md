# Lead agents.run

Linear: THE-4051.

## Why

The Lead could not start a lane for an issue that has no worktree.
Worktree creation is refused to it, and `agents.run` was refused over its scoped token because the MCP
process, not the daemon, wrote the roster row.

## What Changes

`agents.run` gains a control route, `POST /v1/agents/run`, that only the Lead's token may use.
The Lead names an issue, a registered repo and either a registered worktree or `new_worktree: true`,
with an optional stage, agent and prompt.
The prompt is at most 64 KiB, follows the stage's own prompt and is never logged.
The daemon refuses any other field, an unknown agent, and an issue that autopilot is working on.
It charges the automation lane budget and starts the lane on the same path as `pipeline.start`.
The Lead's MCP server lists `agents_run` and forwards it to that route.

The daemon's confinement check refused every environment variable on a Lead-ruled open, including the
ones a stage dispatch uses to name its roster row, so no such stage could start.
It now accepts exactly those variables on a stage launch, and still refuses any other.

The new worktree is created without running any hook: no configured or repo `pre_create` or
`post_create` hook, and none of Git's own hooks.
Create hooks run on the host, outside the sandbox, and no owner asked for this worktree.
`pipeline.start` and `thegn wt new` still run them.

## Narrower than the issue

THE-4051 also describes a base branch and a placement for the new worktree.
Both are refused here: a new worktree starts from the repo's default base, and the stage's
environment decides where it runs.
A follow-up issue is needed for them.
`exec_env` is refused too; the Lead starts a cloud worker with `workers.spawn`.
`agent.dispatch` stays refused over a scoped token.
