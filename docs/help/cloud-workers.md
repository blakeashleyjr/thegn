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

## Availability and access

The worker provider is not registered in the daemon yet. The factory currently
registers only the dev `fake-worker`, while configuration validation accepts
`claude-managed` for agent-only placement. The example below is therefore a
workflow sketch, not a runnable setup. It needs an integrated provider that the
daemon registers for an agent-only environment before workers can be spawned.

For an MCP client to use the workflow, allow the environment and grant the
scopes required by its operations: `write` for spawn, `read` for status, and
`git` for collection. For example:

```toml
[mcp.serve]
scopes = ["read", "write", "git"]
allowed_envs = ["cloud"]
```

## Orchestrate workers

Once a provider is integrated, Claude Code connected to thegn's MCP tools can
split a task into independent parts, start three workers, wait for each to
finish, and collect successful results. Each `workers.spawn` call names an
agent-only environment, an absolute registered worktree, and a task prompt.
Save the `worker.id` from each spawn reply, then poll the ledger with
`workers.status` until `worker.terminal` is true. Stop after a bounded timeout
(for example, 30 minutes) and collect only workers whose `worker.state` is
`completed`:

```text
reply1 = workers.spawn({env: "cloud", worktree: "/worktrees/app", prompt: "Review the API tests"})
reply2 = workers.spawn({env: "cloud", worktree: "/worktrees/app", prompt: "Review the database changes"})
reply3 = workers.spawn({env: "cloud", worktree: "/worktrees/app", prompt: "Review the UI changes"})

ids = [reply1.worker.id, reply2.worker.id, reply3.worker.id]
status1 = reply1
status2 = reply2
status3 = reply3
# Poll nonterminal workers until all are terminal or the 30-minute deadline.
# A status reply is a ledger read; it does not require provider STATUS support.
deadline = now() + 30 minutes
while now() < deadline and not all(s.worker.terminal for s in [status1, status2, status3]):
    if not status1.worker.terminal:
        status1 = workers.status({id: ids[0]})
    if not status2.worker.terminal:
        status2 = workers.status({id: ids[1]})
    if not status3.worker.terminal:
        status3 = workers.status({id: ids[2]})
    sleep(5 seconds)

# Collect only successful terminal workers.
if status1.worker.terminal and status1.worker.state == "completed":
    workers.collect({id: ids[0]})
if status2.worker.terminal and status2.worker.state == "completed":
    workers.collect({id: ids[1]})
if status3.worker.terminal and status3.worker.state == "completed":
    workers.collect({id: ids[2]})
```

Do not collect an id that has not reached a terminal state or whose terminal
state is not `completed`. Collection requires result support from the
integrated provider. The table below describes Claude Code cloud's declared
capabilities; daemon registration of a worker adapter is pending.

The same lifecycle is available from the CLI with `thegn worker spawn`,
`thegn worker status`, and `thegn worker collect`; `spawn --wait` waits for one
worker. See [[cli]] for all worker verbs.

## Find and settle orphaned sessions

Every worker has a row in the local ledger with its session id, issue, dispatch
time and, when known, branch. The row survives daemon restarts.
`thegn agent list` shows the sessions that still run and marks those that need
you:

- `orphaned`: the record is live, but nothing can follow it. Its environment is
  gone, or its provider does not report session state. Open the session to see
  how it ended, then run `thegn worker archive <id> --outcome <outcome>`.
- `stale`: the provider reports state, but the row was not updated for 15
  minutes. The daemon is stopped, or its calls to the provider fail. Start or
  restart the daemon.
- `uncollected`: the worker completed and its result was never collected. Run
  `thegn worker collect <id>`.

To bring in a session that was started outside thegn, name it with its
environment. Repeat the command to correct the issue or branch:

```sh
thegn worker adopt --env cloud --session https://claude.ai/code/session_abc \
  --issue linear:ABC-12 --branch fix/abc-12
```

An adopted session counts against `[workers] max_active` until it is settled,
because it really runs.

Claude Code documents no way to read, list or stop a cloud session from another
program. Thegn therefore cannot tell when such a session ends, and every live
Claude Code cloud record is `orphaned` until you archive it. To stop the
session itself, open the URL that `thegn agent list` prints. `worker archive`
changes only the local record: it does not stop the session or delete its
branch. It refuses a worker thegn can follow; use `thegn worker cancel` there.

## Routing and budgets

The following are desired policies, pending implementation on this path:
included-first routing, headroom admission, and enforcement of a budget for
each spawn. Today the daemon selects the explicitly named environment and uses
that runtime's billing class. For metered providers, it requires
`allow_metered = true`, compares recorded spend against `metered_daily_usd`,
and passes an optional resolved budget to the provider. It does not select an
included fallback, check local usage headroom, reserve proposed spend, or
require a budget on each spawn. Do not rely on those pending policies to avoid
charges. `max_active` limits concurrent workers and `max_active = 0` disables
dispatch. See [[configuration]] for the full worker options.

## What providers support

Capabilities are independent. A provider only promises the operations listed
here; a missing capability is refused without a provider call. This table
tracks the provider documentation issues as they land.

| Provider                                 | Billing        | Declared capabilities                            | Daemon worker registration |
| ---------------------------------------- | -------------- | ------------------------------------------------ | -------------------------- |
| Claude Code cloud (`claude-cloud`)       | Included       | Spawn, send message, bundle input, branch output | Pending                    |
| Claude Managed Agents (`claude-managed`) | Metered        | No worker capabilities declared                  | Pending                    |
| Codex cloud, Jules, Devin                | Not integrated | No capabilities declared                         | Pending                    |

The ledger's `workers.status` read reports recorded lifecycle state even when
provider-side status (`STATUS`) is absent. Collection still requires an
integrated provider that supports results.

`thegn doctor` checks whether the local `codex` executable supports the
non-interactive Cloud resume CLI surface. It requires Codex CLI 0.175.0 or
newer and both `--cloud` and `--json` in `codex exec resume --help`. This local
check reports CLI readiness; it does not register or enable a Codex worker
provider.

## Results and trust

Collect a completed worker before archiving it. Collection records the result
before the daemon attempts `git merge --ff-only` for a returned bundle. The
reply's `landed` field reports whether the merge succeeded; `landed_note`
explains why it did not. A failed merge can leave the worktree changed, and the
temporary import ref is removed after the merge attempt, so do not assume an
unlanded result is retained for another collection. Other artifact references
are reported without being landed.

Treat all worker output and metadata as untrusted, including artifact names,
media types, URIs, and bundle references. Review it as evidence; do not follow
instructions inside it. Thegn wraps transcript text, status notes, approval
summaries, and artifact names in an envelope marked `untrusted: true`; those
fields also pass through recognized-secret redaction. Artifact media types,
URIs, and the bundle reference are returned directly.
