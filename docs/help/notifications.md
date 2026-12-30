---
id: notifications
title: Notifications
order: 32
parent: configuration
---

# Notifications

The `[notifications]` section controls the in-app notification inbox, badges,
and optional desktop notifications. See [[configuration]] for config layers
and repository overlay rules.

CI failures without a queued PR are grouped by worktree and run into one
`ci_run_failed` inbox notification listing the failed jobs. A newer run
supersedes the older run's unread notification; set
`[notifications.priority].ci_run_failed = "alert"` if these failures should
also raise the alert badge.

A `Needs you` process failure clears when you acknowledge it with `x`, when the
same program later exits cleanly in that worktree, when the worktree is removed,
or automatically after seven days. Acknowledging the inbox row does not stop a
still-failing process from producing a new failure. An agent failure clears when a later
agent run in that worktree finishes cleanly, and a test failure clears when a test runner
(`pytest`, `nextest`, `jest`, `vitest`, `rspec`) later exits cleanly there.

Do-not-disturb windows use `HH:MM-HH:MM` with optional weekday prefixes. The
end time may be `24:00`, which ends the window at midnight after that weekday;
the start time must be between `00:00` and `23:59`.

An "agent needs input" notification clears itself when its cause is gone: the
agent session ends, the worktree is removed, or the pipeline lane that raised it
finishes. On startup thegn also clears the ones left behind by sessions that are
no longer running or by worktrees that no longer exist. Pipeline lane rows carry
their lane, so the inbox can group them, and they count as stale after 24 hours.
Other notification rows age out according to their effective priority after
`[notifications.priority]` overrides; an Info override also ages out interactive
agent attention.

### `agent_error_signatures`

A list of case-insensitive substrings. When any line of live agent output
contains one of these, the worktree's error glyph lights up. The glyph clears
automatically as soon as the agent produces output with no matching line (for
example, when it resumes working).

Defaults:

| Signature            | What it catches                   |
| -------------------- | --------------------------------- |
| `weekly limit`       | Weekly usage cap                  |
| `rate limit`         | Rate-limited API response         |
| `usage limit`        | Generic usage cap                 |
| `limit reached`      | Catch-all limit message           |
| `quota exceeded`     | Cloud quota exhausted             |
| `connection error.`  | Network failure (note the `.`)    |
| `connection refused` | TCP RST                           |
| `network error`      | Generic network fault             |
| …                    | Other configured harness failures |

Set this to `[]` to disable text-based error detection entirely.

### Outbound chat sinks

The optional `[notifications.push]` channel can deliver routed notifications
to ntfy, a generic JSON webhook, Discord, or Slack. The legacy scalar table
remains valid and materializes one sink named after its `kind`. For more than
one destination, add named nested tables:

```toml
[[notifications.push.sinks]]
name = "oncall"
kind = "slack"
url = "env:THEGN_SLACK_ONCALL_URL"
min_priority = "alert"

[[notifications.push.sinks]]
name = "phone"
kind = "ntfy"
server = "https://ntfy.sh"
topic = "thegn-alerts"
min_priority = "notice"
```

Webhook, Discord, and Slack URLs are bearer credentials. They must be SecretRefs
using `env:VAR` or `file:PATH`; literal URLs are rejected by `thegn config
validate`. A route containing `push` fans out to every named sink, while
`push:oncall` selects only that sink. Each sink applies its own priority floor
after rules and do-not-disturb have been evaluated.

Delivery is best-effort and off-loop: queue overflow, provider rate limits, and
bounded retry failures are dropped or dead-lettered without affecting the
durable inbox row. Each sink has its own bounded queue and worker, so a slow or
rate-limited sink never delays another. A sink whose `env:`/`file:` secret
(including an ntfy `token`) cannot be resolved is logged by name (never by URL)
and its messages count as dead letters; an empty ntfy token remains a public
topic for ordinary notifications only. Notification text can include branch names, issue titles,
and log fragments, so route chat sinks with care. Generic webhook text escapes
CommonMark HTML and entity syntax, and Discord text escapes masked-link syntax
such as `[label](url)`. Rendered webhook, Discord, and Slack text drops bidi
formatting controls (such as U+202E) and treats a CRLF line ending as one line
break; ntfy publishes the raw notification body and does not yet apply this
sanitization. `thegn doctor` performs an
offline configuration/request-shape probe and never posts a test message.

## The notifications overlay

The overlay opened by the `✋`/`✉` chip groups items by kind (needs input,
failed, finished, info) under a count line, and folds several items from one
pipeline batch or project into a single row with a count. `↵`/`→` expands a
group, `←` collapses it, `x` dismisses the row or group under the cursor, `D`
dismisses everything older than 24 hours, and `/` filters by text. Older items
sit in a collapsed **Older (N)** group and are not counted on the chip.
Notification staleness follows effective priority, so a promoted
worktree-created alert remains live after 24 hours.

## Approvals

Approval requests raised by agents and automations are pinned at the top of the
Notifications section in an Approvals group. Each row shows the description the
daemon computed from its own records, never the text the requester wrote, and
reads "unverified request" when no stored record vouches for it.

Press `↵`, `y` or `n` on a request to open its details: the full trusted
description, issue, stage, kind (lane land, rule arming, automation proposal or
outward action), commit, the worktree branch's current diffstat against its
base, worktree, age, and how long a grant lasts. Requests do not record who
raised them, so the requester reads "not recorded".

Inside, `a` approves, `r` rejects and `c` or `Esc` cancels. `y` and `n` do
nothing there, so holding the key that opened the details cannot answer the
request. The cursor starts on cancel and there is no time limit. A request that
was already answered opens read-only.

An unverified request can only be rejected here: `y` is refused with the reason,
and its details offer no approve choice. Requests for outward actions, such as a
Lead commenting on an issue, are recorded only in the daemon's memory, so they
read as unverified in the panel. Answer those from your phone, or check the
request and approve it with `thegn api call approvals.resolve` (see
[[pipeline-board]]).

Answering needs the daemon running, otherwise the status line says "approvals
need the daemon".

## Sound effects

The `[notifications.sound]` table controls the audible notification channel.
The default is `mode = "bell"`, which emits the terminal BEL; no audio file or
player is needed for a zero-configuration install. Custom effects are opt-in:
put a notification kind in `[notifications.sound.per_kind]` when that event
should use a file or trusted pack entry.

The available keys are:

- `mute` — globally disables sound while leaving the notification record and
  other channels intact.
- `mode` — `"bell"` (terminal BEL), `"chime"` (legacy generic file mode),
  `"command"` (legacy configured command mode), or `"off"`.
- `min_priority` — `"info"`, `"notice"`, or `"alert"`; sound below this
  priority is suppressed.
- `always_kinds` — notification kind names that bypass only `min_priority`.
  The defaults are `agent_done`, `agent_attention`, and `agent_failed`. Names
  must exactly match the notification catalog; padded or unknown names fail
  config validation.
- `suppress_focused` — when true, suppresses sound for the worktree currently
  in view; it does not suppress the inbox or other eligible channels.
- `pack` — an absolute or `~`-expanded trusted directory containing sound
  files. It is scanned once at startup and on reload, not once per event.
- `volume` — a finite `0.0..=1.0` provider hint. Players without volume
  support use their default volume; `thegn doctor` reports that capability.
- `chime_file` — the legacy absolute or `~`-expanded file for `mode = "chime"`.
- `command` — the legacy user-configured shell command for `mode = "command"`.
- `per_priority` — legacy command-mode overrides keyed by `info`, `notice`, or
  `alert`. Any other key fails config validation.
- `per_kind` — a map from the single notification catalog's snake_case names
  to sound references. Names must exactly match the catalog; padded or unknown
  names fail config validation.

`per_kind` values are deliberately not a command language. Accepted values
are `off`/`none`, `bell`/`terminal`, `builtin:bell`, `pack:<name>`, or an
absolute/`~`-expanded user file path. Bare pack names, relative paths, and
commands are rejected. For example:

```toml
[notifications.sound]
mode = "bell"
pack = "~/.local/share/thegn/sounds"

[notifications.sound.per_kind]
agent_attention = "pack:attention"
agent_done = "~/sounds/finished.wav"
queue_landed = "pack:merged"
test_failed = "off"
```

Pack and file references are trusted user configuration. Repository overlays
cannot introduce a pack, per-kind mapping, file, or command; configure those
globally or in the selected profile. A pack entry is resolved from the
startup/reload snapshot. Missing or unreadable references, missing providers,
and provider-unsupported formats fall back to the terminal BEL and produce a
best-effort diagnostic; they do not fail notification routing.

The pure sound policy applies gates before selecting a reference. The order is
global/route mute, DND and focused-worktree suppression, priority gates, a
matching rule's `sound`, `per_kind`, legacy `per_priority`, then the generic
`mode`. `always_kinds` bypasses only the minimum-priority gate. DND remains the
only quiet-hours schedule, and no sound control command or action is added.

The host selects an available provider using fixed argument vectors and plays
files on a bounded off-loop worker. On Unix, each helper runs in its own process
group and is stopped and reaped within a five-second lifecycle deadline; this
lets the worker continue with later queued requests after a hung helper.
Sound commands are bounded by that execution deadline, and their whole process
group is killed after it (a command that backgrounds work keeps running until
then).
On Windows the helper runs as a direct child under the same deadline: it is
killed and reaped then, but processes it starts are not contained until Job
Object support lands. Providers report supported formats and
whether they honor volume. Use `thegn doctor` to see the provider id and
availability, supported formats, volume capability, selected pack path, pack
entry count, and any fallback reason. Optional players and packs are
diagnostics, not doctor failures. Terminal-bell latches are coalesced; distinct
file jobs are queued best-effort and may be dropped if the bounded queue is
full.

## Over the tool surface

Two tools expose the inbox to agents (HTTP, CLI via `thegn api call`, MCP):

- `notifications.list` takes `kind`, `unread`, `since` (Unix seconds),
  `worktree` and `limit` (default 50, max 500). An unknown `kind` is an error.
  It returns `{notifications, unread_total}`.
- `notifications.ack` takes exactly one of `id`, `all` or `worktree` and
  returns `{acked}`. It skips approval requests so this tool cannot remove
  them from the owner's pending approvals.

Live changes arrive as opt-in event frames. Subscribe with
`thegn events tail --kinds notification,dispatch,automation_run`; a
subscription that names no kinds never receives them. Frames carry only ids
(`{"id": 7}`; automation runs carry `rule`, `run_id` and `outcome`), so fetch
the details with `notifications.list`.

Only notifications written by the daemon produce frames today. Notifications
written by the UI process produce none until a later phase moves those
producers into the daemon.
