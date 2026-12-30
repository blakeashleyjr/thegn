---
id: system-monitor
title: System monitor
order: 8
actions: [open-monitor, open-pipeline-board]
contexts: [overlay:monitor]
---

# System monitor

A tabbed, live view of what this machine is doing: Overview, CPU, memory,
temperature, network, disk, GPU, power, processes, containers, and notifications.
`Ctrl-Alt-Shift-M` opens it (the capital `M` in the binding is the Shift —
`Ctrl-Alt-m` is the notification-mode cycle), or run **System monitor** from
the command palette. Pressing the same chord again closes it. `Ctrl-g` still
toggles the key lock rather than dismissing the monitor.

You can also get here from the masthead. Focus the top bar with `Ctrl-↑`, walk
to a stat chip with `←`/`→`, and press `↵` — that opens the chip's own popup;
press `↵` again (or `M`) to expand it into the full monitor at the matching tab.
Chips that can expand say so in their top-right corner.

## Tabs

`Tab` and `Shift-Tab` walk the tabs; so do `←`/`→` and `h`/`l`. Each of the
first ten tabs carries its number, and typing that number jumps straight to it —
`1`–`9`, then `0` for the tenth. If every optional tab appears, Notifications
is eleventh and has no digit key.
The numbers count the tabs you can actually see, so `2` means the same thing on
a laptop and on a GPU-less server. On a terminal too narrow for the whole
strip, the bar scrolls to keep the active tab whole and marks the tabs scrolled
off each end, rather than clipping the tab you are on.

Tabs only appear when their source is available — the Power tab appears when a
battery, power rail, platform profile, or mains/USB power source is available,
and the GPU tab appears when a GPU reports utilisation. AMD cards and APUs
use sysfs, NVIDIA uses NVML when its library is installed and falls back to
`nvidia-smi`, and Apple silicon uses its system GPU reader. A metric that
disappears while you are looking at it (an unplugged battery, an unmounted
disk) moves you to a tab that still has something to show.

On **Apple silicon**, temperatures come from the machine's HID thermal sensors
rather than the SMC keys that only exist on Intel Macs — so the temperature tab
works there, showing the per-die sensors plus storage and battery. If a future
macOS stops exposing them, the tab hides rather than showing zeroes.

When a tab has several panels, `f` and `F` focus the next and previous panel,
and `z` zooms or unzooms the focused panel. In normal monitor navigation, `Esc`
leaves zoom before closing the monitor. The footer shows the `f panel` and
`z zoom` hints only when more than one panel is placed, and `z unzoom` while a
panel is zoomed; the tab bar shows
`+N hidden` when panels do not fit. On a tab with a single panel, these keys do
nothing, and the footer leaves them out.

## Reading the graphs

Compact axis labels keep negative signs when they shorten large values, and
remain within the graph's five-cell gutter.

A plot whose history does not cover the whole window is labelled `partial`.
When the retained data starts inside the window, the label says how much is
covered, for example `partial: last 3m of 15m`.

Every plot has "now" at its right edge. Three toggles change how the history is
drawn, and each one is remembered **per tab** — so CPU can sit on a ten-minute
log scale while Network stays on a live linear one.

- `[` and `]` narrow and widen the **time window**, stepping along the rungs of
  `[monitor] window_ladder` — 30 seconds up to 24 hours out of the box, starting
  at `[monitor] default_window`. A custom ladder may end in `all`, meaning
  everything collected. The ladder is configurable, so the footer always names
  the rung you are actually on rather than a list from the manual. The monitor
  currently keeps about an hour of history; wider rungs show the available
  history, which the header reports (`1h · 4m of history`) rather than implying
  an hour of flat readings.
- `g` cycles the **graph style**: filled area, line, or a single-row sparkline.
  Sparkline mode collapses each block to one row, which is how a machine with a
  dozen thermal sensors fits on one screen.
- `s` cycles the **scale**. `window` scales against the tallest value in view,
  which shows shape but hides magnitude; `fixed` uses the metric's real full
  scale, so a quiet signal reads honestly quiet; `log` spreads out a rate that
  spans orders of magnitude. Metrics with no natural ceiling — network rates,
  load average — fall back to `window` under `fixed`, since there is no honest
  number to divide by.

On the Overview, CPU, Memory, Thermal, Network, Disk and Power history
graphs, leading gaps before the first reading stay blank; later gaps carry the
last reading forward.

The dashboard takes the masthead's samples rather than running a second
sampler, so history starts at launch and keeps filling while the tab is
hidden. The gap tolerance follows the masthead's sampling rate.

`Space` **pauses**. That freezes the picture and shows a paused marker in the
tab bar. The history graphs keep recording at the normal, non-live rate, so
resuming shows no gap; the monitor's detailed sampler stops until you resume.
That makes a paused monitor cheaper than a live one.

On the Overview, CPU, Memory, Thermal, Network, Disk, Power and Containers tabs,
and on the GPU tab when an amdgpu device is present, the sampler reads only what
the panels on screen need. The other tabs, and the GPU tab on other hardware
(where it keeps the NVML-backed sections), still read every collector.
When paused or covered, the monitor's detailed sampler parks; nothing runs once
the monitor is closed.

Note two deliberate differences from the other overlays: `Space` is pause here
(use `PgDn` to page), and `g` cycles the graph style rather than jumping to the
top (use `Home` or `G`).

`j`/`k` and the arrows scroll; `PgUp`/`PgDn` page; `Home` jumps to the top, and
`End` or `G` jumps to the bottom. `Esc` or `q` closes, as does a click outside
the box. `Ctrl-C` closes even while the filter or a confirmation is open; it
never counts as a typed `c`. `Ctrl-G` and Alt/Super chords pass through, and
other Ctrl chords do not count as typed keys or confirm an action.

On the **list** tabs — Processes, Disk and Containers — those same
keys move a **row cursor** when rows are present: the highlighted row moves
and the view follows it, so the row an action key acts on is always a row you
can see. When no rows are present, navigation scrolls the viewport instead;
`Home` goes to the top, while `End` and `G` go to the bottom.

`?` (or `F1`) opens this page without leaving the monitor. The footer
advertises only the keys the tab in front of you actually has: the graph
toggles appear on the graph tabs, the row actions on the tab that owns them,
and `spc` pause on every tab.

## Overview

Overview is the default landing tab. It summarizes CPU and per-core activity,
load and pressure, memory health, network rates, disk activity, thermal state,
power when there is a battery reading or a detected power supply, and
process/container counts. Panels appear when their source has a reading; absent
readings use the terminal absent mark.

## CPU

The CPU board shows total busy history and the current user, system, iowait, and
steal shares, plus a per-core busy heatmap. The `Cores (L3)` panel labels known
performance/efficiency cores with P/E badges and adds an `L3<n>` tag (such as
`L30`) when the cache group is known; missing topology stays unlabelled. The
CPU tab is a list: `j`/`k`, arrows, `PgUp`/`PgDn`, `Home`/`End`, and `G` move the
core cursor, and the selected core label uses the monitor selection highlight.
Press `Enter` (`↵ core`) to toggle the `cpu.core` panel in the C-states slot.
It shows six rows of busy history, current mode shares, that core's frequency
policy, C-state residencies, and package/die/core topology with SMT siblings.
The `C states residency` panel shows C0 and reported C-state residency per core.
Frequency, load/pressure, IRQ/softirq, and scheduler wait have separate panels. On
hybrid Linux CPUs the Frequency panel and the Power tab policy rows tag each policy
`perf` or `eff`, and the Frequency summary adds `hybrid <n>P/<n>E`.
Panel focus (`f`/`F`), zoom (`z`), and Escape follow the monitor board controls.

## Memory

The Memory tab is a panel board. `memory.composition` shows total, available,
used, free and the component breakdown with bounded usage history from the
selected telemetry window, scaled against total memory; frame samples and
telemetry history use separate rings. At large sizes it adds bounded anon,
cache, slab and free small multiples against total memory. `memory.verdict`
summarizes memory health; `memory.pressure` shows PSI some/full pressure and its
history; `memory.swap` appears when swap exists and includes selected-window
history scaled against total swap, plus zram original, compressed and device
sizes when available; `memory.paging` shows reclaim, scan and refault histories
with labelled window peaks alongside current rates; `memory.kernel` shows minor
and major fault
histories, page-in/out rates, THP and hugepage details, and dirty/writeback
histories; and `memory.limit` shows the process cgroup
limit and thegn.slice usage history. Pressure and slice-limit histories advance
only when their collectors sample. A missing limit is shown as
`—`; when every cgroup level is unlimited, the panel says `no limit`. Use
`f`/`F` to focus or unfocus a panel,
`z` to zoom it, and `Esc` to step back through focus and zoom. The memory and
swap masthead chips expand into this tab.

## Thermal

The Thermal tab shows the CPU package trend, per-core temperatures, the sensor
table with bounded per-sensor history, GPU temperatures and telemetry, thermal
zones with trips, and a per-core history heatmap. When hwmon reports a fan, the
`thermal.cooling` panel shows its rpm, target, bounded history and paired sensor
hint. Its history is scaled against the labelled session peak, so the plot
shows relative fan speed when no hardware maximum is available. Pairing is the
temperature sensor with the strongest recent correlation; it is an approximate
hint because missing sensor samples can shift the alignment. The zones panel
also lists passive cooling devices as engaged/total by type. Temperature bars
and sensor sparklines use a published max or critical threshold; sensors
without one show the reading without a bar or sparkline. GPU temperature
history shows its 80/95 C thermal ramp. Missing readings use the absent mark;
no reading is displayed as zero. Panel demand follows the panels placed on
screen: `thermal.package`, `thermal.cores`, `thermal.sensors`, `thermal.zones`,
`thermal.gpu`, `thermal.heatmap`, and `thermal.cooling` when a fan exists. Use
`f`/`F` to move panel focus, `z` to zoom the focused panel, and `Esc` to unzoom
before closing the monitor. The temperature masthead chip expands into this
tab.

## Network

The Network board has panels for mirrored receive/transmit throughput,
interfaces, error/drop health, and Wi-Fi. The throughput plot uses telemetry
history; interface rates and Wi-Fi signal use sampled per-interface rings. The
interface spark peak follows live links. The Wi-Fi panel shows the SSID, a
masked BSSID, frequency and width, signal and
average signal, retry/failure counts, and connection time. Its sparkline uses a
labelled −90 to −30 dBm scale. Totals count physical links only, so VPN traffic
is not double-counted. Interface rows keep idle and down links visible, and
fold interfaces beyond the eight tracked interfaces into an `other` row. Use
`f`/`F` to focus a panel, `z` to zoom it, and `Esc` to step back through focus
and zoom.
The Owners panel shows TCP byte rates by pane, container, app, unit or slice
from socket cgroups, with short history sparks. It refreshes every five seconds
while the tab is visible and works without elevated privileges; UDP, QUIC and
other traffic appears as the unattributed remainder.
The network masthead chip expands into this tab.

## Disk

The Disk tab is a panel board. `disk.io` shows aggregate read/write throughput
with ↓ for reads and ↑ for writes, plus its selected-window history with the
actual peak values and units. Per-device history rows follow physical devices,
so virtual devices do not leave empty rows. `disk.pressure`
shows I/O PSI on a 0–100% scale. `disk.devices` shows device rates and utilization
with each trend's peak labeled. `disk.filesystems` shows each mount point,
filesystem type, used/total space, and a fill gauge; it does not show available
space as a separate column; `+N` marks further mount points of the same
superblock folded into that row. Capacity uses the shortest accessible mount
point for that filesystem; if that mount cannot be read, the sampler tries the
next alias and omits the row only when all aliases are unreadable. `disk.slice`
shows thegn.slice I/O totals,
interval rates, and their actual history peaks. Each placed panel requests only
its own collectors; `disk.worktrees` uses the background `[disk]` scanner cache
and requests no collector. At seven rows tall, `disk.io` keeps separate rows
for aggregate read and write history and omits device plots that cannot fit
inside the panel border.

`disk.worktrees` lists each cached worktree's total size, reclaimable `target/`
size, and measurement age; its title gives the total reclaimable on this
machine, without worktrees that live on another host. It
does not show a time-to-full projection. Aggregate worktree bytes count nested
in-repo checkouts once, and reclaimable bytes include each registered
checkout's own `target/` directory. Sizes use binary units and roll into the
next unit instead of displaying 1024 of the current unit. The optional
`[stats.alerts] disk_eta`
rule (off by default) still uses recorded free-space history and fires when its
runway drops below the configured number of hours. An empty cache says “no
cached sizes yet”.
A worktree seeded onto an SSH host is measured on that host, at most once every
ten minutes, and shows no size until the host has answered. Idle and low-disk
cleanup of its `target/` run there too, judged by that host's own free space.
Opening the tab never starts a `du` walk, and a stale row shows its age rather
than blocking on a rescan. `j`/`k` and the arrows move the highlighted
worktree, and the panel scrolls to keep that row visible. `x` opens the existing
clean confirmation for the highlighted row while the Worktrees panel is on
screen. On a worktree that lives on another host, `x` refuses and says so,
because that `target/` is not on this machine. Cleaning keeps the checkout and removes only regenerable build artifacts
off the event loop; the row updates after the next measurement. Use `f`/`F` to
move panel focus, `z` to zoom, and `Esc` to unzoom before closing the monitor.
The Disk masthead chip expands into this tab.

On Linux, `thegn doctor` also reports Disk health from UDisks2 when available,
including health, critical warnings, wear, spare, read/write totals, power-on
time, and the last four serial characters. Missing serial or health values
show `n/a`; temperature also shows `n/a` when UDisks2 has no valid reading. A
partial report still lists the drives it could read and gives the reason; if
UDisks2 is unavailable, it says `n/a (udisks2 unavailable)` and gives the
reason. On other platforms the reason is `unsupported on this platform`. The
check does not prompt.

## GPU

On AMDGPU, the GPU tab has device, engine, memory, and clocks panels. The engine
panel plots verified SMU gfx, media, VCN, UMC, and available IPU activity rings
on a labelled 0–100% scale, alongside engine busy history. Memory and clocks
panels plot each device's VRAM/GTT use, clock level, and power against its
reported cap on labelled 0–100% scales when readings are available. A runtime-
suspended card is not woken to sample it; its values are shown as unavailable
rather than zero, with a gap in each history plot for the suspended interval.
Missing per-sample readings also leave gaps instead of being drawn as zero. On
APUs, shared memory is labelled `shared vram`.

On NVIDIA and Intel, the tab keeps the legacy GPU readings because this board's
engine counters are AMDGPU-only. The GPU masthead chip expands into the tab. When
several cards are available, it shows the busiest awake card.

On NVIDIA, the masthead uses NVML in process when `libnvidia-ml.so.1` is
installed; otherwise it reads through `nvidia-smi`. Sampling pauses only while
every NVIDIA card is runtime-suspended. If NVML does not start again after a card
wakes, the masthead falls back to `nvidia-smi`. The fallback combines rows
for all GPUs: it shows the maximum utilization and temperature, and sums
available memory and power. A row with unavailable utilization can still
contribute its other readings.

## Power

The Power tab has three panels: `power.rails` plots labelled socket, APU, core,
gfx, system, and powercap-zone bands against its labelled ceiling;
`power.battery` plots charge against 100%, energy
against battery capacity, and draw magnitude against its labelled peak with the
current signed direction shown; and `power.policy` shows profile, boost, and EPP
as status chips. Frame and telemetry histories use separate scales. Unavailable
readings use the platform's absent or warming mark.
Panel focus and zoom use `f`/`F` and `z`. The tab appears when a battery, power
rail, platform profile, or mains/USB power source is available; the battery
masthead chip opens it.

## Processes

The Processes tab lists the heaviest processes by CPU and by memory, with
thegn's own panes and its pane daemon called out in the `owner` column.

The table fits its default columns to the available width. Today it shows PID,
owner, CPU%, the CPU bar, RSS, and the sampled command name; tree indentation
stays inside the command column. The command is the sampled process name, not
its argument list.

At 120 columns and wider, a summary above the table shows task, thread and
kernel-thread totals; R/S/D/Z/T/I state counts; new and exited process counts
since the previous pass; and a CPU/RSS breakdown for the UI, daemon, panes and
other processes. The pane row also shows its process count. The D count uses
the warning tone when any process is in disk wait. The first pass leaves CPU
and new/exited values unknown until their baselines are available.

- `c`, `m`, `n`, `p` sort by CPU, memory, name, or PID.
- `r` reverses the sort direction.
- `/` opens an incremental, space-separated AND filter (type to narrow,
  `Backspace` to edit, `Enter` to apply, `Esc` to clear). A bare word matches
  process name, PID, or owner, with text matched case-insensitively. Field terms
  include `user:blake`, `wt:feat`, `cpu>10`, `mem>1G`, `age<5m`, `pid:42`,
  `pane:3`, and `owner:thegn`; `!term` negates a term. `cpu`, `mem`, `age`,
  `pid`, `pane`, `owner`, and `wt` are the fields
  currently applied. `wt:feat` matches the worktree's name or directory name
  (contains, case-insensitive) and `wt=name` its exact name; only processes in
  a pane have a worktree. `user`, `ctr`, `s`, `io`, and `thr` are recognized but
  currently ignored; ignored and malformed terms are listed in the header.
  `Esc` backs out of the filter first — it does not close the monitor while a
  filter is open or applied: the first `Esc` clears it, the next one closes.
- `t` toggles a tree view grouped by the sampled parent chain. Because the tab
  only keeps the heaviest processes, a child whose parent fell outside that set
  is hoisted to a top-level row and marked with a leading `…`, rather than
  hiding it or enumerating every process on the machine.
- `x` signals the selected process — the row under the cursor, which the arrows
  and `j`/`k` move and the view follows, so it is always a row on screen. It
  always asks first: the confirmation names
  the PID, process name, and owner, so a pane-owned build is recognizably
  thegn's own. On Unix, the first `x` sends a graceful terminate (SIGTERM);
  pressing `x` again on the same process offers a hard kill (SIGKILL) as a
  separate, explicit step. On Windows, each `x` confirms a hard
  `TerminateProcess`. A signal whose sampled process changed or left the
  displayed list is refused with “process changed or left the sampled
  list; select it again”. A signal that fails — no such process, permission
  denied — is shown in the footer, never silently swallowed. When process
  identity cannot be pinned, the signal is refused and the reason is shown in
  the footer. `x` and `X` refuse thegn's own UI process, its pane daemon and
  the processes it runs under, reporting “the tree contains thegn itself; not
  signalled” without sending anything.
  This is a local, terminal-only action: it is not exposed to the
  CLI, the control API, or any remote surface.
- `X` opens the platform signal menu: `t` TERM, `i` INT, `h` HUP, `k` KILL,
  `s` STOP and `c` CONT on Linux and macOS; Windows offers `t` TERM. All
  platforms also offer `r` TERM tree. Choose by letter or with the arrow keys
  and Enter. TERM, INT, HUP and CONT are sent immediately; KILL, STOP and TERM
  tree ask for `y` confirmation (or `n` / `Esc` to cancel). On Windows, TERM
  is a hard `TerminateProcess` and asks for `y`. The selected PID and start
  time are checked again before delivery. STOP pauses a process and CONT
  resumes it.
  TERM tree sends TERM to the selected process and its descendants in the
  sampled process list, deepest first, checking each process identity before
  signalling it. It refuses a tree containing thegn and reports sent, vanished
  and refused counts. Descendants outside the sampled list are not signalled.
- `=` opens a renice confirmation showing the current and proposed nice values.
  Use `+` / `-` to adjust within `-20..=19`, `y` to apply, or `n` / `Esc` to
  cancel. The selected PID and start time are checked again before applying;
  a changed or missing process is refused. Permission errors while lowering
  nice are shown and never retried. On Windows, nice values represent priority
  classes, so a one-point adjustment can remain in the same class.
- `I` opens the Linux-only ionice confirmation. `+` / `-` cycle through idle,
  best-effort levels 0–7 and realtime. A process with no explicit I/O priority
  is treated as the kernel's default best-effort level 4. Realtime requires
  root; permission errors are shown and never retried. The selected PID and
  start time are checked again before applying.

Enumerating every process is the one genuinely expensive reading thegn takes, so
it only happens while this tab is open and unpaused — closing the tab stops it
entirely. The first sample after you open the tab shows `—` for CPU, because
CPU is measured as a change between two readings and there is not yet a previous
one.

Processes inside a `podman` or `docker` pane are attributed to the sandbox
rather than to the pane: the real work runs in a different PID namespace, where
the host cannot see it. `bwrap` panes attribute normally.

Set `[monitor] processes = false` to disable the tab entirely, and
`[monitor] proc_rows` to change how many rows it shows.

### Per-workspace breakdown

The masthead's `cpu` and `mem` popups show the same attribution as a tree:
each workspace (parked ones too), its worktrees, each pane labelled by its tab
and program, and up to three of the heaviest processes inside that pane. Below
the tree, a `thegn` group splits the UI and the pane daemon, and
`outside thegn` is the system total minus everything attributed above. It never
goes below zero: if the per-process figures add up to more than the system
reading (shared pages count once per process), it is clamped and the heading
says so. CPU is percent of one core, like `top`, so a busy pane can read above
100%; the share column is that row's fraction of the masthead total. Missing
readings show `—`, never a made-up `0`.

The popups list only worktrees with live processes, heaviest first, at most
eight. Idle worktrees fold into one summary line ("N idle worktrees", with
"+N more" when live ones were cut), so hundreds of worktrees never push the
useful rows off screen. While per-pane totals are missing (no full process
sample has arrived) the line reads "N unsampled worktrees" instead: nothing
was measured, so nothing is called idle. The `cpu`, `mem` and `disk` popups share one width and
a compact three-line graph, and each opens directly under its masthead chip.

Attribution uses the same ancestry walk as the `owner` column: a process
belongs to the pane whose shell it descends from. Per-pane totals come from
the complete process map on Linux, macOS, and Windows, before the bounded
display rows are selected. Panes closed since the last sample fold into
"unattributed panes". The list is capped at 64 rows —
processes are trimmed first, then gate/agent job rows listed under a worktree,
then panes, behind a "+N more" row; workspaces, worktrees and the `thegn` group
(its job rows included) always show. Like
the Processes tab, sampling happens only while the popup is open.

While the popup is open each row also shows a short CPU trend (the last
few samples, up to 8 cells). A row needs two samples before its trend
appears, and reopening the popup after a pause starts the trends fresh.

`↑`/`↓` (or `j`/`k`) move a cursor through the tree. `↵` on a workspace,
worktree or pane row jumps to that worktree (a workspace jumps to its heaviest
worktree). `↵` on a process row opens the monitor's Processes tab, where kill
and renice live behind their confirmation. The `thegn` and `outside thegn`
rows have no jump of their own, so `↵` there opens the monitor, like `M` does
from any row.
Click a workspace, worktree, or pane row to jump to its worktree; this also
works when the table is scrolled.

#### Gate and agent jobs

thegn runs its merge-queue gate and queued agent handoffs in named transient
scopes inside `thegn.slice` (`thegn-gate-<worktree>-…`,
`thegn-agent-<worktree>-…`). The popup reads each scope's CPU and memory
straight from its cgroup and lists it as a `gate` or `agent` row under the
worktree it belongs to, adding to that worktree's total. A job whose worktree
has no pane open lists under the `thegn` group as `gate · <worktree>`. Every
other job thegn caps (language servers, hooks, voice, capped panes) runs in an
anonymous scope, and their sum is one `thegn jobs (unnamed)` row under
`thegn`.

The scopes and the process tree overlap: a capped pane's shell runs inside an
anonymous scope, and a gate is usually a child of the UI. So the job rows are
a breakdown, not an addend. The `thegn` row stays UI plus daemon, and
`outside thegn` subtracts whichever is larger, the process-tree total or the
scope total. When that comes out negative it is clamped, as above.

Job rows need cgroup v2 with the user's `thegn.slice` present (a systemd user
session with CPU delegation). Without either, or when jobs fall back to the
soft `nice` cap, no job rows appear and the rest of the tree is unchanged.
CPU for a job shows `—` until its second reading.

## Containers

The Containers tab lists every container on the machine across the detected
backends, containers proven to belong to this profile first (tinted, foreign
ones ghosted), with each one's status/health and — while the tab is open — live
CPU, memory and network. Its board shows estate totals, CPU, memory and I/O
history, an inventory list with the action cursor, and a per-scope stats table.
Without cgroup v2 stats, those panels show `—` while the inventory and its
actions keep working. Cgroup stats are sampled only while the tab is visible
and unpaused. The heading is just `containers`: the note beside it
leads with the ownership split — how many are owned under that rule, how many
are foreign — because the list deliberately includes foreign containers. On an
engine that reports a footprint it continues with images, volumes and the
engine's on-disk total (marked `≥` when a backend can't report disk usage);
otherwise with how many are running. The tab appears while any container is
listed and, until the first listing arrives, keeps a tab you left open; an
empty listing hides it.

A runtime status containing `(Paused)` is shown as `paused`; its `Up` prefix
does not mean its processes are running.

Sampling those per-container numbers (and the disk total) is the one expensive
reading here, so — like Processes — it runs only while this tab is open and the
monitor is not paused, or while the panel's Sandbox section is open; close both
and the ambient refresh drops back to the cheap listing. The disk total
refreshes on a slower cadence than the stats.

Actions apply only to containers proven to belong to this profile for a
known worktree on that worktree's launch backend (including recognized
`-tgvpn`/`-tgagent` companions). A user's `thegn-foo`, another profile's
container, or the same name in another Podman store is foreign and read-only.
A new container may appear foreign until the next refresh. Actions on owned
containers:

- `↵` opens a shell inside the container in a new pane.
- `o` tails its logs live in a new pane.
- `t` stops it, `r` restarts it.
- `x` removes it — press `x` again to confirm; a **running** container asks you
  to confirm a force-remove.

Stop, restart and remove run off the UI loop and report their outcome as a
toast; the row's own status catches up on the next refresh. Managing foreign
containers is deliberately not offered — run `lazydocker`/`oxker` in a pane for
that. Estate cleanup from the command line is `thegn sandbox gc` /
`thegn sandbox prune` (see [[sandboxing]]). No masthead chip expands into this
tab.

## Notifications

The Notifications tab reports configured notification sinks and their kind,
queue drops, rate drops, retries (re-attempts after a failed delivery; local
rate-limit pacing is not counted), sent messages, and dead letters. It appears
when a sink is configured or a notification counter has been reported. No
masthead chip expands into this tab.

## Pipeline

The agent-pipeline board used to be a tab here. It is now its own surface —
`Alt b`, or **Pipeline board** from the command palette. See
[[pipeline-board]].

## Alerts

Separately from this modal, thegn can warn you when a metric crosses a
threshold — see `[stats.alerts]` in the config reference. A reading has to stay
past the line for `sustain_secs` before anything fires, a standing alert repeats
at most every `repeat_secs`, and clearing needs the value to retreat past the
threshold by `clear_margin` and stay there for `sustain_secs`, so nothing flaps.
If a live configuration reload disables the alert's fired level, its latch is
cleared even when that metric has no current reading; re-enabling it starts a
fresh sustain interval.
Set `toast = true` to pop a toast and `notify = true` to record the alert to the
notification inbox; both are off by default.

## Configuration

The masthead cpu/mem popup that jumps here is described in [[bars]].

`[monitor]` sets the starting `default_window`, `default_style` and
`default_scale`. They are only starting points — whatever you toggle is
remembered per tab from then on.
