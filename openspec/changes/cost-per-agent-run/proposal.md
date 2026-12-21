# Cost per agent run and budget caps

## Why

The model proxy already accounts for request tokens and spend by caller scope,
and fleet cost reports account for remote compute. Neither provides one
durable view of a particular agent run or a shared budget decision across
those sources. Operators need to see model and compute cost together, warn
before a run reaches its cap, and choose whether a hard cap pauses a run or
refuses additional remote work.

## What Changes

- Attribute proxy-metered requests and harness-reported usage to a stable agent
  run identity while retaining worktree, workspace, route, provider, and cost
  provenance.
- Attribute active Sprites and Vercel compute intervals to the same run and
  report idle intervals as $0 of run-attributed compute. Keep provider/fleet
  accounting separate so this view does not imply that an idle environment is
  free on the provider bill.
- Roll up model tokens and cost, subscription-equivalent value, and compute
  cost per run, worktree, and provider. Show measured, estimated, unknown, and
  subscription-equivalent values distinctly.
- Warn once when a configured budget reaches 80%; optionally pause an active
  agent run or refuse new remote jobs when any applicable budget reaches 100%.
- Publish a completed run's summarized cost to its linked issue and PR, with
  idempotent updates and best-effort delivery.

## Impact

- `model-proxy`, `placement`, and `agent-orchestration` contracts gain the
  accounting, budget, attribution, and completion-report requirements.
- Implementation roadmap: `tasks.md` group V items 289–296, especially 291–293
  and 296; group S items 247 and 249–250 provide the agent-run identity and
  telemetry inputs. THE-2707 and THE-2715 remain upstream fleet-meter and fleet
  budget work; this change consumes their cost sources rather than replacing
  their provider accounting.
- This is a design slice. Runtime, configuration, storage, help, UI, and forge
  changes are split into implementation tasks below.
