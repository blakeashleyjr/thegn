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
- The original four catalog actions are `sessions.open`, `merge.add`,
  `notify.push`, and `tools.run`. The closed supported action set also includes
  `merge.drain`, `pipeline.start`, `lead.wake`, and `autopilot.run`; the latter
  three are rule-only and remain governed by their owning capability,
  autonomy, and autopilot contracts. This is not an arbitrary action DSL.
- Normalized facts cover notification, agent attention/completion/failure, PR
  checks/review, merge landed, worktree idle, disk pressure, session exit,
  scheduled due, tracker `issue_matched`, and inbox `inbox_item` events. The
  typed `session_state_changed` producer remains outstanding.
- Evaluation is pure and bounded: selectors, templating, debounce,
  once-per-key, rule/action rate limits, explicit skip outcomes, and origin
  ancestry suppress recursive rule chains. See the automations spec for the
  precise debounce, eviction, and reconciliation semantics.
- Admission/state/audit writes are transactional. A bounded runtime queue and
  concurrency limit dispatch actions through the control seam with timeouts;
  queue overflow and action failures are audited and surfaced.
- `automations.list` and fixture evaluation are available. CLI fixture
  evaluation uses config rules only and no live store; control
  `automations.test` may look up a stored Lead rule. Stored Lead rules,
  audited history, and pause/resume are also exposed. Persistent per-rule
  enable/disable currently covers stored Lead rules only; config rules are
  immutable through that toggle. A global pause is a separate control.
- Shipped schedules accept bounded five-field cron and fixed intervals and
  emit ordinary normalized events. They do not catch up missed slots and skip
  while the same rule is running; general orchestration syntax remains
  external.
- Implementation landed through `94a74e35`, `fda66103`, and `462d6752`.

## Remaining work

- Add the typed `session_state_changed` producer. `session_exited` and
  scheduled-due already feed the ordinary event envelope/runtime.
- Complete explicit run/dry-run and per-rule CLI enable/disable for supported
  rule classes. Determine and implement whether persistent per-rule overrides
  should cover trusted config rules; the current control toggle is Lead-only.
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
do not become rules. The inbox extension follows the native inbox trust
contract, while tracker facts follow tracker identity and refresh contracts.
