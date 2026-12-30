# disk-lifecycle Specification

## Purpose

TBD - created by archiving change reclaim-idle-worktree-targets. Update Purpose after archive.

## Requirements

### Requirement: Abandoned worktrees release their build artifacts

thegn SHALL reclaim a worktree's `target/` once nothing in that worktree —
source files or build output — has been modified for `[disk] idle_clean_days`
days. The checkout itself MUST be kept; only regenerable build artifacts are
removed. `idle_clean_days = 0` SHALL disable the rule.

The rule MUST NOT act on the active worktree, a worktree with a thegn-spawned
build or test running, a worktree with uncommitted changes, or a `target/`
smaller than the module's minimum-worth-reclaiming floor. These exemptions exist
because an unexpected cold rebuild is a real cost to work in flight; the rule
targets abandonment, which the existing merge/close rules do not cover.

The decision SHALL be a pure function of already-measured facts (path, `target/`
bytes, seconds since the newest modification, seconds since thegn last
reclaimed it, and the active/building/dirty/awaiting-verification flags), so it
is testable without a filesystem.

Explicit `thegn wt disk --worktree P` and `thegn wt clean --worktree P` SHALL
perform filesystem operations on the resolved `PathBuf`, preserving all path
bytes. Cache operations SHALL use a separate store key: an exact path key takes
precedence over canonical aliases, and a cache write or deletion SHALL be
skipped when no lossless UTF-8 key is available. The active-worktree guard
SHALL read `$THEGN_WORKTREE` as an OS path so non-UTF-8 paths remain protected.

#### Scenario: Explicit path and cache key differ

- **WHEN** an explicit worktree path resolves through a symlink to a path with
  non-UTF-8 bytes, or multiple store keys name the same directory
- **THEN** measurement and cleanup use the resolved filesystem path, cleanup
  protects it when active, and cache work uses the exact matching row or is
  skipped when no lossless key exists

#### Scenario: A worktree nobody has touched for weeks

- **WHEN** a worktree with a multi-GiB `target/`, no running build, and no
  uncommitted changes has had nothing modified in it for longer than
  `idle_clean_days`
- **THEN** its `target/` is reclaimed, the checkout is left intact, and a
  notification records the bytes recovered and that the reason was idleness

#### Scenario: Work in flight is never surprised

- **WHEN** the idle threshold is exceeded but the worktree is the active one, has
  a running build, or has uncommitted changes
- **THEN** nothing is reclaimed

#### Scenario: The rule is switched off

- **WHEN** `idle_clean_days` is 0
- **THEN** no worktree is reclaimed on idleness however old it is

#### Scenario: Checkout contents cannot steer a reclaim

- **WHEN** a checkout commits a `.cargo/config.toml` naming a `target-dir`
  elsewhere or a `rustc-wrapper`, a `rust-toolchain.toml` naming a toolchain
  `path`, or a `target` symlink pointing outside the checkout
- **THEN** for an unchanged checkout path, reclaiming runs no program from the
  checkout and deletes only its `target/` directory: `cargo clean` runs from
  the filesystem root with absolute `--manifest-path` and `--target-dir`
  arguments, and a symlinked `target` is left alone
- **AND** concurrent replacement of the checkout pathname is not covered by
  this guarantee; reclamation currently uses pathname checks and deletion

### Requirement: Disk pressure evicts least-recently-used build artifacts

When `[disk] reclaim_on_low_disk` is enabled and free space on the worktrees'
filesystem is at or below `[stats] disk_free_critical`, thegn SHALL evict
worktree `target/` dirs least-recently-touched first, stopping as soon as enough
bytes have been selected (counting any idle-rule reclaims in the same round) to
reach a planning target of `[stats] disk_free_warn` plus a fixed overshoot margin
(`LOW_DISK_OVERSHOOT_PCT`, 5 percentage points), bounded by the bytes available
in eligible candidates. The planner selects the next candidate only while the
planned bytes remain below that target; it stops when planned bytes reach or
exceed it. The target is a planning goal, and actual cleanup may recover fewer
bytes than planned. The overshoot is deliberate hysteresis: stopping exactly on
the warn line leaves the filesystem one build away from critical, so the rule
would fire again on the next round.

This rule SHALL reuse the existing free-space thresholds rather than introduce an
absolute size budget: an absolute total is permanently exceeded on a machine that
runs many worktrees, and a threshold that is always tripped carries no
information. `[disk] warn_threshold_gb` therefore remains a reporting threshold
for `thegn disk` and MUST NOT drive automatic reclaim.

Unlike the idle rule, uncommitted changes SHALL NOT exempt a worktree — pressure
is an emergency. The active worktree, a worktree with a running build, and any
worktree touched within the recent-activity window MUST still be exempt.

Two further exemptions apply to both the idle and the pressure rule when the
host records the corresponding state. A worktree recorded as still awaiting
verification — one carrying an unclosed pipeline dispatch row — MUST NOT be
reclaimed at any pressure, because the reviewing stage has still to build
there. If reading the pipeline roster fails, the host supplies an empty
dispatch set, so the planner cannot apply this exemption. A worktree whose
`target/` has a recorded reclaim timestamp within the reclaim cooldown
(`RECLAIM_COOLDOWN_SECS`, six hours) MUST NOT be reclaimed again until the
cooldown has elapsed, so that reclaim and rebuild cannot oscillate on a disk
that stays near the critical line. Missing or unreadable reclaim timestamps are
treated as no recorded reclaim, so the cooldown exemption cannot be applied.

#### Scenario: The filesystem crosses its critical line

- **WHEN** free space is at or below `disk_free_critical` and several worktrees
  hold reclaimable `target/` dirs
- **THEN** the least-recently-touched ones are reclaimed, in that order, only as
  far as is needed to reach `disk_free_warn` plus the overshoot margin, and the
  notification records that the reason was low disk

#### Scenario: Eviction overshoots the warn line

- **WHEN** free space is at or below `disk_free_critical` and the planned bytes
  remain below `disk_free_warn` plus the overshoot margin after a candidate
- **THEN** the planner considers the next least-recently-touched candidate; it
  stops when planned bytes reach or exceed the target, or when no eligible
  candidates remain. Actual cleanup may recover fewer bytes than planned, so
  the next round is not guaranteed to find free space above the warn line.

#### Scenario: Unverified work is never evicted

- **WHEN** the filesystem is under pressure and the host recorded an unclosed
  pipeline dispatch row awaiting verification for a candidate worktree
- **THEN** that worktree is skipped at any pressure and the next candidate is
  considered instead. If the host cannot read the pipeline roster, it supplies
  an empty dispatch set and this exemption does not protect the worktree.

#### Scenario: A recently reclaimed worktree is left to rebuild

- **WHEN** a candidate's `target/` has a recorded reclaim timestamp less than
  the reclaim cooldown ago and has since been rebuilt
- **THEN** neither rule reclaims it again until the cooldown has elapsed
  Missing or unreadable timestamps are treated as no recorded reclaim and do
  not trigger this exemption.

#### Scenario: There is room on the disk

- **WHEN** free space is above `disk_free_critical`
- **THEN** no worktree is evicted for pressure, however large its `target/`

#### Scenario: An agent is mid-task

- **WHEN** the filesystem is under pressure but a candidate worktree was modified
  within the recent-activity window
- **THEN** that worktree is skipped and the next least-recently-touched one is
  considered instead

### Requirement: Seeded SSH worktrees are measured and reclaimed on their host

For a worktree thegn seeded onto an SSH host, the background scan SHALL measure
the checkout and its `target/` on that host with one bounded command per host,
on a lane separate from the local scan, normally attempting each worktree at
most once every ten minutes; a reclaimed worktree MAY be measured again on the
next round. The idle and low-disk rules SHALL be planned per host: a host's
candidates are judged only against that host's own free space, and idle age is
computed from that host's own clock.

A remote worktree MUST NOT report the size of its local checkout as its own. Its
size is unknown until its host has answered, and a size cached for one location
SHALL be dropped when the recorded location changes. A remote size MUST NOT be
subtracted from the local repository root that contains the local checkout, and
MUST NOT be added to totals shown for the local filesystem. The monitor's manual
clean SHALL refuse a remote worktree with a message and keep its cached size.

Before removing a remote `target/`, thegn SHALL verify that the path is
physically inside the host's seed tree, that `target` is a real directory, that
no file in the worktree was modified within the recent-activity window and, where
`flock` is available, that no Cargo build lock is held. Checkouts thegn did not
seed, checkouts shared by several rows, and provider sandboxes SHALL NOT be
measured or reclaimed by this pass.

#### Scenario: Only one host is under pressure

- **WHEN** two hosts hold reclaimable `target/` dirs and only one of them is at
  or below `disk_free_critical`
- **THEN** the low-disk rule picks only targets on that host

#### Scenario: A worktree moves to an SSH host

- **WHEN** a worktree with a cached local size is seeded onto an SSH host
- **THEN** the local size is dropped and no size is shown until the host has
  been measured

#### Scenario: The host does not answer

- **WHEN** the SSH host is unreachable or the measurement exceeds its deadline
- **THEN** no worktree without a completed measurement is reclaimed, local scans
  are not delayed, and the attempted worktrees are not tried again before the
  next interval

#### Scenario: Manual clean on a remote worktree

- **WHEN** the user presses `x` on a remote worktree in the monitor's Disk tab
- **THEN** no confirmation opens, nothing is removed on either machine, and the
  footer says the `target/` is on another host

### Requirement: Reclaim runs off the event loop and explains itself

The local reclaim pass SHALL run on the existing background measurement lane at the
tail of a disk-scan round — never on the event loop, never before the first
frame, and adding no new wake source. It MUST decide only from measurements taken
in that same round, so no reclaim is ever made from a stale size or mtime.

Every reclaim SHALL record a `disk_cleaned` notification naming the worktree, the
bytes recovered, and which rule fired, so the next attach can account for the
cold rebuild rather than presenting it as unexplained.

Turning off the per-worktree size badges MUST NOT disable reclaim: visibility and
lifecycle are separate settings.

#### Scenario: Size badges are hidden

- **WHEN** `[disk] show_sizes` is false and at least one reclaim rule is enabled
- **THEN** the background round still measures and still reclaims

#### Scenario: A round reclaims something

- **WHEN** a background disk-scan round reclaims a worktree's `target/`
- **THEN** the size cache row for that worktree is dropped, a `disk_cleaned`
  notification carrying the byte count and the reason is written, and the UI is
  woken to repaint

### Requirement: Build-lane inventory is read-only and evidence-based

`thegn wt disk --lanes` SHALL inventory the immediate subdirectories of one
checkout's `target/lanes/` and report, per lane, its apparent-byte size, the
regenerable build output inside it, the owning worktree it can verify, its
activity evidence, an eligibility class, and a reason. Without `--apply` it MUST
NOT remove or modify lane contents, write the `worktree_disk` cache, or scan any
other worktree. Per-lane and aggregate sizes MUST use the same apparent-byte
accounting as `thegn disk`, so a lane's `target/` and a worktree's `target/` are
the same unit; only lanes classified `eligible` contribute to the eligible
total.

Checkout-lane ownership MUST come from the lane's own git checkout, never from
the checkout that contains it. A checkout whose git dir does not resolve or has
no readable `HEAD` SHALL have unknown ownership. The owner is the lane's own
checkout path, not a job. A bare Cargo target lane has no checkout; its ownership
may instead be proven by the owner marker described below. Activity MUST be
Cargo's own per-profile `.cargo-lock` — held, never waited on — or the newest
write anywhere in the lane, using the same recent-activity window as low-disk
eviction. A held lock or recent write takes precedence over missing ownership:
the lane is `held` because a build may own it. A lane SHALL be eligible only
when it is a build lane, has a verifiable checkout owner or bare-lane owner
proof, holds no build lock, and has been idle longer than that window; every
other lane MUST be reported `held` or `unknown` with its reason.

#### Scenario: Active, idle, locked, and unowned lanes

- **WHEN** the inventory reads a lane written moments ago, one idle for days, one
  whose Cargo lock is held, and one with no checkout of its own
- **THEN** it reports the fresh and locked lanes as `held`, the verified idle
  lane as `eligible`, and the unowned lane as `unknown`, prints a reason for
  each, and leaves every lane's contents byte for byte intact

#### Scenario: A checkout has never coordinated a lane

- **WHEN** the selected checkout has no `target/lanes/` directory
- **THEN** the inventory reports no lanes and exits successfully

### Requirement: Verified inactive lanes can be reclaimed explicitly

`thegn wt disk --lanes --apply` SHALL reclaim only the lanes the inventory
classifies `eligible`: a build lane with a verifiable owner, no held Cargo lock,
and no write inside the recent-activity window. It MUST re-read lane directory
identity, kind, owner and branch, Cargo lock state, newest write, and measured
bytes for each candidate immediately before removal. A candidate whose evidence
changed, or is ambiguous, SHALL be retained and reported with the reason and
the fresh class from that re-check: `held` only on positive activity evidence
(a held Cargo lock, a recent write, or a newest write later than the report),
otherwise `unknown`. A decrease in newest mtime, such as deleting the newest old
artifact, is ambiguous and SHALL be `unknown`, not activity. Lanes SHALL be
accounted by their own directory, so two lanes whose names render alike are
reported separately.

Removal SHALL take only regenerable build output: a checkout lane's `target/`
subtree, leaving its `.git`, `Cargo.toml` and sources. A checkout lane directory
SHALL never be removed whole. A bare Cargo target dir is itself build output: it
SHALL be reported `unknown` and kept until an ownership proof exists, and SHALL
be removed whole only on that proof. The proof is an owner marker
(`.thegn-lane-owner`) whose worktree id equals its absolute creator path and
names a registered worktree, whose creator path no longer exists while its
parent directory does, and whose last use is outside the recent-activity window,
on a lane that holds no `.git`, `Cargo.toml`, `src/` or `.rs` file and no held
Cargo lock. An owner marker SHALL be a regular file no larger than 512 KiB
(524288 bytes), including its JSON body and trailing newline. The reader SHALL
open the marker without following symlinks and read the checked regular-file
descriptor, refusing oversized, symlinked, or other non-regular markers as
ownership proof; such a marker SHALL leave its lane `unknown` and kept. The
writer SHALL refuse to publish a marker whose final serialized bytes exceed
that limit, leaving any existing marker unchanged. Shared build targets created
for a worktree SHALL carry an atomically written owner marker naming that
worktree before Cargo receives the target path. Cargo build locks SHALL be held
across each removal, and a
failed or partial removal SHALL make the command exit non-zero.
Rebuild-cost measurement is a manual operator step. The selected checkout, other lanes, ordinary `target/` output, and lane
evidence outside the removed output MUST remain untouched. The apply report
SHALL include removed lane IDs and paths, apparent bytes actually removed,
every lane left untouched with its reason, and cleanup duration. Removal SHALL
be per lane so a partial run is retryable. Cleanup is opt-in and never runs
automatically; omitting `--apply` stops future lane cleanup. The operator
handoff SHALL record the bytes actually reclaimed, the skipped lanes, and the
next comparable build's duration so rebuild cost can be compared with the
recovered bytes.

#### Scenario: A lane activates between report and apply

- **WHEN** the dry run marks a lane eligible but a build lock is held or a file
  in the lane is written before apply
- **THEN** apply skips the lane, reports it as held with the fresh evidence, and
  removes nothing from it

#### Scenario: A bare target lane's owner is gone

- **WHEN** a bare Cargo target lane carries a regular-file owner marker within
  the size limit naming a registered worktree whose path no longer exists,
  unused for longer than the recent-activity window, holding no sources and no
  held Cargo lock
- **THEN** the inventory reports it `eligible` and apply removes the lane
  directory whole; without that proof it is reported `unknown` and kept

#### Scenario: A bare target lane's marker cannot be read safely

- **WHEN** a bare Cargo target lane's owner marker is a symlink, not a regular
  file, or larger than the marker size limit
- **THEN** the lane is reported `unknown` and kept even when the marker's fields
  would otherwise qualify

#### Scenario: Ownership changes after report

- **WHEN** the lane's own checkout is replaced or switched to another branch
  after the dry run
- **THEN** apply leaves the lane untouched and reports the changed ownership

#### Scenario: A shared build target records its creating worktree

- **WHEN** thegn prepares a per-worktree shared Cargo target directory
- **THEN** the directory has a valid atomic owner marker naming the worktree
  within the size limit, and `thegn wt disk --lanes` verifies that owner before
  considering reclaim

#### Scenario: Cleanup partially succeeds

- **WHEN** one candidate is removed and another is held
- **THEN** the report states the bytes actually removed and the reason the held
  lane was skipped, and a later apply can reclaim the still-eligible lane
  without relying on the earlier pass
