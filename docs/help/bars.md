---
id: bars
title: Masthead & status bar
order: 7
contexts: [zone:masthead, zone:statusbar]
actions:
  [
    toggle-notifications,
    notify-dnd-toggle,
    notify-mode-cycle,
    attention-next,
    mark-all-read,
    open-ci,
    open-usage,
  ]
---

# Masthead & status bar

The top and bottom chrome bars. Both are focusable zones: `Ctrl-↑` from
the top pane row reaches the masthead, `Ctrl-↓` from the bottom reaches
the status bar (with the files drawer open, `Ctrl-↓` reaches the drawer
first); `Esc` returns to the center.

## Masthead (top)

The brand block and the app-tab chips on the left, and the
**stats cluster** on the right: the `[bars] top_right` widgets — by default
`cpu`, `mem`, `disk`, `gpu`, `temp`, `net`, `battery`, `weather`, `fleet`,
`date`, `clock`. With
the bar focused, `←/→` walks the stats and `↵` opens the stat's history popup
— `Esc`, `q`, or a click outside dismisses it. Clicking the empty right half
of the bar cycles the `[stats] refresh_rates` cadence. The cluster sheds
stats softest-first as the terminal narrows, in this order: `date`,
`weather`, `fleet`, `uptime`, `load`, `freq`, `swap`, `temp`, `disk`, `gpu`,
`battery`, `net`, `clock`, `mem`, `cpu` — so `cpu`, `mem` and `clock` are
the last to go and the
calendar stays reachable from the bar even on a cramped terminal; the brand
and the active app chip always keep their cells.

Clicking `cpu` or `mem` opens its history graph with a **breakdown** beneath
it: who is using the machine, as a tree of workspace → worktree → pane (tab
and program) → the heaviest processes in that pane, then thegn itself (UI and
daemon) and "outside thegn" — everything else. `cpu` orders the tree by CPU
(percent of one core, like `top`, with each row's share of the masthead total
beside it); `mem` orders it by resident memory. Panes of parked workspaces are
included. Only worktrees with live processes are listed (the heaviest eight),
with one "N idle worktrees" line for the rest — or "N unsampled worktrees"
while per-pane totals are unavailable, so nothing unmeasured is called idle. A
second click on the same stat still opens the full system monitor on that tab. Move the cursor through the
breakdown with `j`/`k`: `↵` on a process opens the Processes tab filtered to
it, where `k` kills it after a confirmation; `p` on a worktree or pane row
shows that row's processes there.
See [[system-monitor]] for how the attribution works.

The app-tab chips are buttons: the active app sits on the focus pill and the
others on a faint pill. Clicking a chip switches to that app, exactly like its
`Alt-1`.. keyboard chord; an app that failed to load stays put and says why on
the status line instead. When the sidebar is hidden, a `◌ sidebar hidden` chip
leads the chips (just `◌` on a narrow terminal) so you can see where it went;
clicking it cycles the sidebar like `Ctrl-Alt-s`, which brings back the full
tree. See [[sidebar]].

Activating the date or the clock opens the **calendar** — a month grid, the
day's agenda, and your world clocks. `Alt-d` opens it from anywhere. See
[[calendar]].

The `weather` widget shows one condition glyph and the current temperature
(`☀ 18°C`), and it is **off by default**: it draws nothing at all until you
set `[weather] enabled = true`, the same way `gpu` is inert on a machine
without one. Enabling it is the consent step — that is when thegn first
contacts a weather provider. Clicking it opens the same calendar popup, where
a `WEATHER` block carries the full reading. A reading past
`[weather] stale_after_secs` dims rather than colouring — staleness is a
caveat, not an alert — and past `hard_expiry_secs` the widget disappears
entirely rather than show yesterday's sky. See
[[calendar|the calendar page]] for the popup block.

The `fleet` widget shows the estimated hourly burn of your provider VMs
(`$0.46/h`), from the same read as `thegn fleet list`: every API-provider
`[env.*]` (fly, sprites, hetzner, digitalocean, daytona, machine0) is
inventoried and each VM is priced from the bundled price table or your
`[placement.price]` overrides. `+N` counts VMs with no known price. It turns
amber with a warning mark when a VM has no worktree (an orphan) or a
worktree's recorded VM is no longer listed by its provider. While the burn is
zero (every listed VM stopped, or no provider usage yet) and nothing needs a
warning or a price, the widget is hidden to keep the bar quiet; set
`fleet_always_show = true` in `[bars]` to keep the `$0.00/h` meter on the bar. Clicking it opens
the **fleet** popup: each VM's provider and env, id, state, size, `$/h`,
accrued cost, worktree (or `ORPHAN`) and age, then the totals (per-provider
hourly, today, month to date, and the next 24 h / 30 d at the current burn),
and any env that could not be read. When a `[placement.fleet_budget.*]`
limit is reached, a `budget` section at the top lists each provider's burn
against its limit (amber at `warn_hourly`, red at `max_hourly`, where new
sandboxes are refused). Long worktree paths show their tail. Every amount is an estimate, not a bill.

Sprites bill by usage, so they have no table price. The widget reads the
account's Sprites usage instead: today and month to date come from real usage,
and the burn is recent usage at the published CPU and memory rates, shown with
an `est.` suffix (`$0.12/h est.`). The read is account-wide, so sprites that
another host or session created on the same account count too (they show as
unrecorded in `thegn fleet list`). Spend billed today keeps the widget on the
bar even while nothing burns. When the usage API reports an incomplete window
or a usage read fails, the figure is a lower bound: the failed window
contributes zero and the widget shows `≥` before it (`≥$0.12/h est.`),
rounding partial hourly values down to cents (`$0.004/h` displays as
`≥$0.00/h`). The marker remains visible for a zero-valued partial or failed
reading, including with an empty fleet. Its popup lists "sprites usage: partial
window: lower bound". A
`[placement.price]` entry for `sprites` takes precedence over usage pricing.

The meter is one combined burn: provider VMs plus **metered AI spend**, the
pay-per-token cost the model proxy recorded over the trailing hour (see
[[ai-usage|AI account usage]]). Subscription plans are not counted; they stay
in the usage gauge. The hide-at-zero rule applies to the total. The popup adds
a **metered AI** block with the AI burn, today (UTC), month to date, and a row
per backend/model; it says when a cost is estimated from the price table or a
request had no known price. With the model proxy off, AI spend is zero.

In the popup, `↑`/`↓` (or `j`/`k`) select a VM. On a VM bound to a worktree,
`s` stops it and `d` destroys it, each after a confirmation. Stop parks the VM
(fly stop, machine0 suspend) and `thegn env up` resumes it. Destroy pulls the
VM's commits back first, then deletes the VM; if the pull-back fails it
refuses and the VM stays. Either way the panes in that worktree end. The
confirmed action runs `thegn env down [--stop] --worktree=<worktree>` in a new
tab, so its output stays visible, and it never passes `--force`. The popup
shows the result at the next fleet read. An orphan VM (no worktree) takes no
keys: remove it with the provider's console. `esc` closes the popup.

The widget is inert by default: it costs nothing and draws nothing until an API-provider env
exists and `fleet` is in a bar. Then it reads 15 seconds after launch and
every 5 minutes while a VM runs or the popup is open, and every 30 minutes
otherwise. Adding your first provider env takes effect at the next bars
reload or restart.

Their format strings are `[bars] date_format` and `clock_format` (chrono
strftime). Both are checked when config loads, so a typo warns and falls back to
the default instead of failing mid-render. The clock wakes only on minute
boundaries unless a format actually renders seconds (`%S`, `%T`, `%r`, `%X`), in
which case it ticks once a second.

The `net` widget's icon follows the active connection: Ethernet or Wi-Fi when
the default route (or the only active link) is a known wired or wireless
interface, and a generic network icon for VPN or tunnel routes, several active
links, an unknown medium, or platforms where thegn cannot read the route
(currently everything except Linux). The shipped default `[stats] net_icon`
automatically picks the glyph from `[stats.net_icons]` (Wi-Fi, Ethernet, or
generic). Setting `net_icon` to any other value pins a fixed icon that ignores
`[stats.net_icons]`. Traffic numbers always cover every non-loopback interface.
`thegn doctor` shows the selected path and why (`net path`).

## Status bar (bottom)

- **Left:** the `?` help chip (click for the context-sensitive page `F1`
  would give), the mode chip, the removable `drawer` presence widget, and the contextual key hints — the keys that
  work _right now_, for whatever owns focus. The hints follow you: sidebar
  keys while the sidebar is focused, section keys while the panel is, and
  in the git-family sections only the keys that dispatch at the panel's
  current width (`e widen` stands in for the action keys at the resting
  width).

The `drawer` widget is configured in `[bars].bottom_left` and is shipped
before `keyhints`, so it remains visible when narrow terminals shed hints. It
uses the folder glyph and the dim `drawer` label while closed; an open drawer
uses the accent color and names its active occupant. A count is appended when
more than one valid drawer occupant exists, and the built-in files occupant is
always counted. Clicking the widget performs the same files-drawer toggle as
`files-drawer`; it is not a separate focus zone.

- **Right:** the `[bars] bottom_right` widgets (`pr`, `tests`, `loc`,
  `disk`, and `status` — the transient status message, which clears itself
  after a few seconds), then the badge cluster: the do-not-disturb / routing
  mode chip, the attention `✋` chip (or the quiet `✉` inbox count),
  `offline`, CI, PR-queue, disk-warn, share `⇅`, media `▶`, zoom / max /
  `LOCKED` / `SYNC`. The merge queue is not in the default bar; add `"mq"`
  to `bottom_right` for a compact scoped summary.
- **Far right:** the always-on **daemon/status indicator** — a single glyph,
  no label. It is the one badge that is never silent, since it is a persistent
  affordance rather than an alert.

When the bar is too narrow for everything, the free-text status message is
clipped first, then items are shed in this order: the `loc`, `tests`, `pr`
and `disk` widgets, `status`, other widgets, then the quieter badges (media,
ingress, disk warning, network, usage, notifications, PR queue, merge queue,
CI, zoom, maximized, sync, attention). The attention `✋` chip is the last
badge to go; the `LOCKED`, help and daemon chips are never the ones to go.
When a locked bar gets too narrow for the full label, `LOCKED` shortens to its
lock glyph so it and the daemon indicator can stay visible together. They take
the remaining cells before the help chip and key hints.

The `loc` and `disk` widgets are **measured in the background**, not computed
per frame: a `du` and a `tokei` walk are both far too slow to sit on the render
path. A worktree you have never opened gets both within a second or two of being
created or switched to, and they refresh on the `[loc]` / `[disk]`
`scan_interval_secs` cadence after that — plus, for `loc`, whenever you actually
edit the worktree you are in (`[loc] watch_invalidate_secs`). Background
worktrees are only re-counted when their git state moved (a commit, checkout or
`git add`, or a new file at the root), and the size of the worktree you are in
is re-measured at most every two minutes. Between sweeps both scanners do no
work at all. In steady state, with the default settings:

| lane                           | worktrees | rows examined per round | effective refresh | work per window                                                                      |
| ------------------------------ | --------- | ----------------------- | ----------------- | ------------------------------------------------------------------------------------ |
| `loc` (900 s, 2 walks a round) | 50        | 64                      | 900 s             | 1 round, about 300 `stat`s; walks only for changed worktrees plus the one you are in |
| `loc`                          | 222       | 111                     | 900 s             | 2 rounds, about 1,300 `stat`s per 15 min, then idle                                  |
| `loc`                          | 1,000     | 500                     | 900 s             | 2 rounds, about 6,000 `stat`s per 15 min, then idle                                  |
| `disk` (45 s, 4 walks a round) | 50        | 128                     | 45 s              | 1 round per 45 s, about 9 `stat`s/s; `du` only for changed worktrees                 |
| `disk`                         | 222       | 222                     | 45 s              | 1 round per 45 s, about 40 `stat`s/s                                                 |
| `disk`                         | 1,000     | 512                     | 90 s              | 2 rounds per 90 s, about 90 `stat`s/s                                                |

`max_scan_per_round` still bounds the walks in a round; how many worktrees a
round may _look at_ adapts to how many you have, so the scanners always reach
an idle state. Past about 1,000 worktrees (more if you raise `max_scan_per_round`
above the 512-row examine bound, which then becomes the bound) the refresh
interval is stretched rather than examining more per round. A chip that is absent means "not
measured" — remote and provider worktrees are deliberately never measured on the
host (their checkout lives in the env, so the host path would be a stub), and
neither widget ever prints a placeholder zero. Turn either off with
`[loc] enabled = false` or `[disk] show_sizes = false`, which also hides
whatever was already measured.

Submodules deliberately have different disk and LOC boundaries. `disk` answers
“how many physical apparent bytes are laid out here,” so a populated submodule
directory is included once in its superproject. `loc` answers “how much source
is owned by this worktree,” so it excludes every normalized submodule directory
and recursive descendant. A gitlink never creates a synthetic second worktree
row; if that repository is independently registered as a worktree, its own row
may receive its own measurements.

The hint strip is the quick reference; this help (`F1`) and the
[[keybindings]] page are the complete one.

## Daemon / status indicator

Pinned to the far right of the status bar, one glyph reports how this
instance relates to the pane daemon:

- `○` **non-persistent** — the focused pane runs inline; quitting ends it.
- `◆` **persistent** — the focused pane is daemon-backed: quitting detaches
  it (the process keeps running) and the next launch reattaches.
- `▲` **server** — this instance's daemon is serving remote thin clients.
- `▽` **client** — attached to a pane daemon on another machine.

(On ASCII terminals these degrade to `o`, `*`, `^`, `v`.) Activating it — a
click, or `↵` with the bar focused — opens the **status modal**, a scrollable
dashboard (`j`/`k` or the arrow keys, `esc` to close):

- **daemon** — role, PID, version, host, uptime, heartbeat age (`healthy` while
  the daemon is still discoverable, `stale` once its heartbeat lapses), registry
  id, transport, endpoint and scope paths, serve address, and the live
  `[daemon]` policy: how long a detached pane stays warm (`lease_grace_secs`),
  when an idle daemon exits (`idle_exit_secs`), whether new panes route through
  it at all, and how many of the panes on screen right now would survive a quit.
- **sessions** — every session the daemon owns: id, program, worktree, size,
  attached clients, age, and the warm-lease countdown for detached ones. Read
  live from the daemon when you open the modal and re-probed every few
  seconds while it stays open; a list that could not be refreshed is marked
  `as of N ago` in amber, and a daemon that stops answering drops the chip
  back to `○` straight away.
- **thegn process** — resident memory (RSS), this process's over the pane
  daemon's in one stacked plot, plus the daemon's CPU and memory trends.
- **plugins** — one row per plugin that has called a host verb or filled its
  queues, cumulative since thegn started: `busy` (host calls in flight now),
  `refused` (dispatcher full or the plugin's in-flight cap), `timeout`, `lost`
  (session closed or dispatcher down before the call ran, or the reply could
  not be written) and `drops` (plugin events thegn dropped or refused because
  the plugin's queue was full). A `bridge` column shows
  `timeout/cancel/late/malformed/closed` for a provider plugin's `provider.call`
  bridge: calls that hit the reply deadline, calls the caller dropped, replies
  that matched no waiter, replies the bridge could not classify, and calls woken
  by a session close; it restarts at zero when the plugin restarts. The session
  decoder rejects live replies with neither or both of result and error, so
  those calls time out instead.
  Amber means nonzero; the section is absent
  while every counter is zero. Refreshed when the modal refreshes, not live.
- **loop** — the event-loop rollup: wakes/s, render / input / flush / drain /
  switch latency, the frame mix, PTY throughput, and the idle and render-busy
  ratios. Populated only with `THEGN_PERF=1` (or while the Telemetry panel
  section is open); otherwise it says so. Render and `input→submit` show
  p50 · p95 · p99; `input→sink` and `submit→sink` show p95 · p99. Below 20
  samples, render/input show p50 and the sink rows show p99 with `n=<count>`
  and `(sparse)`; empty windows say `no samples`.

The modal narrows gracefully: below ~70 columns the two-column key/value grids
fold to one and the session table sheds its worktree and size columns.

## Notifications & attention

The badge cluster carries its own actions (palette-runnable, all
bindable): `Ctrl-Alt-i` toggles the notifications panel section
(`toggle-notifications`), `Ctrl-Alt-d` toggles do-not-disturb
(`notify-dnd-toggle`), `Ctrl-Alt-m` cycles the routing mode
(`notify-mode-cycle` — modes come from `[notifications.modes]`; with none
configured it reports `default`), `Alt-Shift-R` marks everything read
(`mark-all-read`), and `Alt-a` jumps to the next item that needs you
(`attention-next`). While do-not-disturb or a non-default mode is on, a
`● dnd` / `◉ <mode>` chip appears at the head of the badge cluster.
Activating the CI badge opens a **CI runs** popup (`↵` view, `o` open, `r`
reruns failed jobs, `R` reruns all jobs, `c` cancels after a second press; on
GitLab, `r` retries failed and canceled jobs and `R` is refused); the
palette's `open-ci` action opens the Work ▸ CI
panel section instead.

There is **one attention chip**. `✋ N` counts what needs you: worktrees at
a needs-you tier (blocked on input, failed, finished-awaiting-review) plus
unread alert-priority notifications not already covered by one of those
worktrees — red while anything is blocked/failing or an alert is unread,
amber when only finished work waits. When nothing needs you but
notice-priority rows are unread, a quiet blue `✉ N` takes its place;
info-priority rows never show on the bar. (Older builds had a second `⚑`
inbox flag beside the hand; one failed pane lit both.)

An agent's own "I need you" — the `OSC 9` / `OSC 777` signal a coding CLI emits
when it hands the turn back — is **live state, not an inbox entry**: it shows as
the sidebar dot and the `✋` chip and clears the moment you answer. It reaches
the notification list only if you turn on
`[notifications] agent_attention_inbox`.

The `✋`/`✉` chip, the opt-in `mq` widget, and the PR-queue chip all open the
**one unified surface**: a count line (_N need input · N failed · N finished ·
N info_), then the items grouped by kind, then _Merge queue · Other repos ·
Logs_. It is sized to the terminal and shows **only unread** rows (read
history lives in the panel's System ▸ Notifications section behind its
show-read toggle). Several items from one pipeline batch or project fold into
one row with a count ("Pipeline b313 — 23 need input"): `↵` or `→` expands
it, `←` collapses it. Anything first raised more than 24 hours ago is stale:
it sits in a collapsed **Older (N)** group at the bottom and is not counted on
the `✋` chip. `/` filters by text (`Esc` clears the filter), `D` dismisses
everything stale, and `x` dismisses the row **or the whole group** under the
cursor. Moving the cursor never marks anything read. One clear/dismiss
convention holds throughout: `x` dismisses the row under the cursor and it
leaves the list in place, the popup staying open (on a needs-you row that
quiets the worktree **and** retires its inbox rows); `a` clears all — the same
total clear from every row — and closes the popup.
Merge-queue rows act in place — `l` lands a gated-green branch, `r`
retries a blocked one, `x` removes it, `m` jumps to the full Work ▸ Merge
queue section. (In the panel's System ▸ Notifications section and in this
popup, `a` asks for confirmation before clearing. In the panel it ignores an
active filter. `Alt-Shift-R` still marks everything read immediately.) Ephemeral confirmations
("Landed") surface as transient toasts — the passing view of routed events
that also land in this inbox — and direct acknowledgements ("Text copied")
are toasts only.

### Scope: this repo by default

The `✋` chip, the "Needs you" list, and `Alt a` (jump to next) are **scoped
to the active worktree's repo**, like the notification inbox — a sibling
repo's failing CI shouldn't nag you in the repo you're working in. Nothing is
hidden: worktrees elsewhere are counted as a dim `+N` beside the chip and
listed under **Other repos**, still one `↵` away (which switches project if
the worktree's tab isn't open). A terminal tab scopes to its session's repo.
Press `g` in the panel's System ▸ Notifications section to widen every scoped
view to all worktrees, and again to narrow back.

### Clearing, and what "clear" covers

`a` — in the inbox, in the unified surface (from any row), and as
`Alt-Shift-R` — is the clear. It marks the notifications the current scope shows read (this
repo's + host-global rows by default; every repo's only under the `g`
all-worktrees view) **and** acknowledges the live needs-you signals,
including the worktree you're currently on. In the unified popup, `a` asks for
confirmation first; `Alt-Shift-R` still clears immediately. That second
half matters: "CI failed", "PR has conflicts" and "changes requested" are
derived from the PR/CI caches rather than from an inbox row, so marking
notifications read alone would leave the `✋` chip lit and it would reappear
on the next refresh. Use `x` on a "Needs you" row to quiet just that one.

An acknowledgement is bound to the **episode** it was made against — the CI
run, or the PR's head commit. So it survives restarts, refreshes, and being
temporarily outranked by something more urgent; but a new run, or a new push,
is a new episode and does raise the signal again.

While a worktree's CI refresh is failing, a cached running or pending run no
longer counts as "CI running" toward working attention because no live result
backs it (pending PR checks still count). A cached failed run still counts.
This working-tier signal does not count toward the `✋` needs-you chip.

## AI account usage

The `◔` gauge shows the most-consumed rate-limit window across your AI coding
accounts, with its reset countdown — green, amber past `[usage] warn_percent`,
red past `crit_percent`. Unlike the badges above it is not silent when healthy: it
reports a level, not an exception. Activating it — or `Alt-u`, the `open-usage`
action — opens the per-account overlay.

See [[ai-usage|AI account usage]] for tracking several accounts, where the
numbers come from, and the `[usage.alerts]` warning thresholds.
