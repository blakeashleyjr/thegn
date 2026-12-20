# Design — typed events to catalog actions

## Event envelope

`AutomationEvent` is the only trigger input. It carries a closed event kind,
stable ID/key/time, typed facts, and optional `AutomationOrigin`. Authoritative
producers normalize notification, agent activity, PR/merge, idle, disk,
session-exit, scheduled-due, tracker `issue_matched`, and inbox `inbox_item`
facts. The typed `session_state_changed` producer remains outstanding; it must
emit at the authoritative transition edge through the ordinary runtime.

Required facts are validated at live intake and fixture parsing. In
particular, `issue_matched` must carry a valid tracker identity. Inbox titles
and issue titles are untrusted text; they remain bounded message data and do
not select actions or executable names. The inbox extension also applies its
review-autonomy ceiling and forbids `{message}` in spawn templates. Producer
authority and source restrictions remain part of the contract.

## Trusted rules and closed actions

Only global and profile layers contribute persistent config rules. A repo
overlay with an `automations` key is ignored with a warning. Each rule names
one event in `when`, AND-combines bounded `if` predicates, and names one action
with the single `then.cap` discriminator.

The original four catalog actions are `sessions.open`, `merge.add`,
`notify.push`, and `tools.run`. Shipped extensions add catalog `merge.drain`
and rule-only `pipeline.start`, `lead.wake`, and `autopilot.run`. Rule-only
actions have no independent operator tool and remain constrained by their
owning pipeline, Lead autonomy, and autopilot contracts; this does not create
an arbitrary action DSL.

Action parameters are a closed schema:

| Capability       | Parameters                                                |
| ---------------- | --------------------------------------------------------- |
| `sessions.open`  | required configured `agent`, optional templated `prompt`  |
| `merge.add`      | event worktree only; no configured params                 |
| `notify.push`    | required templated `body`, optional `title`/`urgency`     |
| `tools.run`      | required configured tool `name`                           |
| `merge.drain`    | no configured params                                      |
| `pipeline.start` | optional configured `stage`/`agent`, issue event required |
| `lead.wake`      | required templated `prompt`                               |
| `autopilot.run`  | no configured params, issue event required                |

Unsupported actions and invalid parameters are rejected at validation.
Configured agent and tool names resolve against trusted configuration. Event
values can fill bounded templates but cannot select the capability or a
configured executable name. Rule-source and autonomy limits further restrict
the documented extensions.

## Evaluation, ancestry, and admission

Core evaluation depends only on rules, event, ledger, and injected time. It
performs no I/O. A matching rule either yields a rendered plan plus its exact
state transition or an auditable skip: disabled, debounced, once-per-key,
rule/action rate-limited, unsupported action, loop-suppressed, or invalid
template.

Debounce compares injected time to last fire and ignores a last-fire time in
the future after a clock step backwards. Bounded once-key storage evicts the
oldest admitted key, preserving serialized key order as the admission order
for prior stored state. Issue-refresh candidate selection and overflow counts
use the same deduplicated old-ID set.

Every dispatched action carries root-event/rule/run ancestry through control
requests and durable handoffs. Caused notifications remain visible but their
origin suppresses further rule matches. The DB admits plans and persists
rate/once state plus initial audit rows transactionally, preventing duplicate
execution across racing processes. Approval decisions competing for one
remaining spawn slot serialize their approval and budget consumption; approval
identity and policy remain owned by the approval contract.

## Runtime

A bounded channel feeds the runtime with bounded concurrency enforced across
runtime generations. Reload drains admitted work before the replacement
generation admits new work and retires superseded queued events. Overflow and
closed-runtime submissions receive best-effort, distinct `queue_overflow` and
`runtime_closed` audits without blocking producers. A terminal persistence
failure for one plan does not prevent other admitted plans from executing.
Lag reconciliation recovers retained session-exit facts while preserving
unresolved origins.

Actions dispatch through the existing control client; configured tools are
timeout-bounded and killed on expiry. Terminal outcome updates the audit,
bounded retention runs, and failures emit origin-tagged `automation_failed`
notifications.

## Surfaces

`automations.list` exposes active/inert status, action, and recent outcome.
CLI `automations test` reads trusted config fixtures only, injects evaluation
time, executes nothing, returns `executed = false`, does not open the live
automation store, and refuses fixture files larger than 64 KiB. Control
`automations.test` also evaluates purely with injected time and
`executed = false`, but if no config rule matches the requested name it may
look up a stored Lead rule in the database. CLI, HTTP, gRPC, and MCP projections
must document the fields and capabilities each surface exposes.

The CLI supports listing, config fixture evaluation, stored Lead-rule
authoring/removal, audited history, and global pause/resume. The persistent
`automations.enable` control operation only toggles stored Lead rules;
trusted config rules and synthesized autopilot IDs are read-only. Global pause
is distinct from a per-rule override. The general acceptance criterion for
persistent overrides on config rules remains open. Explicit named run and
dry-run remain outstanding and must reuse ordinary admission, execution,
origin, and audit paths; dry-run executes nothing. Per-rule CLI enable/disable
and doctor diagnostics also remain outstanding.

## Schedule judgment

Scheduled-due is a producer, not a second automation engine. It accepts a
bounded five-field cron expression or a fixed 60-second-to-7-day interval, and
emits a typed event only while the daemon is running. It does not catch up
missed slots and audits a due event skipped because the same rule is already
executing. General orchestration language, including broad RRULE/timezone
workflow syntax, remains external; see the shipped cron and interval semantics
in the automations help.
