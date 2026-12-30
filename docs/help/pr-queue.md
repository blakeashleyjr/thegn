---
id: pr-queue
title: PR queue
parent: workflows
order: 3
contexts: [panel:prq#watching]
actions: [open-pr-queue, pr-queue-add, pr-queue-refresh, pr-review-task-handle]
---

# PR queue

The merge queue's counterpart for a **shared** repo. Where the merge
queue folds local branches onto a local target, the PR queue watches
**pull requests** on the forge: it polls each queued PR, works out what
is blocking it, optionally hands that blocker to an agent, and lets the
PR merge once it is green.

Off by default — this is the one part of the shell that makes network
_writes_. Turn it on with `[pr_queue] enabled = true`.

## Queueing

`a` in the _prq_ section queues the current worktree's pull request;
`thegn pr queue add` does the same from a shell, and
`thegn pr queue add --pr 42` queues one by number. A PR queued by number
has no worktree — it is watched and displayed, but an agent has nowhere
to work, so the row says `(no worktree)` and asks for a human instead of
going quiet. The `a` key and the CLI both refuse to queue in a repository whose own
`[workspace.<slug>.pr_queue] enabled = false` turns the queue off.

Queueing is explicit by default: thegn does not watch every PR on the forge.
Set `auto_enqueue = "worktree"` if you would rather every PR you open from a
worktree be queued.

The add command stores the forge PR URL and checks that later fetches
still identify the same repository and PR number before refreshing reviews,
merging, rerunning checks, or launching an agent. On upgrade, older active rows
have no recorded identity and are held for a human; re-add the PR with
`thegn pr queue add --pr 42` to verify and bind it.

Press `r` on a settled row to re-verify it with the forge selected from the
repository root. For a row without a recorded identity, this binds the verified
PR URL and starts watching again. If the fetched PR does not match a bound
identity or forge, re-watch is refused. Use `thegn pr queue rebind --pr 42` to
verify and rebind it, with
`--worktree <path>` or `--no-worktree` to set its checkout. Adding a row whose
checkout changed is refused and names this rebind command.

## What blocks a PR

Each pass classifies one blocker, most actionable first:

- **draft** — yours to mark ready; thegn won't touch it.
- **CI failing** — the named checks went red.
- **conflict** — it conflicts with, or has fallen behind, its base.
- **changes requested** — a reviewer wants something.
- **awaiting review** — nobody has looked yet. This is the normal
  resting state of a healthy PR, so it is amber, never red.

Checks still running are just "not yet", and never mask a failure that
is already visible.

## Merging

When a PR passes every gate, the default hands the merge to the **forge**:

```toml
[pr_queue]
merge_mode = "auto_merge"   # the forge merges it, under ITS rules
merge_method = "squash"
require_approval = true
require_checks = true
```

That default is the point. Branch protection, required reviews, and any
server-side merge queue stay authoritative, so thegn's view of "ready"
can never race a rule it cannot see. `merge_mode = "thegn"` merges
directly when thegn's own gates pass; `"ready"` never merges and just
tells you.
Normal config admission rejects a `merge_mode` value thegn does not recognise
before the queue runs. Tolerant internal loads warn and treat an unknown value
as `"ready"`, so a typo never turns on merging.

A draft is never merged, and neither is a PR without its approval when
`require_approval` is set. Before merging, rerunning checks, or waking an agent,
thegn re-attests the row identity, PR head, and bound checkout. A merge is pinned
to the head it evaluated; if the head moved, the row returns to watching with
`head moved from <old> to <new> before the merge; refreshing`. A forge that
cannot pin the head refuses the merge. The row is held `needs_human` with
"this forge cannot fence a merge to the reviewed head (`merge_expected_head`);
merge it yourself or enable a forge that can", before re-attestation or a
`merging` status write, so no merge is requested. Drain counts merged, merge
requested (waiting for forge confirmation), and auto-merge armed separately.
If a later poll confirms a requested merge at the same head, the row records
`merged (confirmed on a later poll)` and the drain counts it as merged. A merge
at a different head, or one not requested by thegn, is recorded as merged on
the forge but is not counted as a thegn merge. Server merge-queue acceptance
appears under `queued`; an ambiguous response appears under `merge_unknown`.
Neither is included in `merged`, which contains confirmed completions only.
If the PR was closed without merging while the request ran, the row is recorded
`closed` ("closed on the forge without merging") and `thegn pr merge` reports
that nothing was merged. A row another task holds `needs_human` after the pass
read it receives no merge, rerun or agent; its hold reason is kept.

Before a merge, CI rerun or agent dispatch, the PR queue re-attests a bound
checkout and distinguishes a missing checkout from one Git could not read. A
missing or non-worktree checkout refuses the effect with
`queued checkout is missing or no longer a Git worktree` (this includes a Git
read that exits non-zero); a timed-out or otherwise unreadable read says
`queued checkout could not be read (<reason>)` (or `queued checkout branch could
not be read (<reason>)`). Both
messages include `thegn pr queue rebind --pr N`. An unreadable branch on agent
dispatch is held for human review and shown as
`unknown (could not be read: <reason>)`.

`thegn doctor` notes this in the Providers list when a forge can merge but
cannot fence that merge to the reviewed head: the PR queue holds merges for
that forge, which you must merge yourself.

## The agent

Point it at an agent the same way the [[merge-queue]] does — an
`[[agents]]` name, or a full command:

```toml
[pr_queue]
agent = "claude"
watch = ["ci", "conflict", "review"]   # which blockers may wake it
agent_max_attempts = 2
```

A blocker class left out of `watch` is still tracked and displayed; it
just never gets an agent. A misspelled `watch` entry is rejected when the
configuration is admitted, including in a workspace overlay, and
`thegn config validate` names the unknown value. With no agent configured,
everything is reported and nothing is written.

The built-in prompts are the **inverse** of the merge queue's: the agent
_must_ push (that is the only way a PR advances) but must never merge,
close, approve, or call the forge to resolve a review thread. The verified
review-task lifecycle below owns any reply and resolution. Override prompts
per kind under `[pr_queue.prompts]`; keep those rules if you do.

Before waking an agent on a red build thegn re-runs the failed checks
once, since plenty of red CI is a flake.

When the CI cache has failed-job logs captured for the PR's current head
commit, the CI-failure prompt includes a redacted excerpt for each job,
windowed from 20 lines before its first recognised failure (or its last lines
when no failure is recognised), newest run first, with 16 KiB total. If no
cached log matches that head, the prompt lists the failing-check links as
before.

Each PR-agent run holds a durable per-PR lease, so the PR queue and CI autofix cannot run two agents on the same PR at once; each admitted run spends exactly one attempt. A second dispatcher is refused while the lease is live. If thegn exits mid-run, the lease lapses within five minutes; the next PR-queue or CI-autofix pass clears the stale claim, notes that the previous agent's outcome is unknown, and may dispatch again. The attempt that run consumed stays spent.

On native Windows, headless agent handoffs are rejected before activation or
attempt accounting. CI, conflict, and review work stays held for a human; the
queue does not dispatch an agent or spend an attempt for these handoffs. PR
queue rows show the `unsupported_headless_platform` capability code in the
sidebar and JSON output, and `pr queue status` reports their count. A
human-triggered CI autofix action reports the same code in its result, and
automatic CI autofix records it in the notification.

When pre-effect re-attestation observes a live PR-agent lease, that merge, re-run or agent dispatch is skipped without changing the row's status, and the pass reports it as `agent_running`, not `needs_human`.

If thegn cannot confirm a running PR agent's lease before it expires, it stops
the agent and reports that the next refresh re-evaluates the row.
CI autofix reports the same lost-lease condition when it stops its PR agent.
CI autofix acts on the one active queue row for the failing worktree: merged or
closed rows for the same checkout are ignored, and when two or more active rows
share the worktree it holds with a notification naming them until the stale
ones are removed with `thegn pr queue rm`.
After an own-PR agent in the PR queue or CI autofix returns, thegn re-reads the
PR and checks its author, forge account, repository and head before recording a
push or updating the row. If the author, account or repository changed, the
head moved to anything other than the agent's own push, or any of them cannot
be verified, the row is held as `needs_human`. CI autofix also re-reads the
worktree HEAD after admission and just before starting the agent; if it moved or
cannot be read while the admission lease is still current, the agent is not
started and the row is held as `needs_human`. The attempt is refunded when
possible; if the refund fails, the notification says so. If the lease was lost,
the row is left for the next refresh to re-evaluate.

## Review comment tasks

An explicitly queued row whose `watch` includes `"review"` gets one durable
task for each unresolved review thread. The task is derived from THE-27's
complete cached review snapshot, carries the thread anchor and comments in a
bounded prompt, and uses the currently configured `[pr_queue] agent` role and
`[pr_queue.prompts].review`. A later comment changes the revision and updates
the same thread-keyed task instead of creating a duplicate. The revision
tracks the newest 64 thread comments, including their IDs, so edits and
delete-plus-add changes near the end of a long thread are detected. A thread
someone resolves on the forge marks its task done; un-resolving it queues the
task again. A thread the forge no longer reports at all (deleted, or dropped
by a force-push) also marks its task done, but only when the forge returns a
valid complete thread list.

Tasks appear under their PR with role, status, and revision. Select a queued
task and press `h` (**handle**), or choose `pr-review-task-handle` / “PR review
task: handle queued” in the palette. Refresh only creates or revises roster
tasks; it never launches their agents automatically.
If the platform has no headless runner, the action reports the typed
`unsupported_headless_platform` hold and reason. The task stays queued, and its
row displays the hold until the next model refresh.

Handling runs the saved prompt off the event loop with the configured role.
An agent exit alone is not success: thegn verifies that the PR head moved from
the task's baseline, that the remote head exactly matches the task worktree's
local head, that the task revision did not change, and that the provider still
reports the thread unresolved. Only then may the forge provider post a bounded
audit reply and resolve the thread.

If the provider cannot resolve review threads, authentication is missing, the
request is stale or rate-limited, the push cannot be verified, or the task has
no worktree, the thread stays unresolved and the task waits for a human.
Queued/revised tasks, successful resolutions, and needs-human outcomes are
recorded in notifications; durable task creation/revision also emits the
bounded `pr.thread_unresolved` event. Review refresh shares the existing
`poll_interval_secs` cadence (60 seconds by default, floored at 15), so this
feature adds no second timer.

## With no window open

The queue is normally driven by the terminal UI's ticker, so it stops when the
last window closes. Two things keep it moving without one:

- `thegn serve` drives an enabled PR queue itself. A server has no UI to do
  it, so `[pr_queue] enabled = true` is enough there; nothing else needs
  setting.
- A local pane daemon drives it when `[daemon] headless_producers = true`
  (see `thegn help automations`).

Either way one process drives the queue at a time: while the daemon holds the
PR queue lease, an open UI makes no forge call and only reloads the rows the
daemon writes. A daemon pass hands a blocker to an agent only under
`[pr_queue] agent_sandbox`; otherwise it reports the blocker and leaves it.

## Working on a team

These are on by default, and they are why this is safe to point at a
repo other people push to:

- **`pause_on_foreign_push`** — if the branch moved and thegn didn't
  move it, someone else is working there. The agent stops and asks for
  you rather than racing them. Its prompts require
  `git push --force-with-lease`, never a plain `--force`.
- **`own_prs_only`** — a PR you didn't author is watched and displayed
  but never written to: thegn doesn't run an agent on it, merge it, enable
  auto-merge on it or delete its branch. Once it is green it shows as
  `ready` for you to merge yourself. If thegn cannot tell who you are, it
  assumes the PR is not yours. Only GitHub and GitHub Enterprise can prove
  who wrote a PR today, so on other forges every PR stops at `ready`.
- **`reset_attempts_on_push`** — when `pause_on_foreign_push` is off, a new
  commit refills the attempt budget, because a pull request lives for days and
  a one-shot budget would exhaust once and stick forever. A foreign push held
  for a human preserves the existing budget. Only a commit thegn did _not_
  create counts: after an agent run, thegn records the run's own push when the
  worktree's HEAD descends from the head the agent started on and matches the PR
  head on the forge, so an agent cannot top up its own budget or trip
  `pause_on_foreign_push`. Anything it cannot verify (a remote worktree, a
  teammate's push) still counts as someone else's.

- **An agent that never starts** (sandbox entry refused, a broken command
  template, an unwritable prompt) does not spend an attempt: the row is held
  `needs_human` with the reason, for the PR queue and CI autofix alike, like the
  merge queue. The reason is stored on the row itself, so it survives a restart
  and is still there after the notification is dismissed — `list --json` adds an
  `admission_refusal` object (or null), and the section shows it beside the row.
  It is cleared when the branch's head changes (the reason described that head),
  when an agent is finally admitted, and when the row is re-queued or rebound.
  Restart the daemon after upgrading (schema v117 adds the refusal columns).

After each agent run thegn also compares the PR head with the head the agent
started on and says what happened in the pass warnings: the agent changed
nothing, the agent committed locally but did not push, or someone else pushed
while it ran (and whether that holds the row or refills the budget under your
`pause_on_foreign_push` / `reset_attempts_on_push` settings). This only reports;
the attempt budget is still decided by the rules above. It applies to local
checkouts.

`thegn pr queue list` also remembers the last agent run: a row shows
`[last agent run: ...]` (pushed progress, changed nothing, committed locally
with nothing pushed, someone else pushed, head provenance unproven, could not
run, or lease lost before completion) for the most recent run only, and
`--json` adds an `agent_outcome` object, or null. Like the pass warnings above,
it is recorded for local checkouts only.

## Watching

The status bar shows a `PR` chip: red when a pull request needs you, amber
while thegn is working on one, dim when the queue is merely populated,
silent when empty. Merged / ready / needs-you transitions toast and land
in the notifications inbox.

In the section: `a` add · `x` remove · `r` re-watch a settled row after forge
verification ·
`h` handle a queued review task · `c` clear after a second press · `D` refresh
now · `o` open in a browser. CLI equivalents for queue rows are
`thegn pr queue add|rm|clear|rebind|drain|list|status`; `list`, `drain`, and
`status` take `--json`.

Removing or clearing the queue keeps any row whose PR agent is running.
`thegn pr queue rm <n>` refuses with an error; `clear` removes the other rows,
reports how many it removed, names the kept PRs and exits with an error. The
section's `x` and `c` actions report the same result in the status line.
