# Extend the shipped typed-event automation engine

Linear: THE-21

## Problem

The shipped automation engine uses normalized typed facts and allowlisted
capability-catalog actions. The former proposal described an incompatible
parallel `run`/`notify`/`agent`/`invoke` DSL and a wider operator surface that
does not exist. This change makes the implemented architecture normative and
tracks only deliberate extensions to it.

## Normative shipped baseline

- Trusted global/profile `[automations]` configuration contains ordered
  `[[automations.rules]]` entries in `when … if … then …` form. Repository
  overlays cannot install persistent actions.
- Normalized facts cover notification, agent needs-you/finished/failed, PR
  checks/review, merge landed, worktree idle, disk-low, session-exit, and
  scheduled-due events.
- Actions are closed catalog capabilities: `sessions.open`, `merge.add`,
  `notify.push`, and `tools.run`, with capability-specific typed parameters.
- Evaluation is pure and bounded: selectors, templating, debounce,
  once-per-key, rule/action rate limits, explicit skip outcomes, and origin
  ancestry suppress recursive rule chains.
- Admission/state/audit writes are transactional. A bounded runtime queue and
  concurrency limit dispatch actions through the control seam with timeouts;
  queue overflow and action failures are audited and surfaced.
- `automations.list` and `automations.test` provide rule inspection and pure
  fixture evaluation. CLI and control surfaces also expose stored Lead-class
  rules, audited history, and pause/resume; config rules remain read-only.
- Implementation landed through `94a74e35`, `fda66103`, and `462d6752`.

## Remaining work

- Add the typed `session_state_changed` producer. `session_exited` and
  scheduled-due already feed the ordinary event envelope/runtime; schedules
  have no-catch-up and skip-while-running semantics.
- Complete explicit run/dry-run and per-rule enable/disable CLI support across
  the catalog and control API. Pure fixture evaluation already exists.
- Add doctor state and hermetic live/dry-run/repo-rejection/loop/overflow E2E
  coverage, then reconcile generated API/help/config documentation.

## Non-goals

- Reintroducing arbitrary action-selected shell text; shell execution remains
  the scoped, configured `tools.run` capability.
- Letting event fields choose capability IDs, executable names, or shell
  fragments; repository-authored persistent rules; hiding caused events; or a
  general visual workflow builder.

## Overlap

THE-62 supplies sinks used by `notify.push`. THE-19 hooks are separate,
imperative lifecycle hooks; typed lifecycle facts may feed automation but hooks
do not become rules.
