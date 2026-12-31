# Remote health

## ADDED Requirements

### Requirement: A remote sandbox's live health is readable on demand

thegn SHALL read a remote sandbox's live health with one short read-only exec
inside it, reporting CPU load and cores, memory used against the limit (the
cgroup v2 limit when set, else the VM's total) with memory pressure, disk use
of `/` including available space, uptime, boot id, kernel OOM kills in the
current boot, and the time left before the env's `max_lifetime_secs`. A fact
the sandbox cannot report
MUST be shown as unknown, never invented. When the probe cannot run or prints
output that is not a probe's, the health MUST be `unknown` with the reason.

#### Scenario: Fleet inspect with a probe

- **WHEN** the user runs `thegn fleet inspect <sprite> --env <S> --probe`
- **THEN** the report adds health, uptime, boot id, CPU load, memory, disk and
  lifetime left, and `--json` carries the same as a `health` object

#### Scenario: An adopted sprite's lifetime counts from adoption

- **WHEN** the probed sprite was created long ago and adopted recently, and
  this scope's ledger record carries the adoption time
- **THEN** lifetime left is aged from the later of the API `created_at` and the
  record's `created_at`, as `env reap` and the lifetime reaper age it

#### Scenario: The probe cannot run

- **WHEN** the probe exec fails, times out or exits non-zero
- **THEN** the health is `unknown` and the reason is printed, with no sample

### Requirement: Restarts and OOM kills are named specifically

thegn SHALL classify two samples of one sandbox: a changed boot id is a
restart, likely out of memory when the earlier sample was at or above 90% of
its memory limit or had OOM kills; new kernel OOM-kill lines in the same boot
name the killed process and its resident size. Warnings MUST name the cause
(for example `sprite out of memory: kernel killed rustc 3.7 GB`) rather than a
transport symptom such as a stream ending.

#### Scenario: Reboot after memory pressure

- **WHEN** the previous sample used 3.7 GB of a 4.0 GB limit and the current
  sample has a different boot id
- **THEN** the warning reads
  `sprite restarted: likely out of memory (3.7 GB of 4.0 GB used before the restart)`

#### Scenario: OOM kill without a restart

- **WHEN** the current sample has a kernel OOM-kill line not in the previous
  sample of the same boot
- **THEN** the warning names the killed process and its resident size

#### Scenario: Already-seen kills are not repeated

- **WHEN** both samples of the same boot carry the same OOM-kill lines
- **THEN** no warning is raised

#### Scenario: Identical kills are told apart by pid

- **WHEN** the previous sample's kept kill lines are five `rustc` kills and the
  current sample's window has shifted by one further `rustc` kill
- **THEN** the new kill is reported, because kills are matched by pid as well
  as process name and resident size

### Requirement: Health is summarised as a level

thegn SHALL summarise a sample as `ok`, `warn` (memory or disk at 90% or
more, or OOM kills this boot) or `unknown` (no sample), and SHALL warn when a
sandbox's lifetime has less than an hour left.

#### Scenario: Memory near the limit

- **WHEN** a sample's memory is at 95% of its limit
- **THEN** its level is `warn`

### Requirement: The Remotes table grades disks and provider states honestly

The Remotes table SHALL mark a filesystem critical for low free space (under
1 GiB) only when it is larger than four times that floor; smaller filesystems,
such as a cloud image's `/boot/efi`, SHALL be graded by used percent alone. It
SHALL show a remote as running only for a known running state word
(`running`, `started`, `active`); provider failure words (`error`, `failed`,
`build_failed`, …) SHALL show as `failed` and count as a warning. Stopped
states such as `stopped` SHALL show as asleep, and transitional states such as
`starting` SHALL show as booting. Only an unrecognised state word SHALL show as
unknown.

#### Scenario: Small EFI partition

- **WHEN** a sample has a 100 MB `/boot/efi` mount that is 6% used
- **THEN** that mount does not make the row critical

#### Scenario: Provider reports a failure

- **WHEN** the provider lists a remote as `build_failed`
- **THEN** its state reads `failed`, it is not counted as up, and its figures
  are greyed

### Requirement: A background sampler watches running sandboxes

thegn SHALL probe each running remote worktree sandbox about once every five
minutes while a client is attached, store the latest and previous reading in
the state DB, and MUST NOT probe a sandbox the provider reports cold, warm,
stopped, failed, aborted or of unknown state. Failed and aborted sessions are
terminal states, not evidence of idle sleep; when a later running session has
a new boot id, the restart cause SHALL remain unknown unless other evidence
identifies it. A probe that fails or times out MUST store no
sample and back that sandbox off for 5 minutes. Restart and OOM events, and a
lifetime under one hour, SHALL each raise one notification and one
`remote_events` journal row
(500 rows and 30 days per sandbox). A restart whose cause is otherwise unknown
SHALL be named from provider facts: idle sleep when the provider showed the
sandbox cold between samples, lifetime expiry when it is past
`max_lifetime_secs`.

#### Scenario: A cold sandbox

- **WHEN** the provider reports a sandbox cold
- **THEN** the sampler runs no exec in it and stores no sample

#### Scenario: A terminal Vercel session is skipped without an idle clue

- **WHEN** a Vercel sandbox reports `failed` or `aborted` between health
  samples
- **THEN** the sampler runs no probe for that session, does not mark it as
  idle, and reports a later new boot id with unknown cause absent other evidence

#### Scenario: An event is raised once

- **WHEN** a restart is classified and the next sample is of the same boot
- **THEN** one notification and one journal row exist for it, and none is
  added by the later sample

### Requirement: The sampler probes SSH hosts

The background sampler SHALL also run the health probe over ssh on the host of
each `placement = "ssh"` env, with the same cadence, back-off, journal and
notifications, whether or not a provider env is configured or its fleet listing
succeeds. Envs that resolve to the same SSH connection SHALL share one probe and
one stored state, whatever the envs are called. Host events SHALL name the env
and carry no worktree. The probe MUST NOT forward the local ssh agent, even when
the env, its extra args or the ssh config ask for forwarding, and MUST NOT reuse
a shared ssh master.

#### Scenario: Only an SSH env is configured

- **WHEN** the config has one `placement = "ssh"` env and no provider env
- **THEN** the sampler has one target, that env's host

#### Scenario: An SSH env also names a provider

- **WHEN** an SSH env's provider account lists a sandbox that a worktree owns
- **THEN** the sandbox is probed through the provider and the host over ssh, and
  neither reading is stored for the other

#### Scenario: Another env takes over the host's name

- **WHEN** a host's disk alert stands and an earlier-sorting env for the same
  connection is added
- **THEN** no second alert is raised

### Requirement: An unreachable SSH host is reported once

For each sampled SSH host, thegn SHALL store when it last answered, when its
current run of failed probes began, and the last error. When two probes in a row
cannot reach the host, thegn SHALL raise one `resource_alert` notification and
one `host_unreachable` journal row, and MUST NOT raise another until the host has
answered; the first answer after that SHALL raise one notification and one
`host_recovered` row. This state SHALL survive a thegn restart. A failure within
one minute of the last counted one is the same outage seen by another thegn
process and MUST NOT count again. A host that answers but gives no usable sample
counts as reached. Text SHALL say "unreachable", never "asleep": the two cannot
be told apart from the client.

`thegn host list` and `thegn host status` SHALL show `unreachable since <time>,
last seen <time>` for such a host, and their `--json` output SHALL carry
`unreachable_since_ms`, `last_seen_ms`, `first_failure_ms`, `last_failure_ms` and
`last_error`, null where nothing is known.

#### Scenario: One failed probe

- **WHEN** one probe of a host fails and the next succeeds
- **THEN** no event is raised

#### Scenario: An outage and its end

- **WHEN** four probes in a row cannot reach a host and the next two succeed
- **THEN** one unreachable event is raised, at the second failure, and one
  recovery event, at the first success

#### Scenario: The host answers without a sample

- **WHEN** ssh reaches a host three times but the probe exits 127 there
- **THEN** no unreachable event is raised, and the error is stored

### Requirement: A filling disk is raised once per crossing

Disk use SHALL be the capacity `df` reports, which excludes reserved blocks.
When a sample shows `/` at 90% or more, thegn SHALL raise one `resource_alert`
notification and one `disk_pressure` journal row. It MUST NOT raise another for
that sandbox or host until a sample has shown `/` below 85%. This state SHALL
survive a thegn restart, and a sample without a disk reading leaves it
unchanged. The state, the journal row and the notification SHALL be stored
together or not at all.

#### Scenario: Two crossings

- **WHEN** successive samples show 85, 91, 92, 80 and 91 percent
- **THEN** exactly two alerts are raised, at the two 91 percent samples

#### Scenario: The alert cannot be written

- **WHEN** a sample crosses 90% but its notification cannot be stored
- **THEN** nothing of that sample is kept, and the next sample at 90% or more
  raises the one alert

### Requirement: Doctor judges a builder's free disk

`thegn doctor` SHALL flag an SSH builder whose free disk is below its
configured `min_free_disk_mib` floor, or unknown while a floor is set, and such
a builder is not healthy. Without a floor, free disk is only reported.

#### Scenario: Low-disk builder

- **WHEN** a reachable builder with a 10240 MiB floor has 1 GiB free
- **THEN** its doctor line says the disk is low and names the floor

### Requirement: A lost exec stream names its cause

When an exec stream ends without an exit status, thegn SHALL run one fresh
probe, and when the boot id differs from the stored previous reading it MUST
print the specific restart warning instead of `exec stream ended without an
exit status`.

#### Scenario: Stream ends across a reboot

- **WHEN** a sprite exec stream drops and the probe shows a new boot id
- **THEN** the line printed is the classified warning, not the bare message

The stream-end probe MUST NOT store its reading, journal an event or raise a
notification: it does not know the owning worktree. The background sampler
stays the only writer, so its next visit still sees the boot change and raises
the restart for the owning worktree.

#### Scenario: The sampler still raises the restart after a stream-end probe

- **WHEN** a stream-end probe has explained a reboot
- **THEN** the stored reading still carries the previous boot id, and the
  sampler's next visit journals the restart and raises its notification on the
  owning worktree, never on an empty worktree path

### Requirement: The current worktree's sandbox health is readable on every surface

`thegn env status` SHALL report the current worktree's remote sandbox on any
exec-capable provider: provider state, lifetime left, estimated cost and the
health probe. The same report SHALL be served read-only over the control API
(`env.status`) and MCP (`env_status`). thegn SHALL NOT probe a sandbox the
provider reports cold or stopped.

#### Scenario: Asleep sandbox

- **WHEN** the provider lists the sandbox as `stopped`
- **THEN** the report has level `unknown` with a "not probed" reason and no
  exec is opened

#### Scenario: Watching for restarts

- **WHEN** `env status --watch` sees a boot id different from the previous
  probe's
- **THEN** it prints the restart warning once
