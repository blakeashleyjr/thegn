# placement Specification

## Purpose

TBD - created by archiving change add-placement-engine. Update Purpose after archive.

## Requirements

### Requirement: Placement lifecycle commands are bounded

thegn SHALL run configured provider bring-up and teardown commands and
Kubernetes apply/run/wait/delete commands with a finite deadline and null
stdin. A timeout SHALL fail the lifecycle operation with an error naming the
command that timed out. Kubernetes bring-up SHALL continue to check readiness
when apply/run exits with an ordinary already-exists error.

#### Scenario: A stalled Kubernetes bring-up reports the command that stalled

- **WHEN** `kubectl apply` or `kubectl run` exceeds the placement lifecycle
  deadline
- **THEN** bring-up fails with that command named and does not start a second
  readiness wait

#### Scenario: An existing Kubernetes pod is still checked for readiness

- **WHEN** `kubectl apply` or `kubectl run` reports that the pod already
  exists
- **THEN** bring-up proceeds to the bounded readiness check

#### Scenario: A lifecycle command cannot wait for terminal input

- **WHEN** a provider lifecycle command or Kubernetes credential plugin tries
  to read from stdin
- **THEN** it receives EOF rather than waiting on the interactive terminal

#### Scenario: A successful lifecycle command may leave a detached helper

- **WHEN** the lifecycle leader exits successfully after starting a background
  helper with redirected standard streams
- **THEN** the helper remains running, while a command that exceeds its
  deadline still has its process group terminated

Successful lifecycle exits remain successful when diagnostic stderr exceeds
its capture cap, because stderr is diagnostic and does not change the completed
side effect. Actual supervision and pipe-read failures SHALL remain distinct
from diagnostic truncation.

### Requirement: Kubernetes pod targets are safe resource operands

A `k8s` placement SHALL accept the configured pod target as a bare pod name or
in kubectl's `pod/<name>` or `pods/<name>` resource form and SHALL target the
same pod across apply/run bring-up, readiness wait, deletion, exec, and
port-forward. Deleting or forwarding SHALL pass a single `pod/<name>`
resource operand, never a bare flag-like token, and bring-up SHALL reject an
invalid pod name before passing a bare name to `kubectl run`.

#### Scenario: Equivalent pod name and resource forms target the same pod across lifecycle and forwarding

- **WHEN** a `k8s` environment configures its pod as `name`, `pod/name`, or
  `pods/name`
- **THEN** bring-up, the readiness wait, deletion, exec, and port-forward all
  target that same pod, with deletion and forwarding using a single resource
  operand

#### Scenario: A flag-like pod name cannot inject a lifecycle option

- **WHEN** a `k8s` pod target resolves to a flag-like name beginning with `-`,
  such as `pod/--all` or `pods/--all`
- **THEN** deletion and forwarding keep a single `pod/--all` resource operand
  instead of a separate `--all` option, and image-driven bring-up rejects the
  invalid name rather than passing it bare to `kubectl run`

### Requirement: Placement lifecycle diagnostics are redacted and inert

thegn SHALL redact credential-bearing argument values, known credential shapes
and separate secret flag/value pairs from placement lifecycle errors before
they reach the user interface, and SHALL render terminal control sequences
inert while preserving ordinary diagnostic text.

#### Scenario: A lifecycle failure echoes a credential or terminal escape

- **WHEN** a provider or Kubernetes lifecycle command fails and its argv or
  stderr contains a credential, a separate secret flag and value, or terminal
  control sequences
- **THEN** the returned error keeps the ordinary diagnostic text with the
  credential values redacted and terminal controls rendered inert

### Requirement: Selected worktree placement inspection is read-only and selection-bound

thegn SHALL expose a fresh broker dry-run and the latest recorded placement
decision for the exact selected worktree through a read-only control route and
the native GUI. The GUI SHALL show the worktree identity, chosen placement,
and every eligible or excluded candidate reason. It SHALL distinguish the
fresh plan, the last recorded decision, and unavailable data. Replies for a
worktree that is no longer selected MUST be discarded. Inspection MUST NOT
reserve capacity or append a placement event.

#### Scenario: Fresh plan and recorded decision are distinct

- **WHEN** a selected worktree has an available planner and a recorded event
- **THEN** the GUI labels and renders the fresh dry-run separately from the
  latest persisted decision and its candidate reasons

#### Scenario: Planner disabled and history empty

- **WHEN** the placement engine is disabled and no decision exists for the
  selected worktree
- **THEN** the GUI reports that the fresh plan is unavailable and that no
  decision has been recorded

#### Scenario: Selection changes before the reply

- **WHEN** the user selects another worktree while placement inspection is in
  flight
- **THEN** the reply for the former selection does not open or replace the
  current inspection

### Requirement: Placement decisions are pure, deterministic, and explainable

thegn SHALL compute every placement decision (dedicated / packed /
provision / queue / reject) as a pure function of a snapshot of host
capacities, tenancies, policy, and the clock — the same inputs MUST always
produce the same decision — and SHALL record each decision with per-candidate
ineligibility reasons so a user can ask why a sandbox landed where it did.

#### Scenario: Same snapshot, same decision

- **WHEN** `decide_placement` is evaluated twice over an identical snapshot
- **THEN** it returns an identical decision, including the ranked alternates

#### Scenario: A decision trace is recorded

- **WHEN** the engine places (or refuses to place) a sandbox
- **THEN** a placement event is persisted carrying the decision, the chosen
  target, and each candidate host's fits/trust-gate outcome

### Requirement: Trust gates packing before cost

thegn SHALL evaluate isolation and zone constraints before any
capacity or cost ranking: a sandbox MUST NOT be packed onto a host whose
isolation class does not satisfy the request's requirements, and MUST NOT be
packed onto a host whose current tenants belong to a different zone,
regardless of free capacity.

#### Scenario: Zone co-tenancy refused despite free capacity

- **WHEN** a request in zone `clientA` targets a host with ample free
  capacity whose only tenant belongs to zone `clientB`
- **THEN** the host is ineligible with reason `ZoneCoTenancy` and the engine
  moves to the next lane

### Requirement: Capacity reservations are atomic across processes

thegn SHALL reserve a sandbox's declared resource floor on its chosen host
via a single guarded SQL statement enforcing the capacity ceiling, zone
co-tenancy, and dedicated exclusivity, so that two concurrent spawns racing
for the last slot resolve to exactly one winner; the loser MUST re-rank and
retry bounded times before falling to the exhaustion policy. A reservation
whose driver dies MUST be swept after a TTL.
Memory floors MUST be persisted exactly, and values outside SQLite's signed
integer range MUST be rejected before the ledger is modified, including for
forced pinned reservations. Optional memory ceilings MUST round-trip bit-exact
as `u64` through the ledger, including values above `i64::MAX`, and guarded
release MUST compare the observed ceiling using the same bit-exact encoding.

#### Scenario: Two spawns race for the last slot

- **WHEN** two processes decide `Packed` onto the same nearly-full host
  concurrently
- **THEN** exactly one reservation succeeds and the other walks its ranked
  alternates (or provisions/queues per policy)

For the in-memory capacity check, each scaled ceiling is calculated as
`spec × overcommit_pct / 100` with integer division. The result is exact when
representable as `u64` and saturates at `u64::MAX` when the scaled value is
larger. The sum of reserved floors and the requested floor is checked per
axis; a sum above `u64::MAX` is ineligible. These arithmetic guarantees
describe the in-memory check. The SQLite reservation statement is a separate
numeric boundary and is not covered by this in-memory guarantee.

#### Scenario: Saturated SQLite ceiling permits a representable request

- **WHEN** a host spec or computed ceiling exceeds SQLite's signed integer
  range and is persisted as a saturated ceiling of `i64::MAX`
- **THEN** the reservation guard treats that ceiling as `i64::MAX` and admits
  a normal request whose floor fits, while refusing memory floors that exceed
  the representable range

#### Scenario: Unrepresentable memory floor leaves the ledger unchanged

- **WHEN** a reservation or forced pin requests a memory floor greater than
  `i64::MAX`
- **THEN** the request is rejected without inserting or replacing a tenancy
  row, and existing reserved totals remain intact

#### Scenario: Oversized optional memory ceiling round-trips and releases

- **WHEN** a reservation or forced pin requests an optional memory ceiling
  greater than `i64::MAX`
- **THEN** the stored tenancy reads the ceiling back as the exact same `u64`
  and a compare-and-swap release matching the observed row succeeds

### Requirement: Hosts with unknown specs never pack

thegn SHALL treat a host without an authoritative resource spec as
ineligible for packing (it MAY still serve a dedicated placement), because an
overcommit ceiling computed from an unknown base is meaningless.

#### Scenario: Spec-less host skipped for packing

- **WHEN** the pool contains a Ready host whose capacity row has no cpu/mem
  spec
- **THEN** packing skips it with reason `UnknownSpec` while a dedicated
  request may still choose it

### Requirement: Hosts below their disk floor take no new placements

thegn SHALL treat a host whose latest probe measured less than 2 GiB of free
disk as having no capacity: it MUST be ineligible for both packed and
dedicated placement with reason `DiskFloor`, regardless of its CPU, memory,
ownership, or whether it has a capacity spec. Isolation and zone reasons SHALL
still be reported first. A host whose free disk was not measured MUST NOT be
excluded for this reason. Worktrees already placed on the host keep their
placement.

#### Scenario: A nearly full host with idle memory is skipped

- **WHEN** a host has ample available memory and 1 GiB of free disk
- **THEN** the placement plan skips it with outcome `disk_floor` and considers
  the remaining hosts

#### Scenario: A config-only host is judged by its first live probe

- **WHEN** a host declared only in config has no stored state and its first
  live probe reports 1 GiB of free disk
- **THEN** the placement plan skips it with outcome `disk_floor`

#### Scenario: A provisioned host measured below the floor is refused

- **WHEN** autoscale creates a managed host and a stored sample already
  measures it below the disk floor
- **THEN** no new reservation is made on it and the decision trace lists it
  with outcome `disk_floor`

#### Scenario: An unmeasured disk does not exclude a host

- **WHEN** a host's probe reported no free-disk figure
- **THEN** the disk floor does not affect its eligibility

### Requirement: Dedicated placements prefer the smallest ready empty host

When several empty hosts are eligible for a dedicated placement, thegn SHALL
prefer Ready hosts, then the smallest declared spec by CPU and memory ascending.
Hosts with unknown specs SHALL follow known specs, and host ID SHALL break
remaining ties. The auto-mode empty-host fallback SHALL use the same order.

#### Scenario: A dedicated placement chooses the smallest declared host

- **WHEN** ready empty hosts with 4-core and 16-core specs are eligible
- **THEN** the 4-core host is selected and the 16-core host is the first
  alternate

An empty host that passes the state, architecture and occupancy gates and whose
effective capacity (declared or probe-derived spec, times overcommit, minus any
headroom limit and safety haircut) cannot hold the request's floor SHALL be
ineligible for a dedicated placement with reason `NoCapacity`, because its
reservation is guarded by those same ceilings. A host with no capacity spec
remains eligible. A provisioned host for a dedicated request SHALL be reserved
with dedicated tenancy, so a later packed request cannot share it.

#### Scenario: A declared host too small for the floor is skipped

- **WHEN** overcommit is 100%, the only empty host declares 4 cores, the
  request's floor is 6 cores, and an enabled, available autoscale template lane
  with 8 cores is open
- **THEN** the host is ineligible with reason `NoCapacity` and the broker
  provisions from the template lane instead of choosing the host

### Requirement: Autoscale creates Managed hosts through ordered template lanes with fail-back

thegn SHALL, when no eligible host exists and autoscale is enabled and
under its ceilings, provision a new Managed host from the first viable entry
of the ordered template list; a create failure SHALL cool that lane down and
subsequent requests SHALL try the next lane, with the cooled lane
automatically eligible again when its cooldown expires. Budget/count ceilings
(`max_hosts`, per-template `max`) MUST be enforced at decision time.
The controller-wide `max_hosts` ceiling MUST also be enforced by a durable
admission that counts registered Managed hosts and unresolved fixed-cost meter
rows in one serialized operation before any provider create request. Metering
MUST begin with that admission and remain live across restart or ambiguous
create/destroy outcomes until remote deletion is confirmed.
The controller ceiling MUST compose with the provider's independent
per-account create ceiling; configuring `max_hosts` MUST NOT replace or weaken
the provider ceiling. An explicit provider refusal before submission retires
the controller admission, while an ambiguous create result retains it.

Config validation SHALL warn about a template lane that can never create a
host: a provider that is not a sizable VPS kind, a `size` that is not a valid
plan slug, or a `cpu` or `memory` that does not parse. It SHALL warn when an
entry omits `size` or sets it to `"auto"`: the provider's default plan is
created, the declared `cpu`/`memory` is still used for capacity accounting,
and no concrete `provider:size` price entry can match. It SHALL also warn when
two entries share a provider and size, because a lane is keyed by provider and
size alone and the two entries then share one host count and one create-failure
cooldown.

#### Scenario: Inert template lane is reported by config validation

- **WHEN** a `[[placement.autoscale.managed]]` entry has an invalid `size`
  slug, has an unparseable `cpu` or `memory`, names a provider that is not a
  sizable VPS kind, or repeats an earlier entry's provider and size
- **THEN** config validation reports a warning naming
  `placement.autoscale.managed[<index>]`

#### Scenario: Default-size template lane is reported by config validation

- **WHEN** a `[[placement.autoscale.managed]]` entry omits `size` or sets it
  to `"auto"`
- **THEN** config validation reports a warning naming
  `placement.autoscale.managed[<index>].size` that the provider's default plan
  is created and capacity/price accounting expects an explicit plan

#### Scenario: Lane failure fails over and fails back

- **WHEN** the first template lane's create call fails
- **THEN** the lane is cooled down, the next request provisions from the
  second lane, and after the cooldown expires the first lane is tried again

#### Scenario: Failed registration leaves no host definition behind

- **WHEN** a lane's create succeeds but recording the new host's capacity
  fails
- **THEN** the lane is cooled down, the host definition persisted for it is
  removed again, and when the orphan reaper later destroys the unregistered
  instance it also removes any host definition of that name, so no engine
  host pointing at a destroyed instance stays in the host catalog

### Requirement: Queued worktree hints follow observed capacity changes

thegn SHALL hint a queued worktree to retry only after this process observes
an actual capacity change since that worktree was queued, such as releasing a
live tenancy, clearing an existing lane failure marker, or scaling down a
managed host. Missing or already released tenancies and absent markers SHALL
not produce a retry hint. A queued worktree SHALL be removed from the retry
queue after successful placement or deletion.

#### Scenario: Unchanged capacity does not prompt a retry

- **WHEN** a worktree is queued and a release finds no live tenancy or a lane
  clear finds no marker
- **THEN** no retry hint is emitted for that worktree

#### Scenario: An observed capacity change prompts queued worktrees once

- **WHEN** a live tenancy is released or an existing lane marker is cleared
  after worktrees were queued
- **THEN** those queued worktrees receive a retry hint once, while worktrees
  that already placed successfully or were deleted receive none

### Requirement: Unreadable scale-down state is reported

When the database cannot be opened or host capacity cannot be read during a
scale-down tick, thegn SHALL emit a rate-limited warning containing the error
and report that idle engine hosts remain running and billing.

#### Scenario: Scale-down state cannot be read

- **WHEN** opening the database or reading host capacity fails during a
  scale-down tick
- **THEN** a warning includes the failure and says idle engine hosts keep
  running and billing, with repeated warnings suppressed during the quiet
  interval

#### Scenario: Admission survives interruption

- **WHEN** a process is cancelled or restarted after managed-host admission
  and before its create outcome is known
- **THEN** the fixed-cost meter remains counted against `max_hosts` until
  confirmed cleanup stops it

### Requirement: Only Managed hosts are ever destroyed

thegn MUST NOT destroy or scale down a host it did not create: scale-down
decisions SHALL be structurally restricted to Managed hosts, and an
Independent host has no destroy capability by construction.

#### Scenario: Idle independent host survives scale-down

- **WHEN** scale-down evaluates a pool containing an idle Independent host
  and an idle Managed host past the idle threshold
- **THEN** only the Managed host is destroyed

### Requirement: Autoscale revalidates managed host ownership before destroy

thegn SHALL compare the current capacity ownership row with the row used to
plan scale-down immediately before invoking the provider destroy operation. A
missing, unreadable, or changed row MUST cancel that planned destroy and keep
the host running for a later pass.
The plan SHALL also bind the provider account and exact immutable resource
generation. Immediately before mutation, the provider broker SHALL revalidate
that identity and that the host remains drained; capacity, host and meter
retirement SHALL be conditional on the same generation. Cost and capacity
diagnostics SHALL show the credential-free owner, canonical account,
generation and whether ownership is owned, legacy or quarantined.

#### Scenario: A replaced capacity row cancels stale scale-down

- **WHEN** the capacity row for a planned victim changes or disappears before
  the provider mutation
- **THEN** autoscale reports that the host was kept and does not invoke
  destroy

### Requirement: The engine is inert when disabled and bypassed by pins

thegn SHALL keep every existing spawn path byte-identical while
`[placement] enabled = false` (the default), and SHALL bypass the broker for
an env explicitly pinned to a host (`[env.<n>] host = "..."`) while still
recording the pinned tenancy so capacity accounting stays truthful.

#### Scenario: Disabled engine changes nothing

- **WHEN** a worktree materializes with placement disabled
- **THEN** binding resolution, provisioning, and spawn behave exactly as
  before the engine existed and no tenancy rows are written

#### Scenario: Pinned env bypasses scheduling but is accounted

- **WHEN** the engine is enabled and an env pins `host = "gpu-box"`
- **THEN** the sandbox lands on `gpu-box` without consulting the broker and a
  `pinned` tenancy row records its resource floor there

### Requirement: Explicit local environments bypass host placement

When placement is enabled, the broker SHALL apply only when no named
environment configuration is resolved. An environment configured with
`placement = "local"` and no explicit `host` pin SHALL stay on the local host
and SHALL NOT acquire a broker placement or tenancy. A host with a persisted
failure at the `Connect` step, or a transport failure discovered during
candidate selection, SHALL be ineligible for new broker placements, including
when the persisted failure is marked retryable. Querying a failed host SHALL
not mutate tenancy accounting. A failed-host reservation may be released
before replacement only when the observed reservation is still current; an
active tenancy SHALL remain accounted until teardown or migration is
confirmed.

#### Scenario: Explicit local environment stays local

- **WHEN** an enabled placement engine opens a workspace resolved to an
  environment configured with `placement = "local"` and no explicit `host`
  pin
- **THEN** the environment bypasses the broker and runs locally

#### Scenario: Failed host connection is excluded

- **WHEN** a host has a persisted retryable failure at the `Connect` step
- **THEN** the broker does not choose that host, including for a worktree with
  a live tenancy there, and may choose another eligible host

#### Scenario: Selection transport failure excludes a host

- **WHEN** candidate selection fails to establish its SSH transport and no
  failure checkpoint exists yet
- **THEN** the host is ineligible for packed and dedicated placements

#### Scenario: Failed host query preserves active accounting

- **WHEN** a read-only placement query finds an active tenancy on a host with
  a failed connection
- **THEN** the query leaves the tenancy active and does not choose a replacement

### Requirement: Every host's resources are visible in one place — declared, reserved, and measured

thegn SHALL maintain a per-host resource view covering ALL hosts — managed
and independent alike — with three layers: the declared spec (authoritative
for managed hosts), the reserved totals (Σ of live tenants' floors from the
tenancy ledger), and the latest measured sample (observational load from a
lightweight probe over the host's existing control channel). The view MUST be
renderable (`thegn placement list`, the Hosts panel) and MUST be the same
data the broker snapshots for assignment — display and scheduling never
diverge. Measured samples SHALL refresh lazily with a TTL at decision/render
time, never via idle polling (the 0%-idle invariant).

#### Scenario: placement list shows all three layers for every host

- **WHEN** the user runs `thegn placement list` with a managed VPS and a
  pinned ssh host registered
- **THEN** each row shows the declared spec (or "unknown"), reserved
  cpu/mem + tenant count, and the last measured load with its age

#### Scenario: Measured load never overrides a managed spec for assignment

- **WHEN** a managed host's measured sample momentarily exceeds its reserved
  totals
- **THEN** the fits decision still evaluates against declared floors and the
  spec ceiling (measured is display + ranking hints only)

### Requirement: Selected worktrees expose read-only placement evidence

thegn SHALL expose the typed broker's dry-run plan and the newest recorded
decision trace for the selected worktree from the Hosts or Fleet UI entry and
the searchable command palette. The detail MUST show the exact worktree,
chosen placement, and candidate eligibility or exclusion reasons; planning,
recorded history, and unavailable data MUST be visually distinct. A result
whose worktree no longer matches the selected detail MUST be ignored.

#### Scenario: Disabled engine and empty history are explicit

- **WHEN** the selected worktree has placement disabled or no recorded decision
- **THEN** the detail labels the unavailable state instead of presenting it as
  a fresh plan or an inferred decision

#### Scenario: A late result cannot cross worktree selection

- **WHEN** a plan for worktree A arrives after the user selected worktree B
- **THEN** the UI keeps B's detail and discards A's result

#### Scenario: An unresolvable host pin is an error, not an empty plan

- **WHEN** the worktree's environment pins `host = "x"` and that pin resolves
  to no host binding (no usable `[host.x]` and no inline placement to fall
  back to)
- **THEN** `thegn placement plan` and the placement plan detail report an
  error naming the environment and the pinned host instead of a `pinned`
  decision with an empty chosen host

### Requirement: Warm-pool spares occupy capacity for their whole life

thegn SHALL reserve tenancy for a pool spare when it is minted, rebind the
same reservation to the claiming worktree at claim time, and release it only
at destroy — a spare MUST never be invisible to the capacity index and MUST
never be double-counted across the claim transition.

#### Scenario: Claim transition keeps one reservation

- **WHEN** a ready spare is claimed by a new worktree
- **THEN** the host's reserved totals are unchanged by the claim (the row is
  rebound, not re-added)

#### Scenario: Destroy retains ownership until absence and cleanup commit

- **WHEN** a pool spare is selected for destruction
- **THEN** its ledger row and tenancy remain until the authenticated provider
  confirms the resource is absent and the matching ledger generation and
  tenancy release commit together
- **AND** a failed destroy or a replaced ledger generation leaves the newer
  ownership record untouched for retry

### Requirement: Fleet inventory defaults to actionable rows

`thegn fleet list` SHALL use the same Sprites usage pricing source as
`thegn fleet cost` when estimating Sprites burn. `thegn env status` SHALL
price a Sprites sandbox from its per-sprite usage when no explicit price
override exists. By default, `fleet list` SHALL hide down records and report
their count; `fleet list --all` SHALL show them.
Human fleet tables MUST neutralize terminal controls and bidi or invisible
formatting characters in provider-controlled labels before measuring or
clipping cells. Sprites cost output SHALL label a configured, valid
`[placement.price]` rate as priced even while recent usage is pending and the
per-sprite USD value is unavailable.

### Requirement: Metered provider usage gates capped creates

Before reserving local capacity or sending a create request, Sprites and
Vercel create admission SHALL include their available metered usage when
checking a configured `[placement.fleet_budget.<provider>] max_hourly` ceiling.
An unavailable, incomplete, or explicitly unreported usage result SHALL remain
unknown and SHALL refuse a new create while that ceiling is enabled; it SHALL
NOT be treated as zero spend. The refusal SHALL name the configured ceiling.

#### Scenario: Reported usage over the ceiling blocks a new environment

- **WHEN** provider usage is reported above its configured `max_hourly` and
  local instance capacity remains
- **THEN** create is refused before a ledger intent or provider request is
  made, and the error names the ceiling

#### Scenario: Unreported usage remains unknown

- **WHEN** the provider returns an explicitly unreported usage fixture while
  a usage ceiling is configured
- **THEN** admission refuses because usage cannot be verified rather than
  admitting the create as zero spend

#### Scenario: Warm Sprites sandbox has a usage-based cost

- **WHEN** `env status` reads a Sprites sandbox whose usage API reports usage
- **THEN** it reports the cost using the published Sprites CPU and memory
  rates, matching the pricing source used by the fleet cost report

#### Scenario: Adopted sprite's lifetime counts from adoption in env status

- **WHEN** `env status` reads a Sprites sandbox whose ledger record under this
  host's scope is newer than its API `created_at` (an adopted sprite)
- **THEN** the time left before `max_lifetime_secs` counts from the later of
  the two, as `env reap` and the lifetime reaper age it

#### Scenario: Partial Sprites usage window is a lower bound

- **WHEN** the Sprites usage API marks any of the account usage windows
  (today, month to date, recent) as `partial`, or a day, month-to-date or
  recent usage read fails
- **THEN** the account-usage spend is still priced from the available
  readings (a failed read contributes zero) and is marked partial, so the
  masthead `fleet` widget prefixes its burn with `≥`, its popup shows a
  "sprites usage: partial window: lower bound" total, `thegn fleet cost`
  appends "partial usage window (lower bound)" to its sprites line, and the
  JSON report sets `cost.sprites.partial` to `true`; the widget rounds a
  partial hourly lower bound down to cents and keeps a zero-valued partial or
  failed reading visible, even when the fleet has no rows

#### Scenario: Fleet list hides down records by default

- **WHEN** the fleet contains down records and the user runs `fleet list`
- **THEN** the rows are omitted and one line reports how many are hidden

#### Scenario: Fleet list shows all down records on request

- **WHEN** the user runs `fleet list --all`
- **THEN** the down records appear in the list

#### Scenario: The Fleet popup accounts for missing rows beyond its table cap

- **WHEN** the Fleet popup has more missing recorded environments than fit in
  its visible table
- **THEN** it shows the capped rows and a `+N more` line for every omitted row

### Requirement: Sprites fleet budgets use complete recent account usage

thegn SHALL include Sprites account usage in the fleet cost report and the
`[placement.fleet_budget.sprites]` provisioning gate when no usable
`[placement.price]` override prices the Sprites rows. The report SHALL show
today and month-to-date usage totals and derive its hourly estimate from the
recent usage window. A failed day, month-to-date or recent reporting read SHALL
contribute zero and mark the report partial so it is shown as a lower bound.
Provisioning SHALL compare only that recent-window burn
with `max_hourly`; the recent window MUST be complete before admitting a new
sprite. Failures in the day or month-to-date reporting reads MUST NOT prevent
admission when the recent window and fleet inventory are complete. A usable
configured Sprites price takes precedence over usage pricing and does not
require a usage read for admission. Existing listed sprites MUST remain
reusable without a usage read or budget refusal.

#### Scenario: Recent Sprites usage reaches the provisioning cap

- **WHEN** complete recent account usage puts the estimated Sprites burn at or
  above `max_hourly`
- **THEN** provisioning refuses a new sprite

#### Scenario: Reporting windows fail while recent usage is complete

- **WHEN** the day or month-to-date usage read fails but the recent usage
  window and fleet inventory are complete
- **THEN** the report retains available usage totals (the failed window
  contributes zero) and marks the spend partial, so even a zero-valued failed
  reading shows the lower-bound marker, and provisioning evaluates the
  complete recent-window estimate

#### Scenario: Recent Sprites usage is incomplete

- **WHEN** the usage API marks the recent window partial or the recent usage
  read fails
- **THEN** the report does not use that window as a complete hourly estimate
  (a failed read contributes zero and marks the spend partial) and
  provisioning refuses a new sprite

#### Scenario: Configured Sprites price and existing sprite

- **WHEN** a usable `[placement.price] sprites` rate is configured, or the
  requested sprite is already listed
- **THEN** provisioning does not read account usage and does not refuse based
  on usage-derived burn

#### Scenario: Two envs alias one Sprites account

- **WHEN** two Sprites envs resolve different secret references to the same
  token at the same API authority
- **THEN** the account usage contributes once to the fleet estimate

### Requirement: Vercel fleet cost follows compute billing states

Fleet cost SHALL report zero current hourly compute burn for Vercel sessions
in `failed` or `aborted`, and those sessions SHALL NOT prevent admission under
`[placement.fleet_budget.vercel].max_hourly` on their own. A Vercel session in
`stopping` SHALL continue to count as hourly compute burn and SHALL count
toward that admission limit, matching Vercel's billing policy.

#### Scenario: Ended Vercel sessions do not block fleet admission

- **WHEN** the fleet has only priced Vercel sessions in `failed` or `aborted`
  and the fleet budget is otherwise available
- **THEN** those rows contribute zero current compute burn and do not block a
  new sandbox under `max_hourly`

#### Scenario: Stopping Vercel sessions count toward fleet admission

- **WHEN** priced Vercel sessions in `stopping` bring hourly burn to the
  configured `max_hourly`
- **THEN** a new sandbox is refused by the fleet budget

### Requirement: machine0 fleet cost follows compute billing states

Fleet cost SHALL report zero current hourly compute burn for machine0 VMs in
`paused`, `suspend`, or `errored`, and those VMs SHALL NOT count as running or
prevent admission under `[placement.fleet_budget.machine0].max_hourly` on their
own. A machine0 VM in the transitional `stopping` or `suspending` state SHALL
continue to count as hourly compute burn and SHALL count toward that admission
limit, matching machine0's billing and start state machine.

#### Scenario: Paused, suspended, and errored machine0 VMs do not block fleet admission

- **WHEN** the fleet has only priced machine0 VMs in `paused`, `suspend`, or
  `errored` and the fleet budget is otherwise available
- **THEN** those rows contribute zero current compute burn and do not block a
  new sandbox under `max_hourly`

#### Scenario: Stopping and suspending machine0 VMs count toward fleet admission

- **WHEN** priced machine0 VMs in `stopping` or `suspending` bring hourly burn
  to the configured `max_hourly`
- **THEN** a new sandbox is refused by the fleet budget

### Requirement: Partial fleet reads do not imply an idle fleet

The fleet badge SHALL keep its active polling cadence after a read that reports
unreadable environments. Only a complete read with no running rows MAY use the
long idle cadence.

#### Scenario: A provider read fails while the fleet may still be running

- **WHEN** the fleet snapshot contains unreadable environments and no rows
- **THEN** the next fleet poll remains on the active cadence

### Requirement: Independent hosts join the pool with probed capacity behind a conservative haircut

thegn SHALL admit user-owned (`[host.*]` ssh/iroh/local) machines to the
packing pool only with a capacity source: the declared `capacity` and/or a
headroom probe over the host's existing control channel. For these hosts the
effective packing ceiling MUST compound the uncertainty conservatively —
`min(declared, probed) × overcommit × safety` — and packing MUST additionally
require live available memory above the requested floor. A failed probe makes
the host pack-ineligible for that decision (dedicated placement MAY still
proceed on a Ready host).

#### Scenario: Declared size is capped by the probed reality

- **WHEN** an independent host declares `capacity = { cpu = "16", memory = "64g" }`
  but the probe reports 8 cores / 32 GiB total
- **THEN** the packing ceiling derives from the probed 8 / 32 (times
  overcommit and the safety factor), not the declaration

#### Scenario: Probe failure fails closed for packing only

- **WHEN** a candidate independent host's headroom probe errors during a
  placement decision
- **THEN** the host is ineligible for packing that round while remaining
  eligible for a dedicated placement if Ready

#### Scenario: Out-of-range probe counts cannot wrap

- **WHEN** a headroom probe reports `NPROC` above the supported `u32` range
- **THEN** the probe is rejected as invalid rather than interpreted as a
  smaller CPU count
- **WHEN** `LOAD1_MILLI` or `CONTAINERS` exceeds the supported `u32` range
- **THEN** that count saturates at `u32::MAX` rather than wrapping

### Requirement: Trust classes gate co-tenancy, with independent hosts one notch down unless attested

thegn SHALL rank co-tenancy boundaries on one ladder (host shell <
container < rootless container < guest kernel), derive a host's class from
what the probe actually found, and require sealed-profile sandboxes to pack
only at rootless-container strength or above. An independent host's effective
class MUST default one notch below the derived class — a probe proves
presence, never enforcement — and MUST be restorable only by the explicit
per-host attestation `trust_egress_enforced = true`, which is taken on faith
and never verified.

#### Scenario: Same probe result, different effective trust

- **WHEN** a managed host and an unattested independent host both probe
  rootless podman
- **THEN** the managed host packs sealed-class sandboxes and the independent
  host does not, until its owner attests

#### Scenario: Attestation restores parity

- **WHEN** the owner sets `trust_egress_enforced = true` on that independent
  host
- **THEN** its effective class equals the derived class and sealed-class
  packing becomes eligible

### Requirement: De-registration drains — it never kills or cleans another machine silently

thegn SHALL move a de-registered host to a durable `draining` state that
excludes it from every placement lane while existing sandboxes run to
completion, finalizing (forgetting state + inventory) only at zero live
tenants. Forced removal SHALL stop only thegn-labelled containers, only on
explicit request, and on-host artifacts MUST only ever be offered for cleanup,
never removed implicitly.

#### Scenario: Drain with live tenants parks the host

- **WHEN** `thegn host drain gpu-box` runs while two sandboxes live there
- **THEN** the host disappears from placement candidates immediately, both
  sandboxes keep running, and the host finalizes only after both release

#### Scenario: Draining survives restarts

- **WHEN** thegn restarts while a host is draining
- **THEN** the host resumes in `draining` (never re-provisions) and stays out
  of the pool

### Requirement: The measured resource layer covers every host without idle polling

thegn SHALL refresh a host's measured sample lazily — at placement decision
or explicit view time, guarded by a TTL — over the host's existing control
channel, persist it, and render it in the per-host resource view alongside the
declared and reserved layers. The idle event loop MUST NOT probe hosts.

#### Scenario: Stale sample refreshes at decision time

- **WHEN** a placement decision considers a host whose sample is older than
  the TTL
- **THEN** one headroom exec refreshes it before eligibility is evaluated,
  and an idle thegn issues no probes at all

### Requirement: Spillover is the last paid lane, ordered and health-tracked

thegn SHALL burst to an external sandbox vendor only after the owned pool
and autoscale lanes are exhausted, walking the ordered `spillover_envs` list
(provider-placement envs riding the existing provider pipeline; the list is
global/profile config only — a repo overlay structurally cannot name
spillover targets). Provider health SHALL mirror the proxy's exhaustion
pattern: a payment failure parks the provider until the ledger clears it
(markers survive restarts), a quota rejection cools it down, a create
failure cools down with capped escalation — and every marker fails back
automatically on expiry, in original preference order. A spilled worktree is
sticky: fail-back affects new placements only.
When a provider error includes both a process exit status and an HTTP status,
health classification SHALL ignore three-digit values in the process exit
code range (100–255) and use the provider response status; an explicit HTTP
status supplied by the caller remains authoritative.

#### Scenario: Budget-dead provider is skipped, then fails back

- **WHEN** the sprites spillover env fails a create with a payment error and
  a daytona env is next in order
- **THEN** the next spill lands on daytona, subsequent spawns skip sprites
  even after a restart, and sprites is retried only once its marker/ledger
  clears

#### Scenario: Quota cooling gates creates, not spare starts

- **WHEN** a spillover provider is quota-cooled while holding a ready pool
  spare
- **THEN** the spare remains claimable (a start, not a create) while new
  creates on that provider wait out the cooldown

#### Scenario: Process exit status does not hide a quota response

- **WHEN** a provider error reports process exit status 127 before HTTP status
  429 and the caller has no separate HTTP status
- **THEN** the provider is marked quota-cooled rather than create-failed

### Requirement: Compute spend is capped by its own ledger with fixed and metered categories

thegn SHALL track placement cost in a compute ledger separate from the
LLM proxy's but identical in shape (scope → zone → global caps, monthly
window, kill-switch): managed hosts accrue fixed hourly cost from create to
destroy via idempotent watermark accrual (vendor-metered spillover accrual is
recorded future work pending provider usage APIs). Budget verdicts MUST gate only the lanes that add
spend — a cap breach refuses or defers paid creates while packed placement
onto already-paid hosts keeps serving.

The `placement budget --set-limit` CLI SHALL accept only finite, non-negative
USD amounts. An explicitly supplied zero clears the cap; a nonzero amount that
underflows to zero is rejected. The CLI SHALL reject simultaneous `--kill` and
`--unkill` flags so one invocation cannot both enable and release the
kill-switch.

A zone's `budget.limit_compute_cost` is optional. When present, it MUST be a
finite, non-negative amount in USD; zero means uncapped. Config validation and
checked host config admission MUST reject negative or non-finite values and
name `zone.<name>.budget.limit_compute_cost` in the diagnostic.

The global `[placement] max_monthly_spend` MUST be a finite, non-negative USD
amount; an explicit zero means uncapped. Every `[placement.price]` rate MUST be
a finite, non-negative USD/h amount. Config validation and checked host config
admission MUST reject a negative or non-finite global cap or price rate, naming
`placement.max_monthly_spend` or the quoted `placement.price."<key>"` path in
the diagnostic. Invalid input is refused, distinct from an explicit zero cap
that deliberately clears the configured cap. This refusal is necessary because
an invalid cap reads as uncapped and an invalid rate can meter a paid host at
zero.
The background placement sync and `placement budget` CLI MUST apply the same
config reconciliation: positive global and zone caps are written, while an
explicitly zero global cap, configured zones without a positive cap, and capped
zones removed from config are cleared. Config is authoritative for `global`
and `zone:` scopes at each sync. A CLI `--set-limit` write can override those
scopes until the next config sync, when the configured cap is restored.
Provider and worktree ledger scopes are not changed by config reconciliation.

#### Scenario: Config sync clears removed compute caps

- **WHEN** the global cap is explicitly zero, a configured zone loses its
  cap, or a capped zone is removed from config
- **THEN** the next background placement sync or budget CLI sync clears the
  corresponding ledger cap while preserving spend, reset time, and
  kill-switch state

#### Scenario: Config takes precedence after a CLI cap override

- **WHEN** `placement budget --set-limit` changes the global or a zone cap
- **THEN** that value remains effective until the next config sync, which
  restores the configured cap (or clears it when the config has no positive
  cap)

#### Scenario: Cap breach stops paid lanes, not packing

- **WHEN** the monthly compute cap is reached mid-period
- **THEN** autoscale and spillover creates are refused (or queued per
  `on_exhaustion`) while new sandboxes still pack onto existing hosts

#### Scenario: An unreadable ledger fails closed

- **WHEN** reading a compute budget row errors (database busy past its
  timeout, missing or corrupt table)
- **THEN** paid creates are refused (or queued per `on_exhaustion`) exactly as
  on a cap breach, never allowed as if no budget existed, and the operator sees
  the failing scope and underlying database error in the refusal or queue
  diagnostic

#### Scenario: Accrual is idempotent across gaps

- **WHEN** thegn is closed for a week while a managed host lives
- **THEN** the next accrual tick adds exactly the gap's cost, once

#### Scenario: Budget CLI refuses a scope nothing charges

- **WHEN** `thegn placement budget --scope zone:typo --set-limit 10` (or
  `--kill`/`--unkill`) names a scope that is not `global`, a configured zone,
  or a configured provider
- **THEN** the command fails without writing a cap, unless `--force` is given

#### Scenario: Invalid zone compute caps are refused during config admission

- **WHEN** a zone's `budget.limit_compute_cost` is negative, NaN, or infinite
- **THEN** config validation and checked host config admission reject it with
  `zone.<name>.budget.limit_compute_cost` in the diagnostic

#### Scenario: Invalid global spend caps and price rates are refused during config admission

- **WHEN** `[placement] max_monthly_spend` is negative, NaN, or infinite, or a
  `[placement.price]` rate is negative, NaN, or infinite
- **THEN** config validation and checked host config admission reject the value
  naming `placement.max_monthly_spend` or the quoted
  `placement.price."<key>"` path, while a finite positive or explicit zero
  value is accepted

#### Scenario: Relative placement target resolves to its Git worktree root

- **WHEN** `placement plan` or `placement explain` receives an explicit relative
  `--worktree` from a subdirectory inside a local Git worktree
- **THEN** it uses the owning worktree root for environment pins and decision
  traces, while an explicit remote path remains unchanged

#### Scenario: First charge starts a monthly window

- **WHEN** a scope has a cap but no spend window and its first charge arrives
- **THEN** the charge is retained and the window resets one month after that charge

#### Scenario: Expired cap allows a fresh paid placement before another charge

- **WHEN** a scope's monthly reset has elapsed while its stored spend is over
  the cap and no live meter can add another charge
- **THEN** paid placement is eligible, and the budget display reports zero spend
  for the new window while retaining the prior total until the next charge

#### Scenario: Legacy spend without a reset is recovered on upgrade

- **WHEN** an upgraded installation has spend but `reset_ms = 0`
- **THEN** the first paid-lane check or budget display assigns a reset one
  month from recovery, preserves the stored spend and kill-switch, and keeps
  an over-cap scope ineligible until that reset

#### Scenario: Budget changes reject ambiguous or invalid values

- **WHEN** an operator sets a negative, non-finite, or underflowing nonzero cap,
  or supplies both `--kill` and `--unkill`
- **THEN** the CLI rejects the invocation without clearing the cap or changing
  the kill-switch

### Requirement: Presets set preferences, never constraints

thegn SHALL expand a named placement preset into only omitted preference keys
— an explicitly-set key always wins, including when set to its built-in
default. A preset MUST be structurally unable to touch constraint keys; every
expansion still flows through the zone floor and mode clamp.

#### Scenario: Explicit key beats the preset

- **WHEN** config sets `preset = "cost_optimized"` and
  `pack_strategy = "spread"`
- **THEN** the effective strategy is spread, with the preset supplying the
  remaining preferences (packed mode, queue on exhaustion)

### Requirement: Unknown mode floors are refused or fail closed

thegn SHALL reject an unknown placement-mode constraint floor
(`[placement] strictest_allowed_mode`, `[zone.<name>] placement_floor`) at
configuration admission, before normal deserialization. Tolerant internal loads
that bypass admission SHALL warn and map the unknown value to `dedicated`, the
strictest class. They MUST NOT map it to `auto`, which means "no floor".

#### Scenario: Production admission refuses a typo in the floor

- **WHEN** admitted config sets `strictest_allowed_mode = "dedicate"`
- **THEN** config admission refuses the value before placement can run

#### Scenario: A tolerant load fails closed on an unknown floor

- **WHEN** a tolerant deserialization sets `strictest_allowed_mode = "dedicate"`
- **THEN** it warns and maps the floor to `dedicated`, so a packed request is
  clamped to the strictest class

#### Scenario: Explicit built-in default beats the preset

- **WHEN** config sets `preset = "isolated"` and `mode = "auto"`
- **THEN** the effective mode is auto, while the preset supplies spread packing
  and error on exhaustion

### Requirement: An ssh host with systemd lingering off is flagged once

thegn SHALL, on the first successful connect to an ssh placement in a
process, probe `loginctl show-user` for the `Linger` property and, when it
is off, show a one-time notice naming the fix command
`sudo loginctl enable-linger $USER`. A non-systemd host, a failed probe, or
a probe past its short deadline SHALL show nothing and SHALL NOT fail or
block the connect.

#### Scenario: Linger off is named once

- **WHEN** an ssh host reports `Linger=no` and is connected twice
- **THEN** exactly one notice naming `sudo loginctl enable-linger $USER`
  is shown, and both connects succeed

#### Scenario: Unknown linger is silent

- **WHEN** the host has no `loginctl`, or the probe fails or times out
- **THEN** no notice is shown and the connect still succeeds

### Requirement: Repo overlays cannot touch fleet placement policy

thegn SHALL keep every `[placement]` key out of the repo overlay schema
entirely (the `[host.*]` structural-exclusion precedent): a checked-in
`.thegn.*` file cannot set overcommit, spend caps, autoscale lanes,
prices, or spillover targets, because the overlay simply has no such table —
packing economics for shared hosts are never authorable from the
least-trusted layer.

#### Scenario: Hostile repo overlay cannot reach placement config

- **WHEN** a cloned repo's `.thegn.toml` smuggles a `[placement]` table
  with `overcommit = 16.0` and its own spillover list
- **THEN** none of it reaches the resolved config (the overlay schema has no
  placement table) and the worktree still opens

### Requirement: Pinned SSH job runners enforce builder resource floors

When an SSH placement is selected for a pinned build or test job, thegn SHALL
stage and verify the pinned source commit on the configured builder. After the
job is admitted to the builder queue and before launching its recipe, thegn
SHALL check each enabled `[env.<name>.builder]` resource floor. A floor that is
below its minimum, or whose measurement cannot be read, MUST refuse the recipe.
The free-disk floor SHALL default to 10 GiB, including when the environment has
no `builder` table, and an explicit `0` SHALL disable it. A free-disk refusal
SHALL name the next step.
The job receipt SHALL report the recipe's observed exit status.
Before sending the launch request, the SSH runner SHALL persist the attempt ID,
runner and builder binding, recipe, pinned source digest, and remote job ID.
When launch, poll, or stop acknowledgement is lost, the receipt SHALL carry
that attempt ID and the attempt SHALL remain pending with its remote status
files retained. The runner SHALL finalize a known exit, cancellation, timeout,
or refusal durably before retryable cleanup.
While terminal proof is unavailable, the attempt SHALL remain pending and its
remote status files SHALL be retained for recovery.

#### Scenario: Builder is below or cannot report an enabled floor

- **WHEN** an admitted SSH job's builder reports a resource value below its
  configured floor, or omits that measurement
- **THEN** thegn refuses to launch the recipe and reports the refusal

#### Scenario: Unconfigured builder is low on disk

- **WHEN** an environment sets no disk floor and its builder reports less than
  10 GiB free
- **THEN** thegn refuses to launch the recipe, and the refusal says to free
  space on the builder or lower `min_free_disk_mib`

#### Scenario: Disk floor is disabled

- **WHEN** `min_free_disk_mib = 0` is set and the builder is low on disk
- **THEN** the disk floor does not refuse the recipe

#### Scenario: Pinned source changes before dispatch

- **WHEN** the local worktree no longer matches the submitted source digest
- **THEN** thegn refuses before contacting the SSH builder

#### Scenario: Recipe exits unsuccessfully

- **WHEN** the recipe exits with a nonzero status on the builder
- **THEN** the SSH job receipt includes that observed status

#### Scenario: Launch acknowledgement is lost

- **WHEN** the builder starts the recipe but the launch reply is lost
- **THEN** the receipt identifies the persisted attempt, which stays pending
  with its original remote job ID and status files available for recovery
- **AND** because SSH jobs do not reattach, the runner stops the recipe and
  releases the queue slot only when that stop is confirmed

#### Scenario: Stop acknowledgement is lost

- **WHEN** cancellation or the deadline stops a recipe but the stop reply is
  lost
- **THEN** the runner reports a terminal outcome only after polling or another
  acknowledgement proves the process has exited; otherwise the attempt stays
  pending and its remote status files remain available

#### Scenario: Known exit is recorded before cleanup

- **WHEN** the runner observes the recipe's exit status
- **THEN** it persists that status before cleanup, and retrying cleanup is safe

### Requirement: A Mac builder stays awake while an SSH job runs

When the builder provides `caffeinate`, the SSH runner SHALL hold an idle-sleep
assertion tied to the job's process from before the checkout until that process
exits. A builder without `caffeinate` SHALL run the job unchanged. The doctor
probe SHALL warn when a builder's active power settings enable system sleep, and
that warning SHALL NOT mark the builder unhealthy.

#### Scenario: A job runs on a Mac builder

- **WHEN** a launched job runs on a builder that has `caffeinate`
- **THEN** `caffeinate -i -w` runs with the job's pid and ends when the job ends

#### Scenario: Doctor probes a Mac with system sleep enabled

- **WHEN** `pmset -g` on the builder reports a nonzero system sleep timer and
  sleep is not disabled system-wide
- **THEN** the builder's doctor line warns that system sleep is enabled

### Requirement: SSH job state is private and an unconfirmed job retains capacity

SSH selected jobs SHALL use the effective host binding, with a defined named
host taking precedence over inline SSH settings. The local staged Git repository
and remote job state SHALL be owner-only. A reused checkout SHALL remove nested
untracked Git repositories while preserving timestamps for unchanged tracked
files. Thegn SHALL release an admitted queue slot only after the recipe exits or
the remote process group is confirmed stopped. Queue admission MUST NOT expire a
stale entry whose job is marked running and has a live process. SSH recipes inherit the builder's
login environment and home, and SSH jobs do not reattach after thegn restarts.
When the builder's `ps` reports session IDs, stop confirmation SHALL match both
the process group and session; when session IDs are unavailable, it SHALL match
the process group alone.

#### Scenario: A named SSH host conflicts with inline settings

- **WHEN** an SSH placement names a usable `[host.<name>]` whose target differs
  from the inline SSH target
- **THEN** dispatch and `job route` use the named host's target and jump host

#### Scenario: The builder wakes while a job is running

- **WHEN** a running job's queue entry is stale because the builder slept, and
  another job asks for admission
- **THEN** the running job keeps its slot while its process is alive

#### Scenario: A launched process cannot be confirmed stopped

- **WHEN** thegn loses contact with a launched SSH job or its stop command fails
- **THEN** the runner retains the builder queue slot and reports an indeterminate
  result
