---
id: automations
title: Automations
order: 33
parent: configuration
actions: []
---

# Automations

Automations are trusted, typed `when … if … then …` rules. They are loaded only
from the global config and its active profile; a repository `.thegn.*` file may
not install persistent actions.

Use `thegn automations list` to inspect the effective rules, whether each rule
is active, its autonomy (with a note when policy capped it), its schedule, and
its most recent audited outcome. A banner shows when automations are paused. Add `--json` for one stable JSON
array.

Use `thegn automations test <rule> --fixture event.json` (or `--event '<json>'`)
to evaluate one rule against a normalized event. This is a pure dry run: it does
not execute an action and does not open or write the live state database. The
optional `--at <unix-seconds>` supplies the evaluation clock; otherwise the
fixture's `occurred_at` is used. A fixture file is read with a 64 KB limit;
a larger file is refused.

Rules can react to notifications, agent attention/completion/failure, PR facts,
landed merges, worktree idleness, disk pressure, inbox items and matched issues.
Actions include the catalog capabilities `sessions.open`, `merge.add`,
`notify.push`, and `tools.run`, plus the rule-only pipeline and autopilot
actions described below.
Configured names (`agent` and `name`) are resolved from trusted config. Event
data can fill validated text templates, but never becomes an executable name,
capability id, or shell fragment.

Every live run is bounded by `[automations] max_concurrent`, `queue_capacity`,
and `action_timeout_secs`. Outcomes remain visible as audit rows and as
`automation` / `automation_failed` inbox notifications. Events caused by an
automation carry an origin marker and remain visible, but cannot trigger more
automation rules.

Event enrichment matches the registered worktree by exact path, then by
resolved filesystem identity, so a symlinked path or one with `.`/`..`
components enriches the same way. If that alias matches worktrees in more than
one repository, the repo, branch and workspace are left empty.

## Rules written by the Lead

The Lead can author its own automation rules through the `automations.put`,
`automations.rm`, `automations.enable` and `automations.runs` verbs (also
`thegn api call automations.put --params '{"rule":{…}}'`). The rule body is the same
shape as an `[[automations.rules]]` table and goes through the same validator.
Action parameters may also be nested as `then.params`. Unknown fields are
refused rather than ignored.

These rules are deliberately weaker than config rules:

- The id is always `lead:<name>`, where the name is 1 to 48 characters of
  `a-z`, `0-9`, `_` and `-`. A name that matches a config rule is refused.
- The rule may only use `notify.push`, `sessions.open` and `lead.wake`, plus
  `pipeline.start`. A start rule requesting `review` or `merge` is stored
  disarmed and raises an owner approval request bound to its stored body; it
  cannot run until that approval is granted. A rule that uses `merge.add`,
  `merge.drain`, `tools.run` or any other action is refused when it is written.
  It is also skipped every time rules are evaluated unless its current body has
  a matching owner approval, so a row written straight into the database
  cannot escalate.
- `max_per_hour` and `max_action_per_hour` are capped at the config defaults.
- Removing a rule and writing it again keeps its throttle state and audit
  history.
- At most 500 Lead rules can be stored.

Config rules stay read-only: `automations.rm` and `automations.enable` on a
config rule name answer a conflict. `thegn api call automations.list` shows Lead
rules after the config rules with the trusted layer `lead`, and the reply to
`automations.put` says why a stored rule will not fire yet (`inert_reason`):

- automations are disabled;
- the runtime is not armed (no config rules and no `[lead]` section);
- the rule is a `worktree_idle` rule (these arm in a later release);
- the rule is disabled.

`thegn api call automations.test` dry-runs a Lead rule by name. `thegn
automations test` reads config only. `thegn automations list` also reads
stored Lead rules, rules awaiting arming, the pause state and recent audited
outcomes from the state database. Opening the database may create or migrate
it, and startup pruning may update state; only the list queries themselves are
read-only.
`automations.runs` returns the newest audited runs, up to 200.

## Managing stored rules from the CLI

- `thegn automations add --file rule.toml` (or `--json '<rule>'`) stores one
  rule through the daemon. The file is TOML shaped like one
  `[[automations.rules]]` entry, or JSON when it ends in `.json`; it is read
  with a 64 KB limit. The reply gives the id and any `inert_reason`.
- `thegn automations rm <name>` removes a stored rule. Config rules are
  read-only.
- `thegn automations runs [rule] [--limit N] [--json]` shows recent audited runs:
  time, rule, trigger, action, outcome, autonomy, typed headless capability
  code when present, and error. Capability holds are audited as skips before
  admission, so they do not spend the rule once key or spawn budget.
  Human output makes terminal controls in stored/provider text inert; `--json`
  preserves the machine-readable values.
- `thegn automations pause` and `resume`: see Automations kill switch below.

CLI-added rules are Lead-class: they use the restricted action list and may
request `pipeline.start` at `review` or `merge`, but a new or edited request is
stored disarmed until an owner approves the exact stored body. Editing the
body revokes the approval. The approval description quotes and escapes
selector values, marks truncated values, and replaces free-text predicates
with `<free text>`. Trusted unattended rules (`merge.add`,
`merge.drain`, `tools.run`) belong in `[[automations.rules]]` in config.toml.
Letting an operator store those trusted actions through an Admin put is planned.

## Schedules

A rule with `when = "schedule_due"` sets exactly one of:

- `schedule = "<5-field cron>"`: minute, hour, day of month, month, weekday.
  Fields take `*`, lists, ranges, steps, and month and weekday names. It is
  evaluated in the host's local time zone. A local time that does not exist
  (spring forward) is skipped; an ambiguous one (fall back) fires once, at the
  earlier instant.
  `@hourly`-style macros and `@reboot` are refused; with both day of month and
  weekday restricted, either matching fires (Vixie); 0 and 7 are Sunday.
- `every = "<n>s|m|h|d"`: between 60 seconds and 7 days, counted from when the
  producer starts.

There is no catch-up: nothing is persisted, and the next due time is always
computed from now, so a missed run is not replayed. A run is skipped while an
earlier one from the same rule is still live. The normal per-rule rate cap
(`max_per_hour`) applies.

Schedules are produced by the daemon only. With `[daemon] enabled = false` they
are inert, and `thegn automations list` says `schedule_due needs the daemon`. An
armed schedule keeps the daemon from idling out.

## Issue triggers

`when = "issue_matched"` fires when an issue from the tracker newly matches the
rule's `if` fields (for example labels, state, assignee and title text; the
issue title is the `message`). It fires when an issue appears or changes status,
labels, assignees or project while the rule exists; an unchanged issue never
fires when a rule is added, the first refresh of a repo only records a baseline,
and at most 50 events are produced per refresh. A rule fires at most once per issue
(`once_per_key` is forced on). It only does work in the existing tracker
refresh and only when an enabled `issue_matched` rule exists. With
`[daemon] headless_producers = true` every registered repo is refreshed in the
daemon; otherwise only the focused repo is refreshed, and only while a UI is open.

## Headless producers

`[daemon] headless_producers = true` (default `false`, needs `[daemon]
enabled`) lets the daemon run the producers that feed rules, so they fire with
no window. The kinds are the tracker refresh (also autopilot pickup), the PR
poll (`pr_checks`, `pr_review_requested`, `merge_landed` and `pr_state_changed`
notifications; `pr_linked` comes from the UI's open-PR list and arms nothing;
at most 8 worktrees per tick, for the forge rate limit), mention polling
(`[notifications] github_mentions`) and the PR queue drive (`[pr_queue]
enabled`).

A `thegn serve` daemon runs one of these without the switch: with
`[pr_queue] enabled` it drives the PR queue, because a server has no UI that
could. The other kinds stay behind `headless_producers` there too.

A kind is armed only when something needs it, for example an enabled
`issue_matched` rule, an `[autopilot]` repo, or an enabled PR rule. With
nothing armed, the daemon starts no task and does not idle-exit while one is
armed. Each kind runs under a single-producer lease in the database (schema
v114: restart the daemon after upgrading), renewed every tick with a TTL of
three cadences, at least 60 seconds. While the daemon holds it, the UI skips
its own fetch and only reloads from the cache; if the daemon dies, the UI
resumes after the TTL. After repeated network failures the daemon goes offline
and pauses its polls; at most once per `[network] recovery_probe_secs` the
tracker, mention or inbox poll then tries one repo or network account, and a
success resumes normal polling with no window open (`command` inbox accounts
cannot tell, so they wait). `[network] mode = "offline"` stops these tries
too. The daemon's PR queue pass hands blockers to the
credential-free autonomous worker profile. An explicit
`[pr_queue] agent_sandbox = false` is an audited host opt-out and runs degraded
(or is held when the configured floor forbids it); it does not restore ambient
credentials. Not yet verified live; `thegn doctor` shows producer status.

## session_exited

`when = "session_exited"` fires when a session's process ends, with the session
id and worktree as facts.

## inbox_item

`when = "inbox_item"` fires when the daemon's native inbox finds a new item
(see [[inbox]]). Facts: the account name, its kind, the item id, URL and labels
and the title, which is untrusted and reaches rules only as `message`.
Selectors: `inbox_account` (exact), `inbox_kind` (exact) and `inbox_label` (one
of the labels, case-insensitive). The first poll of an account is a baseline and
fires nothing. An `inbox_item` rule is capped at `review` autonomy, and a
`pipeline.start`, `sessions.open` or `lead.wake` action on one may not use
`{message}` in its template. Pausing automations also stops inbox polling.

The checked-in normalized event `test/fixtures/automation/inbox_item.json`
can dry-run one rule without starting its action or changing state:

```sh
thegn automations test <rule> --fixture test/fixtures/automation/inbox_item.json
```

The fixture identifies account `work`, command kind, item `item-1`, and label
`urgent`. Even if the configured rule requests `merge`, the effective ceiling
stays `review`; inspect `thegn automations list` for the cap note.

## Actions

- `pipeline.start`: start the issue's pipeline in a new worktree. It refuses an
  issue that already has a non-terminal autopilot run, and the dispatch roster
  claim refuses a duplicate stage dispatch.
- `lead.wake`: wake the Lead with a bounded, delimited block describing the
  event. The prompt template may not reference `{message}`.
  With no Lead tab open it runs one headless turn; a wake that arrives while
  another is running, in any thegn process, fails as already running.
- `autopilot.run`: run `[autopilot]` for the matched issue (`issue_matched`
  only). Config rules only (a Lead-authored rule naming it is refused), capped
  at `review`. Enabling `[autopilot]` for a repo synthesizes an
  `autopilot:<repo>` rule that does this. The matched event and durable claim
  checks must admit the issue. `max_concurrent` and `max_attempts` bound claims;
  the shared automation lane and daily spawn budgets also apply. A budget
  refusal leaves the issue unclaimed for a later refresh; exhausted attempts
  are not retried automatically.
- `merge.drain`: drain the merge queue for the event's worktree. Config rules
  only; a Lead cannot author it.

`pipeline.start` and `lead.wake` are rule-only: they are not reachable through
the API, MCP or the Lead's tool surface except by authoring a rule.

## Autonomy

`autonomy = "propose" | "review" | "merge"` (default `review`) is the ceiling a
rule runs at. `pipeline.start` at `propose` starts nothing and raises an
approval request instead. Other spawn actions that run at `propose` count
against the shared spawn and lane budgets as applicable.
`review` and `merge` both start the pipeline today; the difference is the
recorded ceiling, which the stage executor enforces at land. Unattended
`merge` autonomy is **not yet enabled in this release**. Keep every `merge`
land behind owner approval while the sealed gate's security review and live
unattended-land proof are pending. `[merge_queue] gate_sandbox` defaults to
`sealed`; set it to `off` only when you explicitly accept a host-run gate. The
sealed gate has no network, so a gate that downloads dependencies or runs
`nix develop` cannot run sealed.

The stage executor's validations run inside the lane worktree's sealed
sandbox, never on the host. They start with a cleared environment and receive
only the sealed sandbox's allowlisted variables and the sandbox spec's
configured environment, with sensitive keys filtered. A worktree without a
sealed sandbox records an environment error ("unattended validation needs a
sealed sandbox for this worktree") and runs nothing.

Two safety rules apply now:

1. `merge` requires a structural-only `if`. The only free-text predicate is
   `message_regex` (for `issue_matched` the message is the issue title). A
   config rule with free text is capped at `review` with a warning; a Lead
   `pipeline.start` request for `merge` stays disarmed until owner approval.
2. A rule authored by the Lead may use only `notify.push`, `sessions.open` and
   `lead.wake`, plus `pipeline.start`. A `pipeline.start` request at `review`
   or `merge` is disarmed until an owner approves its exact stored body; other
   Lead actions cannot request `merge`.

Untrusted text (issue titles and bodies, notification text) never becomes a
command, path, branch name, scope, rule or autonomy level.

## Budgets

Two `[automations]` keys form one lane budget. Automation, the Lead and tracked
launches (`thegn agent run --track <issue>`) all draw on it:

```toml
[automations]
max_concurrent_lanes = 40  # lanes active at once
max_spawns_per_day = 200   # new lanes and sessions in a rolling 24 h window
```

- An active lane is a tracker issue with a dispatch row, from any launcher,
  whose status is queued, spawning or running and whose worker
  has not recorded an exit (parked `waiting_human` and `pr_open` rows and
  finished rows never hold a slot), plus each
  `pipeline.start` or `autopilot.run` run still in flight (a run left
  unfinished by a crash stops holding its lane after six hours, though it
  still counts as a spawn for the 24 h window). A manual row that is still
  queued and has no session does not count. Neither does an `agent run`
  without `--track`: it has no dispatch row. The shared occupancy
  rule counts queued, spawning or running dispatches whose worker has neither
  an exit code nor an exit timestamp. `thegn lead status` (`all lanes`) and the
  Lead footer (`all N` after the meter, where it fits) show each occupied
  dispatch row with a nonempty session ID from every launcher, including
  multiple sessions on one issue. Rows without a session are omitted. In-flight
  reservations and nonterminal autopilot runs affect the budget meter before
  they have an occupied dispatch, so the exact all-launcher count can be lower
  than the meter and is not derived from it. The Lead status roster uses the
  same occupancy rule and omits parked or exited rows.
- A spawn is a `pipeline.start`, `sessions.open`, `lead.wake` or `autopilot.run` run that
  succeeded, failed, timed out or is still in flight (a failed or timed-out
  run may still have started something; a `pipeline.start` at `propose` is
  not a spawn: it starts nothing, but approving the proposal records its start
  as a `pipeline.start` spawn of the proposal's rule. The other actions open a
  session at any autonomy, so they count at `propose` too). Several
  rules firing on one event share the budget: each takes a slot in turn, and
  the ones past the limit are skipped. Audit pruning never drops a spawn inside
  the 24 h window.
- A new lane needs both a free lane slot and a spawn; a rule's session and a
  Lead wake need only a spawn. A later stage of a lane that already ran needs
  neither, whether the executor, the Lead or a tracked launch opens it, so a
  lane is one spawn however many stages it runs.
- `0` in either key means automation and the Lead may spawn nothing. It does not
  limit your own tracked launches.
- Budgets are checked when a rule fires, again just before the action runs,
  and before every executor advance or land. For an advance or a land, only a
  `0` limit or an unreadable usage can refuse. A refused run is audited as
  skipped (`budget`) and the first refusal each day files one automation
  notification.
- A tracked launch over the budget is refused before anything opens, and the
  message names the key to raise.
- If the usage cannot be read from the database, the spawn is refused
  ("budget unreadable"): a budget failure never lets work through.

The per-rule rate limits still apply on top: `max_per_hour` (fires of one rule)
and `max_action_per_hour` (runs of the same action capability across rules),
both default 30.

`thegn lead status` shows usage against both limits.

## Automations kill switch

There is one switch, with two names for the operator:

```sh
thegn automations pause [--kill-sessions] [--json]
thegn lead pause [--keep-sessions] [--json]
```

`thegn lead pause` is the same as `thegn automations pause --kill-sessions`, and
`thegn lead pause --keep-sessions` is the same as `thegn automations pause`.
Either way:

- it sets the pause flag, so every rule is audited as skipped (`paused`), the
  stage executor and approval effects do nothing, and a Lead's `sessions.open`
  and `dispatches.put` are refused;
- it cancels in-flight executor validations;
- it prints what it stopped.

The flag survives restarts and shows as a banner in `thegn automations list`.

When sessions are killed, that means every live session an automation rule or a
Lead opened.
If the dispatch roster cannot be read, pause warns that other automation
sessions may still be running.
The Lead tab itself stays open: it is your chat.
A headless Lead turn (a `lead.wake` with no tab open) cannot be cancelled yet;
it ends at its own timeout, and every spawn it asks for while paused is refused.

The exit code says what happened:

- `0`: the daemon confirmed the switch, including the session kills asked for;
- `3`: the flag is set, but the daemon was down or did not confirm, or sessions
  may still be running; run it again;
- `1`: the flag is not set, so automations are not paused. With a remote server
  selected, `1` also covers a halt that server did not confirm: automations there
  may or may not be paused, and `failure` tells the cases apart.

A usage error (a mistyped flag) exits `2` and changes nothing.

`--json` prints one object:

```json
{
  "halted": false,
  "flag_set": true,
  "killed": [],
  "failure": "connection_failed",
  "error": "..."
}
```

`failure` and `error` are present only when `halted` is false.
`failure` is `connection_failed`, `daemon_response`, `outcome_unknown`,
`kill_failed`, `roster_unreadable` or `flag_write_failed`.
`kill_failed` means at least one session could not be killed; `error` names the
sessions that may still be running.
`connection_failed` also covers a remote server that could not be selected, for
example because its token is missing: nothing was sent.
`killed` lists the sessions the daemon reported killed.

`thegn automations resume` (or `thegn lead resume`) clears the flag.
Sessions the switch killed are not restarted.
A Lead may set the flag over MCP (`automations.pause`), so it can stop rules,
but it cannot kill sessions or resume: both are operator-only (admin scope,
never over MCP).

`thegn lead status [--json]` prints Lead status, the flag, budget usage,
pending approvals and live automation lanes. Lead status comes from the daemon
view topic; unfinished headless turns are shown as working for the configured
automation action timeout plus 60 seconds. The other automation sections
on this machine continue to answer with the daemon down.

`thegn lead pause`, `resume` and `status` act on the server `THEGN_CONNECT`
selects (or `THEGN_CONTROL_ADDR` with its token; see [[native-client]]), else on
this machine, and print which one as `server:`. With a remote server selected,
every section of `status` comes from that server and the local pause flag is
never touched. If the server cannot be reached or refuses, the command fails and
exits non-zero. On such a failure, `pause --json` prints `flag_set` as false,
meaning not confirmed, and `error` names the server. If the selection itself
cannot be resolved, for example because the token is missing, `error` says what
to fix instead.

On a remote server `pause` and `resume` need an admin token. `status` needs the
`lead` topic grant, which no scope includes, not even admin. For a token that can
do all three, run `thegn pair new --scope admin --allow-topic lead` on that server
and pair with the code. An existing pairing without the grant must pair again.

A remote server lists the live lanes of every launcher, without their rule or the
`all lanes` count. A lane whose worker has exited stays listed until its dispatch
is closed. Right after a `pause` or `resume`, remote `status` can show the old
flag for a second or two; the output of `pause` or `resume` is already current.

The `thegn lead` operator commands are available on the dev channel; stable
installs refuse them with guidance to use a dev build.

## `[autopilot]` rule

`[autopilot]` is repo policy for the synthesized `autopilot:<repo>` rule. Its
`autopilot.run` action uses the same durable issue claims, worktree/worker and
PR lifecycle, while the rule runtime applies the shared budgets and pause.
The action cannot merge: a human reviews and lands the resulting PR. A
`pipeline.start` rule defers when a non-terminal autopilot run already owns the
issue. For claim limits and recovery, see [[config-reference]].
