# system-monitor Specification

## Purpose

TBD - created by archiving change extend-system-monitoring. Update Purpose after archive.

## Requirements

### Requirement: Host metrics sampling follows active consumer demand

The host stats ticker SHALL construct and sample the base metrics sampler only
while a metric widget or monitor surface is visible or a resource alert rule
is armed. With none of those consumers active, it
SHALL publish no stats tick and perform no base stats collection. A newly active
consumer SHALL resume sampling at its applicable configured or fast cadence.
When only targeted process readings are demanded, the sampler SHALL skip its
slow disk, thermal, GPU, and network-link refresh tier.
When base stats demand resumes after being disabled, the first published
sample SHALL refresh that slow tier regardless of the sampler's current tick
phase (THE-3318).

Targeted self, pane-daemon, and registered-child readings SHALL be refreshed
while the status modal, CPU/Memory attribution popup, or visible unpaused
Memory monitor consumes them. This process demand SHALL be independent of the
fast-cadence flag: status and long-window Memory consumers use the configured
stats interval, while eligible short-window surfaces use the existing fast
cadence. A covered monitor SHALL NOT keep its targeted process refresh active.
Closing or pausing the relevant surface SHALL remove its demand.

When the CPU/Memory attribution popup is open and full process enumeration is
disabled, the host SHALL rebuild its self/daemon fallback rows when a targeted
stats sample arrives, without enabling the full process sampler.

Per-process CPU SHALL remain unavailable when its current stat read fails, even
after the process snapshot is primed. A measured zero SHALL remain numeric and
render a zero bar; an unavailable reading SHALL render as `—` (THE-3318).

#### Scenario: No base metrics consumers

- **WHEN** all metric widgets and monitor surfaces are hidden and alerts are
  disarmed
- **THEN** the ticker constructs no stats sampler, publishes no stats wake,
  and performs no base metrics sample

#### Scenario: Targeted process consumers use their own demand

- **WHEN** status is open or the visible unpaused Memory monitor uses a window
  longer than ten minutes
- **THEN** targeted self, daemon, and child readings continue at the configured
  stats interval even though fast cadence is off
- **AND** a covered monitor contributes no targeted process demand

#### Scenario: Attribution fallback updates without full enumeration

- **WHEN** a CPU/Memory attribution popup is open, full process enumeration is
  disabled, and a targeted stats sample arrives
- **THEN** the popup refreshes its self/daemon fallback rows from that sample
  without starting a full process scan

#### Scenario: Slow metrics refresh after base demand resumes

- **WHEN** the stats sampler has stopped sampling while no stats consumer is
  active, then base stats demand resumes
- **THEN** the first published sample refreshes temperatures, disks, GPU data,
  and network links regardless of the tick phase

#### Scenario: Per-process CPU remains absent after a stat read failure

- **WHEN** a process stat read fails after the process snapshot is primed
- **THEN** its CPU cell and bar render `—`

#### Scenario: Per-process measured zero remains numeric

- **WHEN** a process is successfully sampled with no CPU delta
- **THEN** its CPU cell renders zero and its bar has zero width

#### Scenario: Unknown pane CPU uses the measured outside bucket

- **WHEN** at least one sampled pane has unknown CPU and the attribution popup
  has a sampler `other` CPU reading
- **THEN** the popup SHALL report that `other` reading for `outside thegn`
  instead of subtracting a partial pane sum from the system total
- **AND** it SHALL keep the pane and attributed CPU readings unknown

### Requirement: CPU and memory popups attribute process trees by worktree

The masthead `cpu` and `mem` popups SHALL show workspace, worktree, pane, and
process rows, plus the thegn and outside-thegn totals. Process ownership SHALL
follow parent links from the complete process map before the bounded display
rows are selected. Linux native sampling and portable sampling on macOS and
Windows SHALL both provide per-pane CPU and RSS totals. The visible process
list SHALL remain capped. Clicking a visible workspace, worktree, or pane row
SHALL perform its existing worktree focus action using the row's position in
the scrolled table.

#### Scenario: Folded worktrees without per-pane totals

- **WHEN** the popup has no per-pane totals and folds worktrees that have no
  reading
- **THEN** the summary row SHALL call them unsampled, not idle

#### Scenario: Portable process-tree totals include hidden descendants

- **WHEN** a pane-owned process has descendants outside the displayed process
  rows on macOS or Windows
- **THEN** the pane, worktree, workspace, and outside-thegn totals include the
  complete pane process tree while the displayed rows remain capped

#### Scenario: Click a scrolled attribution row

- **WHEN** the user clicks a visible workspace, worktree, or pane row in the
  scrolled CPU or memory popup
- **THEN** the popup performs that row's worktree focus action

### Requirement: Git spawn telemetry attributes source sites

The live performance rollup SHALL attribute recorded Git spawns by source
file and line, thread prefix, and Git subcommand. Source labels MUST omit
absolute paths and argument values, and the attribution table MUST remain
bounded. Git commands created through the shared Git command entry point SHALL
increment the process counter once and record their source site. Callers that
provide argv at construction SHALL retain the sanitized subcommand label;
commands whose arguments are appended later MAY use the unknown label.

#### Scenario: Identify an idle Git producer

- **WHEN** a Git spawn is included in the live performance rollup
- **THEN** `git_spawn_top` identifies its source file and line, thread prefix,
  and subcommand, without including a machine path or argument values

#### Scenario: Count a raw shared-command launch once

- **WHEN** a caller launches a command created through the shared Git command
  entry point
- **THEN** the process counter increases once
- **AND** the spawn table records the command's source site

### Requirement: All system sampling runs off the event loop

System metrics SHALL be sampled on background threads only — the periodic
`StatsSampler` on the refresh-ticker thread, the per-process `ProcSampler` on
its own thread, and the deep `MonitorSampler` on the `thegn-monitor` thread
with Utility QoS. Each worker SHALL deliver its snapshots or frames over a
channel and pulse the terminal waker. The deep monitor sampler MUST exist only
while the monitor is open and MUST park without a timed wait while the monitor
is paused or covered. An open monitor surface MUST NOT add a timer or wake
source of its own, and no sampling work may run on the event loop or before
the first frame. The pause indicator SHALL show a static paused marker without an
elapsed-time counter.

#### Scenario: Idle stays idle with the monitor open

- **WHEN** the monitor modal is open and no input or sample arrives
- **THEN** the event loop remains blocked with no additional wake source and
  an idle wake still plans a `Skip` frame

#### Scenario: Samples arrive via channel and waker

- **WHEN** the ticker thread completes a sample
- **THEN** the snapshot is sent on a channel and the terminal waker is pulsed,
  and the loop drains it as ordinary work

#### Scenario: Deep monitor frames arrive via the sampler

- **WHEN** the open, visible monitor's deep sampler publishes a frame
- **THEN** the frame is delivered through the three-frame latest-wins pool and
  the terminal waker is pulsed at most once for that published frame
- **AND** while the monitor is paused or covered, the sampler parks without a
  timed wait
- **AND** closing the monitor stops and joins the sampler

### Requirement: A metric a platform cannot supply hides its surface

Every snapshot field SHALL be optional (or an empty collection), and a metric
the current platform, hardware, or permissions cannot supply MUST render as an
absent widget, hidden tab, or omitted row — never as zero, a placeholder
value, or an error. Failed reads of AMD GPU busy and memory-usage values MUST
clear those values so stale data is not presented as a fresh sample.
Threshold alerts on an absent metric MUST never fire and MUST never report
recovery.

#### Scenario: CPU frequency has no supported current reading

- **WHEN** the platform has no shared CPU frequency reader, or no discovered
  policy reports a current frequency
- **THEN** the frequency surface shows its unavailable marker
- **AND** it never substitutes zero or an unrelated CPU frequency value

### Requirement: Paging histories use only space occupied by visible sections

The Memory paging panel SHALL clip its direct-reclaim chart at the first scan
or refault history section that has enough history and panel height to render.
When neither section is visible, the reclaim chart SHALL use the remaining
panel height while retaining at least two chart rows.

#### Scenario: Short panel cannot render scan or refault histories

- **WHEN** the paging panel is too short for its scan and refault sections
- **THEN** those sections do not reduce the direct-reclaim chart's available
  rows

#### Scenario: Mixed paging histories render without overlap

- **WHEN** scan and refault histories both have enough samples and panel height
- **THEN** both labels and charts render after the reclaim chart without
  overlapping it

#### Scenario: No load average on Windows

- **WHEN** thegn runs on a platform without a load average
- **THEN** the load widget does not render and the load alert rule stays inert

### Requirement: Resource alert latches follow live threshold configuration

A standing alert whose fired level is disabled by a live configuration reload
SHALL be invalidated even when that metric has no reading in the current sample.
An absent reading for a still-enabled level SHALL remain no observation and
MUST NOT fire or report recovery. Re-enabling a disabled level SHALL begin a
fresh sustain interval.

#### Scenario: Disk ETA is disabled while its reading is absent

- **WHEN** a disk ETA alert is standing, both ETA thresholds are disabled, and
  the host omits ETA readings before the thresholds are re-enabled
- **THEN** the old latch and repeat schedule are cleared, and a renewed breach
  must satisfy a fresh sustain interval

#### Scenario: A metric disappears while displayed

- **WHEN** the hardware behind a monitor tab goes away (battery unplugged,
  disk unmounted)
- **THEN** the tab hides and focus moves to a tab that still has content

### Requirement: Temperature display preserves a rounded zero

Temperature values displayed by the monitor SHALL preserve a meaningful zero:
a value that rounds to zero at the available width SHALL render as zero rather
than overflow marks, including exactly 0°F. A rounded negative zero SHALL not
show a misleading minus sign.

#### Scenario: A temperature rounds to zero

- **WHEN** the monitor formats a temperature that rounds to zero at the
  available display width
- **THEN** it displays zero without overflow marks or a negative sign

### Requirement: Compact monitor units preserve negative readings

Compact monitor unit labels SHALL retain a negative reading's sign when
applying SI prefixes, including GHz frequency labels, and SHALL remain within
the five-cell graph gutter budget. If a signed mantissa and its suffix exceed
that budget, formatting SHALL try a larger available SI prefix before clamping
the mantissa.

#### Scenario: A negative reading uses a compact unit

- **WHEN** a negative watt or frequency reading is rendered with an SI prefix
- **THEN** the compact label retains its negative sign and uses no more than
  five terminal cells

#### Scenario: A negative value needs a wider SI prefix

- **WHEN** a negative reading cannot fit with its current suffix but a larger
  SI prefix is available
- **THEN** the formatter uses the larger prefix while retaining the reading's
  sign and staying within five terminal cells

### Requirement: Linux monitor collectors preserve partial readings

Linux PSI sampling SHALL keep successfully read resources when another
resource is unreadable or malformed, and SHALL update each healthy resource's
previous totals independently. When a held PSI descriptor is gone, the
collector SHALL reopen only that resource and establish a fresh baseline
without resetting healthy resources. A station dump that returns ENODEV for a
Wi-Fi interface removed after interface enumeration SHALL omit that interface
while retaining rows for the remaining interfaces.

Power-supply selection at the non-device cap SHALL be stable across scans,
ordered by supply kind (Battery, Mains, USB, then Other) and then directory
name. Device-scoped supplies SHALL remain outside that cap. A RAPL zone SHALL
omit a derived watts reading above 1,000 W at every supported sampling
interval, and SHALL use the current energy counter as the next baseline.

#### Scenario: One PSI resource fails during a partial sample

- **WHEN** one PSI resource cannot be read or parsed and another resource has
  a valid counter delta
- **THEN** the failed resource is absent for that sample and the healthy
  resource reports its delta
- **AND** a gone PSI descriptor is reopened independently and starts with a
  fresh baseline

#### Scenario: A Wi-Fi interface vanishes during station sampling

- **WHEN** a station dump returns ENODEV for one enumerated interface
- **THEN** that interface is omitted and station rows for other interfaces
  remain available

#### Scenario: More power supplies exist than the cap allows

- **WHEN** more than sixteen non-device supplies are discovered
- **THEN** the same supplies are selected on every scan using kind rank and
  directory name order

#### Scenario: A RAPL delta exceeds plausible power

- **WHEN** a zone's derived power exceeds 1,000 W, including after a counter
  reset that resembles a wrap
- **THEN** that sample has no watts reading and its current energy starts the
  next delta baseline

### Requirement: GPU metrics recover across power transitions and late driver data

GPU sampling SHALL continue while at least one listed NVIDIA device is awake.
If NVML cannot reopen within its watchdog after a device wakes, sampling SHALL
fall back to `nvidia-smi`. NVIDIA helper output SHALL use the busiest row with
valid utilization so an unavailable or idle first device cannot hide an awake
busy device. AMD sysfs discovery SHALL retry incomplete hwmon sensors, VRAM
totals, and APU GTT totals on slow samples up to its retry cap, and SHALL report
the newly available metrics after the driver publishes them.

#### Scenario: One NVIDIA device is suspended

- **WHEN** a system has multiple listed NVIDIA devices and at least one is
  awake
- **THEN** GPU sampling continues and reports the busiest usable NVIDIA row

#### Scenario: NVML does not reopen after wake

- **WHEN** a suspended NVIDIA device wakes and NVML initialization exceeds its
  watchdog
- **THEN** the monitor samples through `nvidia-smi`

#### Scenario: AMD metrics arrive after initial discovery

- **WHEN** an AMD hwmon sensor or required memory total appears after initial
  discovery but before the retry cap
- **THEN** a later slow sample reports the available temperature, power, and
  memory metrics

### Requirement: AMD SMU sampling respects the runtime power gate

The AMD SMU collector SHALL sample readable `gpu_metrics` data even when a
card has no `power/runtime_status` gate. When the gate reports `suspended`,
the collector MUST skip reading `gpu_metrics` so monitoring does not wake the
card.

#### Scenario: AMD card has no runtime status gate

- **WHEN** an AMD card exposes readable `gpu_metrics` but has no
  `power/runtime_status` file
- **THEN** the collector samples and exposes its available SMU readings

#### Scenario: AMD card is runtime-suspended

- **WHEN** an AMD card's runtime status gate reports `suspended`
- **THEN** the collector skips the `gpu_metrics` read and reports its readings
  as unavailable

### Requirement: Linux filesystem and interrupt samples preserve available data

Eligible Linux mount rows SHALL remain available when `/proc/self/mountinfo`
reports an empty source, and filesystem usage SHALL be read using the mount
point. When `/proc/interrupts` or `/proc/softirqs` contains more CPU columns
than the model supports, rates for retained per-CPU samples SHALL remain
available, while aggregate rates that omit out-of-model columns SHALL be
absent.

#### Scenario: Eligible mount has no source name

- **WHEN** mountinfo reports an otherwise eligible filesystem with an empty
  source field
- **THEN** the filesystem row remains present with an empty source and usage
  is queried by its mount point

#### Scenario: Interrupt capture exceeds the CPU model limit

- **WHEN** the Linux interrupt or softirq capture has CPU columns beyond the
  model limit
- **THEN** retained per-CPU rates remain available and aggregate rates are
  absent because they cannot include the discarded columns

#### Scenario: An AMD GPU metric read fails

- **WHEN** a non-terminal read error prevents sampling an AMD GPU busy or
  memory-usage value
- **THEN** that value is absent in the next snapshot instead of retaining its
  previous sample

#### Scenario: A local mount has a non-UTF-8 path

- **WHEN** the mount table reports a local mount path containing non-UTF-8 bytes
- **THEN** the collector samples that mount using the original path bytes and
  publishes its available size values

#### Scenario: GPU clients remain visible during a partial rescan

- **WHEN** a process has more file descriptors than the per-tick scan budget
  and a still-open DRM client has already been discovered
- **THEN** the collector continues publishing that client's row while the
  remaining descriptors are scanned

### Requirement: Doctor reports per-platform metric coverage

`thegn doctor` SHALL report, for each metric family the sampler models (cpu,
per-core, frequency, temperature, memory, swap, direct-reclaim, gpu, network,
battery, disk, load, uptime), whether this platform and machine yields it,
and for an absent family the reason class: not implemented on this OS, no
such hardware, or no permission. The classification SHALL be pure logic over
sampled snapshots, unit-tested in the metrics crate.

#### Scenario: Linux box without an NVIDIA adapter

- **WHEN** `thegn doctor` runs on Linux with no GPU exposed by sysfs or
  `nvidia-smi`
- **THEN** the gpu family is reported absent with a no-hardware reason while
  cpu/memory/disk report available

#### Scenario: Coverage matches the UI

- **WHEN** doctor reports a family absent
- **THEN** the corresponding masthead widget and monitor tab are also absent
  for the same reason

#### Scenario: Linux doctor treats zero SMART power-on time as unknown

- **WHEN** UDisks2 reports zero power-on hours or seconds for a disk
- **THEN** Linux doctor reports `power n/a h` for that reading instead of
  `power 0 h`
- **AND** a zero reading from one disk interface does not hide a known reading
  from another interface

### Requirement: The process table is filterable, groupable, and can signal a process

The monitor's Processes tab SHALL support an incremental filter over process
name, pid, and owner attribution (self / daemon / pane / other), and a tree
grouping toggle built from the sampled parent chain; when a parent falls
outside the kept top-N set the row SHALL parent to its nearest kept ancestor
and indicate the elision. The tab SHALL offer a signal action on the selected
process that requires explicit confirmation, sends a termination signal first
and offers a kill signal only as a distinct second confirmation, and surfaces
signal failures (no such process, permission denied) rather than swallowing
them. The signal action MUST be a TUI-only surface — it SHALL NOT be projected
to the CLI, control API, MCP, or plugin surfaces, and therefore adds no
capability-catalog row. Text fragments in process names, owner attribution,
and worktree names SHALL be matched using Unicode simple case folding; exact
owner and worktree-name matching SHALL use the same comparison.

#### Scenario: Filtering the process list

- **WHEN** the user presses `/` on the Processes tab and types a fragment
- **THEN** only rows whose name, pid, or owner match remain, without a fresh
  enumeration pass

#### Scenario: Unicode text filter matching

- **WHEN** a process is named `Ärger` and the user filters for `ärger`
- **THEN** the process remains in the filtered results

#### Scenario: Greek sigma text filter matching

- **WHEN** a process is named `ΟΣ` and the user filters for `Σ`
- **THEN** the process remains in the filtered results because both forms of
  sigma have the same Unicode simple case fold

#### Scenario: State comparison operator diagnostic

- **WHEN** the user enters `s>R` in the process filter
- **THEN** the term is ignored and reported as `operator not supported for field`

#### Scenario: Decimal CPU comparison precision

- **WHEN** a process sample reports `12.3` CPU as an `f32` and the user enters
  `cpu=12.3` or `cpu:12.3`
- **THEN** the process matches, because CPU thresholds are rounded to `f32`
  precision before comparison, and `cpu>=12.3` and `cpu<=12.3` match while
  `cpu>12.3` and `cpu<12.3` do not
- **AND** a nonzero threshold that would round to zero or infinity in `f32`
  keeps its `f64` value, so a measured `0` CPU sample does not match
  `cpu>=1e-50` or `cpu=1e-50`

#### Scenario: Killing a runaway build

- **WHEN** the user invokes the signal action on a pane-owned process and
  confirms
- **THEN** SIGTERM is sent to that pid, the outcome is shown, and a kill
  signal is only sent after a further explicit confirmation

#### Scenario: Signal failure is surfaced

- **WHEN** a signal returns permission-denied
- **THEN** the failure is displayed in the monitor and nothing is retried
  silently

### Requirement: The Disk tab shows worktree usage and a fill projection

The monitor's Disk tab SHALL list per-worktree usage from the existing disk
scanner cache — total size, build-artifact (`target/`) share, and measurement
age — sorted by size, offering the existing clean action per row; opening the
tab MUST NOT trigger a filesystem walk, and a stale measurement SHALL show its
age rather than block on a rescan. Displayed byte sizes SHALL use binary units
and promote to the next unit when one-decimal rounding would display 1024 of
the current unit. Aggregate worktree totals SHALL count nested in-repo checkouts
once while retaining each registered checkout's reclaimable `target/` bytes.
The tab SHALL show a time-to-full
projection for the worktrees filesystem derived from recorded free-space
history, shown only when the trend is downward and the history span supports
it. An optional `disk_eta` alert rule (off by default) SHALL fire through the
standard alert sustain/hysteresis machinery when the projection falls below
its configured hours.

#### Scenario: Worktree usage from cache

- **WHEN** the user opens the Disk tab
- **THEN** worktrees are listed with cached sizes and `target/` share, and no
  `du` walk starts as a consequence of opening it

#### Scenario: Nested registered worktrees contribute their target bytes

- **WHEN** a workspace root contains a registered in-repo worktree and the
  nested checkout has reclaimable `target/` output
- **THEN** aggregate usage counts the shared physical bytes once and includes
  the nested checkout's target bytes in the reclaimable total

#### Scenario: Human-readable byte sizes roll over after rounding

- **WHEN** a size is just below a binary unit boundary and would round to 1024
  of its current unit
- **THEN** it is displayed as 1 of the next unit

#### Scenario: Projection is honest about thin history

- **WHEN** free-space history covers too little span to extrapolate
- **THEN** the projection shows as unavailable rather than a confident number

#### Scenario: Filesystem capacity falls back across mount aliases

- **WHEN** one filesystem has several mount points and its shortest mount
  cannot be accessed
- **THEN** each capacity probe uses its exact mount path, without substituting
  an ancestor filesystem
- **AND** the sampler reports capacity from the next accessible mount alias
- **AND** it omits the filesystem row only when every alias is unreadable

#### Scenario: Cleaning a fat worktree

- **WHEN** the user invokes clean on a listed worktree
- **THEN** the existing clean path runs off the event loop and the row updates
  after the next measurement

### Requirement: Disk I/O labels and plots preserve device identity

Aggregate disk I/O SHALL label reads with a down arrow and writes with an up
arrow. Per-device history plots SHALL assign rows only to physical devices, in
device order.

#### Scenario: Disk I/O identity survives mixed devices

- **WHEN** virtual devices appear before physical devices in the device list
- **THEN** aggregate reads use a down arrow and writes use an up arrow
- **AND** physical-device plots start at the first row and follow physical
  device order without virtual-device gaps

### Requirement: NVIDIA fallback aggregates each available reading

When NVML is unavailable and the monitor reads `nvidia-smi`, it SHALL combine
all GPU rows independently by field: maximum utilization and temperature, and
sums of available memory and power. A row with unavailable utilization SHALL
still contribute its valid memory, temperature, and power readings. If finite
per-device power values overflow when summed as `f32`, power SHALL be absent
while other available readings remain present.

#### Scenario: NVIDIA row has unavailable utilization

- **WHEN** an `nvidia-smi` row has unavailable utilization but valid optional
  readings, and another row supplies utilization
- **THEN** its valid optional readings contribute to the aggregate

#### Scenario: NVIDIA power sum overflows

- **WHEN** finite per-device power values produce a non-finite `f32` sum
- **THEN** power is absent while available utilization remains present

### Requirement: Metrics targets accept command collectors

The `[[metrics.targets]]` table SHALL accept `kind = "prometheus"` (the
default, today's HTTP scrape) or `kind = "command"`. A command collector runs
a configured argv — never through a shell — on the metrics supervisor thread
at the target interval, with the target timeout and response-size cap
applied, and parses its stdout as Prometheus text format; its samples flow
through the same allowlist filter, health states (up/stale/error), and UI
surfaces as scraped targets. A failing or timing-out collector marks its
target unhealthy exactly like a failed scrape and MUST NOT block the event
loop or delay other targets. Command collectors MUST be definable in the
global config only: a repo or workspace overlay attempting to define or
modify one SHALL be rejected with a visible warning. Sidebar metric values
SHALL promote to the next displayed unit when rounding would otherwise reach
1000 in the current unit (for example, `999_999` SHALL render as `1.0M`).

#### Scenario: A command collector feeds the sidebar

- **WHEN** a `kind = "command"` target's argv prints a gauge in Prometheus
  text format and the metric is allowlisted
- **THEN** the value appears in the sidebar METRICS section like any scraped
  sample

#### Scenario: A hung collector degrades, not blocks

- **WHEN** a collector exceeds its timeout
- **THEN** it is killed, the target shows an error state, and other targets
  refresh on schedule

#### Scenario: Reload stops the replaced supervisor

- **WHEN** config reload replaces the metrics inbox while the old supervisor
  waits between collections
- **THEN** the old supervisor wakes and exits without waiting for the rest of
  the interval
- **AND** if a collection is already in flight, it exits when that collection
  returns

#### Scenario: Repo overlay cannot inject a collector

- **WHEN** a repo-level config layer defines a `kind = "command"` target
- **THEN** the target is rejected at load with a warning naming the layer, and
  no command runs

### Requirement: Hidden process sampling is parked and owned

The process sampler SHALL use fallible tracked thread admission, indefinite
hidden/paused parking, and at least two seconds between enabled scan starts.
It SHALL retain at most one unpublished snapshot and preserve a separate
in-flight collection. Cancellation SHALL revoke stale publication, and a parked
acknowledgement SHALL follow any earlier collection, wake attempt and reset.
An unfinished OS call SHALL remain owned with a Held cleanup outcome under the
application deadline. Failure SHALL be observable without requiring a sample.

#### Scenario: Processes is hidden or paused

- **WHEN** the worker acknowledges the current hidden request
- **THEN** it schedules no timed wait, collection or publication until a new enabled request
- **AND** consumer closure wakes cancellation without requiring another scan

#### Scenario: Hide and reopen race with collection or terminal notification

- **WHEN** a prior-generation collection or wake remains in flight across hide and reopen
- **THEN** the old result is not delivered and the reset is not skipped
- **AND** the first fresh sample is unprimed while scan starts respect the minimum interval

#### Scenario: Cleanup deadline precedes actual thread return

- **WHEN** cancellation occurs during an OS call or after a completion receipt but before thread return
- **THEN** cleanup reports Held and retains the exact handle
- **AND** new worker admission cannot replace it until exact finished-handle retirement

### Requirement: Monitor invalidation follows relevant content

The monitor SHALL avoid rebuilding inactive process/disk rows and avoid
refreshing unchanged Processes content for unrelated stats publications.
Publication revisions SHALL cover all sampled values, ownership and birth
identity and survive hydration. Graph time progression and displayed disk ages
SHALL remain independent of row ordering caches.

#### Scenario: An unrelated stats snapshot arrives

- **WHEN** process data, view inputs and viewport remain unchanged
- **THEN** Processes does not rebuild rows or request repaint
- **AND** a visible graph still advances according to its existing time and history inputs

### Requirement: Process columns have stable cell boundaries

Only the Processes table SHALL use fixed viewport-derived column boundaries.
It SHALL measure and clip the same sanitized display cells, preserving sampled
selection and signal-confirmation identity for the rendered row.

#### Scenario: Sampled ranks and Unicode names change at a fixed viewport

- **WHEN** CPU, memory, ownership labels, process ranks or Unicode names change
- **THEN** process column starts remain fixed and narrow cells clip safely
- **AND** the selected rendered row and signal target refer to the same sampled identity

### Requirement: Process snapshots survive unrelated hydration

The latest process snapshot SHALL remain available across Git/DB model hydration
until the process sampler supplies a replacement. Hydration MUST NOT create an
empty process-table interval or reset its cursor between process samples.

#### Scenario: Hydration lands between process samples

- **WHEN** a populated process snapshot is displayed and unrelated model hydration arrives
- **THEN** its rows, sampled values, selection, and viewport remain available without a sampling placeholder
- **AND** a later process sample replaces the snapshot normally

### Requirement: Process refresh ordering and identity remain coherent

The bounded CPU/RSS retained set and flat/tree row ordering SHALL resolve equal
sort keys deterministically by PID. Passive refresh SHALL retain the selected
sampled process identity when it remains in the retained list, and otherwise
clamp the old cursor position to the remaining rows. Explicit sort and filter
commands SHALL retain their existing selection semantics. Manual wheel scrolling
MUST NOT be pulled back to the selection by a passive sample.

For every sort key (CPU, memory, Name, and PID), the displayed down arrow SHALL
mean descending values and the displayed up arrow SHALL mean ascending values.
Name ordering SHALL use the existing lexical comparator. The direction contract
MUST apply in both flat and tree views, including roots, siblings, and cycle
leftovers, while retaining the PID tie-break for equal CPU, memory, or Name
values.

#### Scenario: Many idle processes tie at the retained cutoff

- **WHEN** process enumeration returns more tied CPU/RSS rows than the retained limit in a different order
- **THEN** the retained set and displayed tie order remain identical

#### Scenario: The selected process changes rank

- **WHEN** a passive process sample changes the selected process's sorted position
- **THEN** the selection follows its sampled PID and birth time
- **AND** the visible selected row and signal prompt refer to that same sampled process

#### Scenario: A pending signal target changes sampled identity

- **WHEN** the process identity named by a pending confirmation has vanished or has a different sampled birth time in the latest displayed snapshot
- **THEN** confirming refuses the action and asks for a fresh selection
- **AND** a reused PID does not inherit an earlier process's signal escalation state

#### Scenario: Sort arrows match all process keys

- **WHEN** the user selects CPU, memory, Name, or PID and toggles the existing
  reverse key
- **THEN** the rendered key label and arrow agree with the exact ascending or
  descending order in flat and tree views
- **AND** equal CPU, memory, or Name values remain ordered by ascending PID

### Requirement: Overview landing tab

The system monitor SHALL place Overview first, assign it key 1, and use it as
the default tab only when no valid saved `last_tab` slug exists. The monitor
MUST persist `last_tab` by slug, and a valid saved slug SHALL take precedence
over the Overview default so existing users retain their tab.

#### Scenario: A new user opens the monitor

- **WHEN** no valid `last_tab` slug is saved
- **THEN** the monitor opens on Overview at tab 1

#### Scenario: A returning user opens the monitor

- **WHEN** a valid `last_tab` slug is saved
- **THEN** the monitor opens on that tab
- **AND** the saved slug wins over the Overview default

### Requirement: Per-tab preferences follow config until changed

The monitor SHALL persist a tab's style, scale or window only while it differs
from the `[monitor]` default, and SHALL drop a stored value that equals the
default. A stored window that is not on the configured `window_ladder` SHALL load
as the nearest rung. A live reload of `window_ladder`, `default_window`,
`default_style` or `default_scale` SHALL also apply to an open monitor.

#### Scenario: A default edit reaches untouched tabs

- **WHEN** the user has changed only the CPU style, edits `default_window` and
  restarts
- **THEN** every tab uses the new default window
- **AND** CPU keeps the chosen style

#### Scenario: A saved window left the ladder

- **WHEN** `cpu.window` is saved as `10m` and the ladder is `30s`, `5m`, `1h`
- **THEN** the CPU window loads as `5m`

#### Scenario: Reload while the monitor is open

- **WHEN** `window_ladder` is reloaded while the monitor is open and the user then
  toggles the graph style
- **THEN** the monitor keeps the new ladder and defaults
- **AND** only the toggled style is saved as a choice

### Requirement: Overview source-aware panels

Overview SHALL show summary panels for CPU, load and pressure, memory,
network, disk, thermal, power when present, and process/container counts.
Panels without an available source SHALL be omitted and SHALL NOT add their
collectors to sampler demand. Missing readings SHALL use the terminal absent
mark rather than a numeric zero.
The Overview hottest reading SHALL use temperature inputs, with the base CPU
temperature as fallback. Its battery summary SHALL use system batteries and
exclude device-scope peripheral batteries.

#### Scenario: Overview summarizes temperature inputs

- **WHEN** the Overview thermal summary has temperature inputs and non-temperature
  hwmon readings such as fan speed, voltage, power, or frequency
- **THEN** its hottest reading uses temperature inputs only
- **AND** it falls back to base CPU temperature when no temperature input exists

#### Scenario: Overview summarizes system batteries

- **WHEN** battery summaries include system batteries and device-scope peripheral
  batteries
- **THEN** Overview uses system batteries and excludes peripheral batteries

#### Scenario: Power source is absent

- **WHEN** no power supply reading is present
- **THEN** the power panel is not placed
- **AND** the power-supply collector is not demanded by Overview

### Requirement: Power tab visibility

The standalone Power tab SHALL be available when static power discovery finds
a qualifying source, including a USB-C or USB-PD supply without a battery.

#### Scenario: USB-C or USB-PD is the only qualifying power source

- **WHEN** a USB-C or USB-PD supply is present and no battery or other
  qualifying power source is present
- **THEN** the standalone Power tab is visible

### Requirement: Wi-Fi band labels follow the measured frequency

Wi-Fi rows SHALL label the frequency band from the measured centre frequency.
Sub-1 GHz links SHALL be identified as 0.9 GHz, 2.4 GHz links as 2.4 GHz, and
the 6 GHz band SHALL begin at 5925 MHz. Wide and compact row formats SHALL use
the same band classification.

#### Scenario: Wi-Fi HaLow frequency is below 1 GHz

- **WHEN** an associated Wi-Fi interface reports a centre frequency of 915 MHz
- **THEN** both row formats identify the link as 0.9 GHz

### Requirement: Frozen Overview frame

The monitor SHALL copy a sampled frame into overlay-owned Overview state before
the sampler recycles the frame. A paused overlay SHALL ignore incoming frames.

#### Scenario: Paused Overview receives a frame

- **WHEN** the overlay is paused and a sampled frame arrives
- **THEN** the Overview model is unchanged
- **AND** the frame is not marked dirty

### Requirement: The monitor board fills the overlay

The Overview tab SHALL arrange its panels as a deterministic tiled board that
fills the overlay interior with one shared border and no overlapping panels.
At 240×60, its panel fill ratio MUST be at least 0.55. When space is limited,
it SHALL downgrade panel presentations and then drop panels by priority,
monotonically and deterministically, showing the dropped count as `+N hidden`.
The monitor overlay interior SHALL be clamped to a minimum of 56×16 where the
screen permits; tab content scrolls within the available interior.

#### Scenario: The Overview board uses the available area

- **WHEN** the monitor opens at 240×60
- **THEN** Overview panels tile the interior with one shared border and no
  overlap
- **AND** the panel fill ratio is at least 0.55

#### Scenario: The board degrades in a narrow area

- **WHEN** the available interior becomes too small for all current panel sizes
- **THEN** lower-priority panels downgrade before any panel is dropped
- **AND** dropped panels are counted as `+N hidden` in a deterministic,
  monotonic layout

### Requirement: A panel with no source is removed before layout

Overview panels whose source health is Absent MUST be removed before layout so
remaining panels can use their space. The Overview power panel SHALL be placed
only once the power-supply source reports Ok or Failing, or base stats carry a
battery reading. Other board views may retain a panel for an unavailable
collector and render its absent mark; missing readings MUST NOT be displayed as
zero. CPU and GPU board views render the active ellipsis glyph for a Warming
source; disk maps Warming and Denied readings to its state marks.

#### Scenario: An Overview source is absent

- **WHEN** an Overview panel's source reports Absent
- **THEN** that panel is removed before the board is laid out
- **AND** neighbouring panels can use the released space

#### Scenario: Power discovery is incomplete

- **WHEN** the power-supply source has not reported Ok or Failing and base stats
  carry no battery reading
- **THEN** the Overview power panel is not placed
- **AND** the power-supply collector is not demanded by that panel

#### Scenario: A board panel has a missing metric

- **WHEN** a board panel has no sampled value for a metric
- **THEN** it renders its unavailable mark or gap
- **AND** it does not display zero for that missing value

### Requirement: Battery power estimates follow current readings

The power monitor SHALL reset ETA smoothing when effective battery power
changes between charging and discharging. It SHALL omit the ETA when the current
frame has no battery power reading. A no-history charge footer SHALL only use a
body row that is not occupied by battery draw or adapter details. Battery
history graphs SHALL shrink, or be omitted, rather than paint over battery,
draw or adapter rows.

#### Scenario: Battery power reverses direction

- **WHEN** the battery changes from charging to discharging or from discharging
  to charging
- **THEN** the ETA uses a fresh smoothed power value in the new direction

#### Scenario: Battery power reading disappears

- **WHEN** the current frame has no battery power or current reading
- **THEN** the ETA value renders as unavailable until a current power reading
  is available

#### Scenario: Battery panel has no free footer row

- **WHEN** the no-history charge footer would overlap battery draw or an adapter
  row
- **THEN** the footer is omitted and the battery or adapter detail remains
  visible

#### Scenario: Battery panel lists many supplies

- **WHEN** battery, draw and adapter rows fill the top of a battery panel tall
  enough for history graphs
- **THEN** the graphs use only the rows below that text, or are omitted when
  too few rows remain
- **AND** every battery and adapter row remains visible

### Requirement: The deep monitor sampler exists only while the monitor is open

The deep `MonitorSampler` MUST own no thread, file descriptor, or timer while
the monitor is closed. It SHALL start on open, stop and join with its file
descriptors closed on close, and park without a timed wait while hidden or
paused. It MUST publish latest-wins through a pool of three frames and pulse
the `TerminalWaker` at most once per published frame. `StatsSnapshot` MUST NOT
be widened for deep monitor data.

#### Scenario: Opening and closing the monitor owns the sampler

- **WHEN** the monitor opens
- **THEN** the deep sampler starts without adding an event-loop timer
- **AND** when the monitor closes, the sampler stops and joins with its file
  descriptors closed

#### Scenario: The monitor is hidden or paused

- **WHEN** the monitor is hidden or paused
- **THEN** the deep sampler parks without a timed wait
- **AND** the base stats sampler continues to serve masthead data
- **AND** masthead Class-A history continues while per-instance series show
  honest gaps

#### Scenario: Frames are published under load

- **WHEN** the sampler produces frames faster than the UI consumes them
- **THEN** it publishes latest-wins through a three-frame pool
- **AND** it pulses the terminal waker at most once for each published frame

#### Scenario: Base stats remain narrow

- **WHEN** deep monitor readings are collected
- **THEN** they remain outside `StatsSnapshot`

### Requirement: Compact disk I/O history stays inside its panel

The Disk I/O panel SHALL keep aggregate read and write histories visible in
its compact seven-row presentation, with separate interior rows for both
series. Aggregate and per-device plots MUST stay inside the panel body, and a
per-device plot SHALL be omitted when fewer than two interior rows remain at
its start.

#### Scenario: Compact disk I/O retains both directions

- **WHEN** the Disk I/O panel is seven rows tall and both aggregate histories
  contain samples
- **THEN** the read and write series each occupy an interior chart row
- **AND** the bottom border remains intact
- **AND** no per-device plot overwrites the border

### Requirement: Monitor history is tiered and bounded

The monitor SHALL keep T0 history at 600 one-second samples, T1 at 720
five-second mean/maximum buckets, and T2 at 1440 sixty-second
mean/maximum buckets. Class A, B, and C series MUST each have explicit caps
under a compile-time 8 MiB total budget. Pushes MUST allocate nothing. Skipped
buckets SHALL be NaN gaps rather than zeroes, and history MUST NOT persist
across restarts.

#### Scenario: Samples roll into bounded tiers

- **WHEN** samples accumulate across the configured history intervals
- **THEN** T0 retains 600 one-second samples, T1 retains 720 five-second
  mean/maximum buckets, and T2 retains 1440 sixty-second mean/maximum buckets
- **AND** class caps keep total series storage within the compile-time 8 MiB
  budget

#### Scenario: A sample bucket is skipped

- **WHEN** no sample exists for a history bucket
- **THEN** the bucket is represented as NaN
- **AND** rendering preserves the gap instead of drawing a zero

#### Scenario: A closed partial bucket is readable after a skipped interval

- **WHEN** samples in a T1 or T2 bucket are followed by a sample in a later
  bucket before the first bucket's normal closing second arrives
- **THEN** the earlier bucket is committed and appears in reads immediately

#### Scenario: A GPU card is runtime-suspended

- **WHEN** an engine row reports a tracked GPU card as runtime-suspended
- **THEN** each history ring for that card that already contains samples
  records a NaN gap
- **AND** rings without samples remain empty
- **AND** samples after resume are separated from samples before suspension

#### Scenario: History is updated and restarted

- **WHEN** a sample is pushed into a series
- **THEN** the push allocates no memory
- **AND** a process restart begins with no persisted monitor history

#### Scenario: Collector histories advance at their sampling cadence

- **WHEN** a published frame retains parts from collectors that were not sampled
- **THEN** memory PSI and cgroup-slice histories advance only when their
  respective collectors appear in the frame's sampled set
- **AND** retained values do not create duplicate history samples

#### Scenario: Interface spark scale excludes vanished links

- **WHEN** the Interfaces panel scales its sparklines
- **THEN** its peak uses only histories for live interface slots
- **AND** retained samples from vanished interfaces do not reduce live sparkline height

### Requirement: A Spark plot covers the interval it is labelled with

A `Spark` (single-row) monitor plot SHALL draw the whole selected interval at
any width: one sample per cell, with surplus values trimmed from the OLDEST
end so the cell at the right edge always covers the newest sample. The GPU
tab's fallback — the section stack shown when no engine devices are exposed —
SHALL follow this like any other `Spark` plot. A graph's footer SHALL describe
exactly the samples the plot covers: for `Spark`, `min`, `avg` and `max` are
read off the retained samples inside the plotted interval, the same half-open
interval the plot buckets, not off bucket peaks or samples outside it. `all`
MUST resolve to the retained history, capped at the retention horizon. `Area`
and `Line` keep their existing two-values-per-cell braille budgeting.

#### Scenario: A Spark plot is narrow or wide

- **WHEN** a `Spark` graph is laid out at a new cell width
- **THEN** it buckets one sample per cell over the selected interval
- **AND** the leftmost cell covers the oldest sample in that interval and the
  rightmost the newest, with neither end dropped

#### Scenario: The GPU fallback spark is drawn

- **WHEN** the GPU tab has no engine devices and renders the section stack
- **THEN** its headline plot spans the selected interval cell-for-cell
- **AND** a transient early in the interval and the newest sample are both
  visible at every width

#### Scenario: The interval's bounds change

- **WHEN** the window is narrowed, widened, or set to `all`
- **THEN** the plot and its footer resolve their bounds from one shared
  half-open interval
- **AND** samples outside that interval, including one stamped exactly at
  `now` and one older than the retention horizon, appear in neither

### Requirement: The monitor stays within its frame budget

At 240×60, the monitor perf workload SHALL report Overview and CPU model
rebuild and paint medians against reference targets of 2 ms and 0.3 ms. Those
wall-clock targets are informational and are not enforced by CI. Rendering
allocation tests SHALL keep their pinned allocation ceilings, and rasters SHALL
be computed only during repaint. Steady-state history graph paint SHALL reuse
its raster cell buffer and write raster cells directly to the surface instead
of constructing temporary per-row segment lines, staying below 100 allocations
per warmed paint.

#### Scenario: The perf workload reports a frame

- **WHEN** the monitor perf workload runs at 240×60
- **THEN** it reports Overview and CPU model rebuild and paint timing medians
  against the reference targets
- **AND** the CI gates enforce the pinned allocation ceilings, not those
  machine-dependent wall-clock targets

#### Scenario: No repaint is needed

- **WHEN** an idle wake has no new monitor frame or chrome damage
- **THEN** graph rasters are not recomputed
- **AND** render planning remains `Skip`

### Requirement: Monitor keys follow one scheme

Monitor tabs SHALL use one shared key scheme: Enter opens detail or returns to
the row's home tab; `f`/`F` focuses a panel while unzoomed and preserves the
selected panel while zoomed; `z` zooms; `w` changes grouping; and Escape clears
a filter or confirmation, then leaves detail, then zoom, then closes the
monitor. Containers shell uses `e`, and Containers `t` and `r` require y/n
confirmation. The footer keeps `f`/`F` available whenever multiple panels are
placed, even if a stored zoom target no longer resolves in the current layout.
On list tabs, navigation keys move the row cursor when rows exist; with no rows,
they scroll the viewport. `Home`, `End`, and `G` follow the same split, with
`Home` scrolling to the top and `End`/`G` to the bottom when there is no row
cursor. Modifier chords take precedence over filter and confirmation input:
`Ctrl-C` closes the monitor, `Ctrl-G` and Alt/Super chords pass through, and
other Ctrl chords do not act as typed letters or confirm actions. The scheme
MUST NOT add `ActionSpec` identifiers.

#### Scenario: Shared detail and panel keys work across tabs

- **WHEN** the user presses Enter, `z`, or `w` on a monitor tab, or presses
  `f`/`F` while unzoomed
- **THEN** the key performs the shared detail, focus, zoom, or grouping action
- **AND** Enter from a detail row can return to that row's home tab

#### Scenario: Focus keys preserve the selected panel while zoomed

- **WHEN** the user focuses a panel, zooms it, presses `f` or `F` while zoomed,
  and then unzooms
- **THEN** the selected panel remains focused
- **AND** zooming again selects that panel

#### Scenario: Escape unwinds monitor state

- **WHEN** a filter or confirmation, detail view, or zoom is active
- **THEN** Escape clears or leaves the most local active state first
- **AND** Escape closes the monitor only after those states are unwound

#### Scenario: Container actions are explicit

- **WHEN** the user opens a shell for a selected container
- **THEN** the shell action uses `e`
- **AND** stop (`t`) and restart (`r`) require a y/n confirmation without adding
  `ActionSpec` identifiers

#### Scenario: Modifier chords take precedence in sub-modes

- **WHEN** a filter or confirmation is active and the user presses `Ctrl-C`,
  `Ctrl-G`, an Alt/Super chord, or another Ctrl chord
- **THEN** `Ctrl-C` closes the monitor
- **AND** `Ctrl-G` and Alt/Super chords pass through
- **AND** other Ctrl chords do not enter filter text or confirm an action

#### Scenario: Navigation handles empty list tabs

- **WHEN** a list tab has rows and the user presses a navigation key
- **THEN** navigation moves the row cursor and the viewport follows it
- **WHEN** a list tab has no rows and the user presses `Home`, `End`, or `G`
- **THEN** `Home` scrolls the viewport to the top
- **AND** `End` and `G` scroll the viewport to the bottom
