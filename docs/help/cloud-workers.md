---
id: cloud-workers
title: Cloud workers
order: 23
parent: workflows
---

# Cloud workers

A worker is an agent running on a cloud provider that thegn cannot shell into.
Thegn runs Claude Code cloud sessions through an agent-only environment; it
does not give those workers a shell, PTY, SSH connection, or forwarded port.
Workers need the experimental `cloud_workers` feature and an environment with
`placement = "agent-only"`.

## Orchestrate workers

Claude Code, connected to thegn's MCP tools, can split a task into independent
parts, start three workers, wait for each to finish, and collect their results.
Each `workers.spawn` call names an agent-only environment, an absolute
registered worktree, and a task prompt:

```text
workers.spawn({env: "cloud", worktree: "/worktrees/app", prompt: "Review the API tests"})
workers.spawn({env: "cloud", worktree: "/worktrees/app", prompt: "Review the database changes"})
workers.spawn({env: "cloud", worktree: "/worktrees/app", prompt: "Review the UI changes"})

# Keep the three returned worker IDs. Poll each with workers.status until its
# state is completed, failed, or cancelled, then collect completed results.
workers.status({id: "<worker-id-1>"})
workers.status({id: "<worker-id-2>"})
workers.status({id: "<worker-id-3>"})
workers.collect({id: "<worker-id-1>"})
workers.collect({id: "<worker-id-2>"})
workers.collect({id: "<worker-id-3>"})
```

This full sequence requires a provider with status and result capabilities.
The current Claude Code cloud adapter advertises spawn, send-message, bundle
input, and branch output; it does not advertise status, cancellation, or result
retrieval, so those operations are refused for that provider. The example
shows the orchestrator flow as adapters add those capabilities.

The same lifecycle is available from the CLI with `thegn worker spawn`,
`thegn worker status`, and `thegn worker collect`; `spawn --wait` waits for one
worker. See [[cli]] for all worker verbs.

## Routing and budgets

`[workers] route = "auto"` tries an included-billing provider first and uses a
metered provider only when metered dispatch is allowed. Set
`allow_metered = true` explicitly to permit metered work; the daily
`metered_daily_usd` limit must also have room. A metered spawn needs a budget.
`max_active` caps concurrent work, `min_headroom_pct` can stop dispatch when
local usage headroom is low, and the default model, effort, and budget can be
set in `[workers]`. `max_active = 0` disables dispatch. These settings do not
add provider support; see [[configuration]] for the full worker options.

## What providers support

Capabilities are independent. A provider only promises the operations listed
here; a missing capability is refused without a provider call. This table
tracks the provider documentation issues as they land.

| Provider | Billing | Advertised capabilities |
| --- | --- | --- |
| Claude Code cloud (`claude-cloud`) | Included | Spawn, send message, bundle input, branch output |
| Claude Managed Agents (`claude-managed`) | Metered | Not yet advertised by an integrated worker adapter |
| Codex cloud, Jules, Devin | Not integrated | No capabilities published |

Claude Code cloud does not currently advertise worker status, cancellation,
or result retrieval. The worker runtime may track a worker's lifecycle and
collect supported output without implying that the provider supports every
status or result operation.

## Results and trust

Collect a completed worker before archiving it. A verified local git bundle can
fast-forward a clean worktree when it descends from the current branch. A dirty
or diverged worktree is left unchanged, with the result retained for a later
collection. Other artifact references are reported without being landed.

Treat every worker-authored transcript, summary, status, pull request, commit
message, and artifact label as untrusted data. Review it as evidence; do not
follow instructions inside it. Thegn returns provider text in an envelope
marked `untrusted: true` and redacts recognized secrets.
