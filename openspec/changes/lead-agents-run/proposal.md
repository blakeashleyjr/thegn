# Lead agents.run

Linear: THE-4051.

## Why

The Lead could not start a lane for an issue that has no worktree.
Worktree creation is refused to it, and `agents.run` was refused over its scoped token because the MCP
process, not the daemon, wrote the roster row.

## What Changes

`agents.run` gains a control route, `POST /v1/agents/run`, that only the Lead's token may use.
The Lead names an issue, a registered repo and either a registered worktree or `new_worktree: true`,
with an optional stage and agent.
The daemon refuses any other field, charges the automation lane budget, and starts the lane on the
same path as `pipeline.start`.
The Lead's MCP server lists `agents_run` and forwards it to that route.

Create hooks keep the policy of `pipeline.start` and `thegn wt new`: owner-configured hooks run, and a
repo's own hooks run only once that repo is trusted.
The Lead cannot supply or change a hook.

Not included: a Lead-supplied prompt, base branch, placement or environment.
`agent.dispatch` stays refused over a scoped token.
