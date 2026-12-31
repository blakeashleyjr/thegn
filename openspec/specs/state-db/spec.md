# State Database

## Purpose

thegn persists session and UI state in a local SQLite database so a restart
can resurrect the exact working context. The DB is a cache and resurrection
layer over git (the source of truth), with a versioned schema that migrates
forward deterministically.

## Requirements

### Requirement: Sandbox backend hints are bounded advisory state

The owner-private state database SHALL store at most 64 advisory sandbox
backend hints, keyed by host identity, effective sandbox config fingerprint,
and runtime binary identity. Each hint SHALL contain only those identities,
the backend label, a successful-proof timestamp, and a positive generation;
it MUST NOT contain commands, environment values, or secrets. A hint SHALL
expire at seven days. Reads SHALL treat absent, malformed, identity-mismatched,
future-dated, and expired rows as cache misses. A cache miss SHALL be
refreshable with a compare-and-update that rejects a concurrent valid
replacement. Proposed writes SHALL contain a proof newer than the expiry
boundary and no later than the caller's current time. Generations SHALL remain
unique across eviction and reinsertion within the database, and writes SHALL
use an atomic generation compare-and-update so an out-of-order writer cannot
replace a newer proof. Database I/O for these records SHALL run off the host
event loop.

#### Scenario: A valid hint survives a restart

- **WHEN** a successful backend hint is written and the state database is
  reopened
- **THEN** the matching host, config, and binary identities read the hint
  until its expiry

#### Scenario: Changed identity, invalid data, or expiry

- **WHEN** the host, effective config, or runtime binary changes, or the stored
  row is malformed, future-dated, or older than seven days
- **THEN** the lookup returns a cache miss

#### Scenario: A stale writer races with a newer proof

- **WHEN** a writer compares against an earlier generation after a newer
  generation has been stored
- **THEN** its update is rejected and the newer proof remains stored

#### Scenario: Hint storage reaches its bound

- **WHEN** more than 64 distinct identity combinations are written
- **THEN** the database retains no more than 64 rows

### Requirement: Panicking writer jobs are reported and draining continues

The background DB writer SHALL contain panics from individual jobs, report a
failed best-effort job through the dropped-write count and a failed critical
job through the required-write loss count and notice, then reopen the
connection before continuing to drain later jobs. A critical write sent to a
disconnected writer SHALL restart the writer once and be retried before it is
counted lost. Replacing a disconnected writer SHALL carry the session's
accumulated dropped-write and required-write loss totals into the new writer
so earlier losses remain reported. A shutdown flush SHALL report these losses
even when the failed job has already left the queue.

#### Scenario: Critical write panics before committing

- **WHEN** a critical DB writer job panics before its write commits and later
  jobs remain queued
- **THEN** shutdown reports one required write lost and the writer continues
  draining the queued jobs and accepting later writes

#### Scenario: Critical write restarts a disconnected writer

- **WHEN** a critical write is sent to a disconnected writer after an earlier
  required write was already counted lost
- **THEN** the writer restarts, the retried write is saved, and a drained
  shutdown still reports the earlier required write lost

### Requirement: Single versioned SQLite store

Persistent state SHALL live in a single SQLite database at
`<state root>/thegn/thegn.db` in WAL mode with the schema version tracked
via SQLite `user_version`, and any schema change MUST bump `user_version` and
provide a forward migration. The state root SHALL be the instance-owned
`THEGN_STATE_DIR` when it is set to a non-empty path that is absolute under the
target platform's spelling rules, and otherwise `$XDG_STATE_HOME` (the platform
state home on Windows). An empty, relative or malformed `THEGN_STATE_DIR` MUST
be ignored. On Unix, an empty or relative `XDG_STATE_HOME` MUST be ignored in
favor of `$HOME/.local/state`. The crash directory, logs and daemon socket key
SHALL derive from the same state root, so a shell-exported `XDG_STATE_HOME`
cannot redirect a selected instance to another instance's state. Instance
selection SHALL bind `THEGN_STATE_DIR` for the dev instance and, on non-Windows
platforms, for the stable instance; a selected stable install on Windows keeps
its platform state location. The dev instance SHALL also bind `THEGN_CACHE_DIR`
and `THEGN_DATA_DIR` beneath its own root, and thegn's own cache and data
consumers SHALL prefer them over `XDG_CACHE_HOME` and `XDG_DATA_HOME`.

The state database, any live WAL/SHM sidecars, and the schema lease lock SHALL
be owner-private where the platform supports file permissions. A write open
SHALL restrict the database file before SQLite can create sidecars and SHALL
tighten any already-existing wider-mode sidecars. Opening or creating the
schema lease SHALL NOT follow a final-component symlink and SHALL refuse a
non-regular or foreign-owned target.

#### Scenario: Forward migration on open

- **WHEN** the host opens a DB whose `user_version` is older than the current
  schema
- **THEN** the migrations run in order to bring the schema up to date before use

#### Scenario: Instance-owned state root outranks the shell's XDG home

- **WHEN** `XDG_STATE_HOME` names one instance's state root and
  `THEGN_STATE_DIR` names another's
- **THEN** opening the database, the crash directory and the socket key use
  `THEGN_STATE_DIR`, only that root's database is opened or created, and the
  other root is left untouched

#### Scenario: Invalid Unix state home falls back

- **WHEN** `XDG_STATE_HOME` is empty or relative on a Unix host
- **THEN** the state database is opened at `$HOME/.local/state/thegn/thegn.db`

#### Scenario: Malformed legacy tab layout is preserved during migration

- **WHEN** a legacy `tab_layout` row cannot be decoded during the v6 migration
- **THEN** the migration warns, preserves the entire legacy table, and database
  initialization continues with a fresh layout

#### Scenario: Write open tightens a legacy wide-mode database

- **WHEN** a write open finds an existing database or WAL/SHM sidecar with
  wider permissions
- **THEN** the database file is restricted before SQLite can create sidecars
  and existing sidecars are tightened to owner-only

#### Scenario: Schema lease path is a symlink

- **WHEN** the schema lease path is a symbolic link
- **THEN** opening the lease is refused without modifying the link target

### Requirement: State database open failures are recoverable

When the state database cannot be opened or migrated because it is locked,
corrupt, read-only, or the filesystem is full, thegn SHALL return an actionable
error without panicking. A nonempty database with no readable schema version
SHALL NOT be treated as a fresh database. When the on-disk schema is newer than
the running build, refusal SHALL name the observed schema version and SHALL
preserve the database. Recovery guidance SHALL direct the operator to stop
competing thegn processes, correct filesystem access or free space, or restore a
verified pre-migration backup as appropriate.

Schema bootstrap SHALL validate the version read under the schema lease, reject
negative schema stamps, and check nonempty database integrity before writing.
Pre-migration backups SHALL be verified and owner-private before they receive
their published filename; a failed backup write SHALL leave no published
partial copy.

Ordinary opens of a current-schema database SHALL run the page integrity check
(`quick_check`) at most once per process for each verification key: the freshly
resolved identity of the opened file, the schema version and the schema cookie.
Concurrent first opens of one key SHALL share a single scan, and a failed scan
SHALL remain retryable. The memo is invalidated by a changed file identity
(replacement or a retargeted alias), a changed schema cookie, or a new process.
Opens that initialize or migrate the schema, opens of unshared paths, and opens
without a reliable file identity SHALL check on every open. `thegn doctor` and
`thegn db` SHALL run an uncached integrity check on their handles while keeping
their read-only, no-create and no-migration contracts. In-place data-page
corruption that leaves the key unchanged is deliberately detected by the next
process, not the next open.

#### Scenario: A truncated database is not initialized as fresh

- **WHEN** the state database is nonempty but truncated or corrupt before a
  schema version can be read
- **THEN** opening fails with recovery guidance and leaves the database file
  unchanged

#### Scenario: A newer schema is refused with its version

- **WHEN** an older build opens a database written by a newer build
- **THEN** opening is refused with the on-disk schema version and the database
  remains available for a compatible build or backup restore

#### Scenario: An override preserves schema lease failures

- **WHEN** the operator enables `THEGN_ALLOW_SCHEMA_DOWNGRADE=1` and opening a
  newer-schema database fails while acquiring its schema lease
- **THEN** the returned error identifies the lease failure instead of reporting
  a newer-schema refusal
- **AND** when the override is absent, the newer-schema refusal still names the
  observed schema version

#### Scenario: Version-zero state is checked after bootstrap arbitration

- **WHEN** two processes race to initialize a database and one observes the
  completed schema after joining the bootstrap lease
- **THEN** it validates the leased schema version instead of treating the
  initialized file as invalid version-zero state

#### Scenario: A negative schema stamp is rejected without migration

- **WHEN** a database has a negative `user_version`
- **THEN** opening refuses before legacy migrations and leaves the source file
  unchanged

### Requirement: Read-only state commands do not initialize the store

`info`, `env show`, and worktree listing SHALL read an existing state database
without taking a writable schema lease, migrating, pruning, creating sidecars,
or otherwise mutating state. A genuinely absent database SHALL retain each
command's first-run behavior; an existing database that cannot be read SHALL
remain distinguishable from absence and SHALL not be treated as an empty local
store. Static CLI help SHALL complete before state startup.

A read-only handle SHALL only produce read-only peers, preserving whether the
handle used the immutable or WAL-aware view. A peer of an immutable handle
SHALL NOT create WAL or SHM sidecars or write the database.

#### Scenario: Read-only reports use state mounted read-only

- **WHEN** `info`, `env show`, or `wt list` runs with an initialized state
  directory mounted read-only
- **THEN** each command reports its stored values without changing the state
  directory

#### Scenario: Read-only commands handle absent state

- **WHEN** one of those commands runs before a state database exists
- **THEN** it follows its first-run behavior and does not create the database

#### Scenario: Unreadable state is not absence

- **WHEN** a state database exists but cannot be read
- **THEN** checked location and selection lookups report the read failure rather
  than falling back to local placement or the default environment

#### Scenario: A read-only sandbox cannot recover a residual WAL

- **WHEN** a read-only state command finds a non-empty WAL without its shared-
  memory index
- **THEN** its diagnostic identifies the sandbox restriction and directs the
  caller to retry through the allowed host or daemon path
- **AND** the diagnostic does not expose the database path

#### Scenario: A read-only handle opens a peer

- **WHEN** a caller obtains a peer connection from a read-only handle
- **THEN** the peer refuses writes
- **AND** a peer of an immutable handle creates neither WAL nor SHM sidecars

### Requirement: Existing-only database opens reject non-file paths

Existing-only writable and compatibility opens SHALL return absence only when
the database path does not exist. A directory, dangling symlink, or
uninspectable path at the configured database location SHALL fail with an
error instead of being reported as an absent store, and SHALL NOT create a
schema lease or initialize state.

#### Scenario: A non-file path is not absence for existing-only opens

- **WHEN** an existing-only writable or compatibility open targets a
  directory, dangling symlink, or uninspectable path at the database location
- **THEN** the open fails with an error and leaves no schema lease behind

#### Scenario: An absent database remains bootstrap-eligible

- **WHEN** the database path does not exist
- **THEN** an existing-only writable or compatibility open reports absence
  without creating the database or its schema lease

### Requirement: Peer connections preserve the native backing path

A file-backed database SHALL preserve the original native backing path for
`file_path` reporting and peer connections, including databases whose path is
not valid UTF-8 and databases using a UTF-16 schema encoding. Peer connections
SHALL open the same backing file without lossy conversion or by consulting
database contents.

#### Scenario: Non-UTF-8 and UTF-16 databases keep the same peer store

- **WHEN** a state database at a non-UTF-8 path, including one encoded as
  UTF-16, reports its backing path and opens a peer connection
- **THEN** the reported path is the original backing file and the peer reads
  and writes that same store rather than another file named by database
  contents

### Requirement: DB is a cache, not the source of truth

The database SHALL function as a cache and resurrection layer, and git MUST remain authoritative for worktrees such that the DB never contradicts git's view.

#### Scenario: Resurrection from cache

- **WHEN** the host restarts
- **THEN** it restores the prior workspace/worktree/tab/pane context (including
  pane working directories) from the DB, reconciled against git's actual state

#### Scenario: A non-UTF-8 pane cwd is omitted from the snapshot

- **WHEN** a live pane's working directory cannot be represented as UTF-8
- **THEN** its cwd hint is removed from the snapshot instead of saving a lossy
  path that cannot be opened on resurrection

### Requirement: Unchanged glyph cache rows do not write

The warm-start glyph cache SHALL skip an upsert when a worktree's serialized
glyph row is identical to the stored row, preserving the existing row and its
fetch timestamp without producing a database write.

#### Scenario: Hydration observes an unchanged glyph row

- **WHEN** a clean hydration produces the same serialized glyph row already in
  the cache
- **THEN** the cache row and its fetch timestamp remain unchanged and SQLite
  records no row change

### Requirement: Unchanged My Work cache payloads do not write

The scheduled My Work refresh SHALL skip an upsert when a scope's serialized
feed is identical to its stored payload, preserving the row and its fetch
timestamp. A changed payload, including a transition to an empty feed, SHALL
replace the cached value.

#### Scenario: Scheduled refresh returns the same feed

- **WHEN** a scheduled refresh returns the same serialized feed already stored
- **THEN** the cache row and its fetch timestamp remain unchanged and SQLite
  records no row change

#### Scenario: Scheduled refresh removes all work items

- **WHEN** a scheduled refresh changes a non-empty feed to an empty feed
- **THEN** the stored feed becomes empty so stale work items are cleared

### Requirement: Test isolation of state

Any test or benchmark that opens the DB or spawns the host SHALL isolate `XDG_STATE_HOME` so it MUST NOT read or mutate the user's real session state.

#### Scenario: Isolated test run

- **WHEN** a test that touches the DB runs while a live thegn session exists
- **THEN** it uses an isolated `XDG_STATE_HOME` and leaves the real database
  unchanged

### Requirement: Explicit tidy command removes only dead state records and old backups

`thegn db tidy` SHALL preview by default and SHALL apply changes only when
`--apply` is supplied. It SHALL list worktree rows with a NULL or empty repo
path only when their local folder is definitely absent and they have no active
dispatch row. Lookup errors and recorded remote locations SHALL preserve the
row because local inspection cannot establish that the checkout is absent.
It SHALL list `live-backup-*` directories and pre-migration database copies
older than seven days, including their sizes, while preserving the newest copy
of each kind. Apply mode SHALL take the database maintenance lease, recheck
worktree eligibility before deletion, and SHALL NOT remove the live database
or its WAL/SHM files. A backup that vanished between the plan and its removal
SHALL be skipped, and a per-backup recheck or removal error SHALL be reported
for that entry without stopping the rest of the cleanup; the command then
exits non-zero. The preview SHALL fall back to the immutable read-only view
when a non-empty WAL has no `-shm` index, provided the checkpointed main
database contains the worktree schema needed by the preview. If that schema is
absent from the checkpointed snapshot, tidy SHALL refuse with recovery guidance
instead of returning a raw query error. `--json` SHALL emit one machine-readable
report.

#### Scenario: Tidy previews only eligible worktrees and expired backups

- **WHEN** `thegn db tidy` runs against a state directory with dead rows,
  retained worktrees, active dispatches, and old recovery copies
- **THEN** its report lists only rows without a repo path or existing folder
  and without an active dispatch, plus old backups except the newest of each
  kind, and makes no changes

#### Scenario: Apply tidies eligible records while preserving live state

- **WHEN** `thegn db tidy --apply` runs against the same state
- **THEN** it removes only the listed worktree rows and backups, preserves
  worktrees with folders or active dispatches and the newest backup of each
  kind, and leaves the live database and its WAL/SHM files in place

#### Scenario: One bad backup does not abort apply

- **WHEN** `thegn db tidy --apply` finds one planned backup gone and cannot
  recheck another
- **THEN** it skips the vanished copy, removes the remaining eligible copies,
  lists the failed copy with its error in the report, and exits non-zero

#### Scenario: Tidy previews after a crash left a WAL without its index

- **WHEN** `thegn db tidy` runs while `thegn.db-wal` is non-empty and
  `thegn.db-shm` is missing
- **THEN** it previews from the immutable view of the main database file
  instead of failing

#### Scenario: Tidy refuses an incomplete checkpointed schema

- **WHEN** the WAL without its index contains the worktree schema, but the
  checkpointed main database does not
- **THEN** tidy explains that the database must be recovered before previewing

#### Scenario: Tidy preserves uncertain and remote worktree locations

- **WHEN** a candidate path lookup fails or its row records a remote location
- **THEN** tidy preserves the row because local inspection cannot prove the
  checkout folder is absent

### Requirement: Tabs persist within worktree groups

The persisted layout SHALL model tabs as belonging to worktree groups (one group per worktree, each with at least one tab and its own active tab) rather than a flat tab list, and resurrection MUST restore each group's active tab.

#### Scenario: Resurrect worktree groups

- **WHEN** the host restarts with multiple worktrees each holding multiple tabs
- **THEN** each worktree group and its previously active tab are restored

#### Scenario: Restore focus to a pane in the restored tree

- **WHEN** a persisted tab has malformed layout data or a focused pane id that
  is absent from its restored tree
- **THEN** the host restores focus to the first pane in the restored tree

#### Scenario: Keep the active group pointer within the persisted groups

- **WHEN** a layout snapshot's active group is removed before the snapshot is
  written
- **THEN** the host records the first surviving group as active, when one exists

#### Scenario: Clear the active group pointer when no groups survive

- **WHEN** a layout snapshot is written after every group has been removed
- **THEN** the host clears the persisted active group pointer while preserving
  other session state

#### Scenario: An undecodable layout row is logged and skipped

- **WHEN** one persisted group or tab row cannot be decoded
- **THEN** the remaining rows load and one warning names the query and the
  decode error, without any row content such as pane commands or scrollback
- **AND** an error from the query itself is returned rather than skipped

### Requirement: Per-pane scrollback is captured on snapshot and repainted on restore

thegn SHALL capture a bounded tail of each pane's scrollback when a session is
persisted and repaint it into the pane on restore, so a resurrected pane shows its
recent history rather than a blank screen. The captured tail MUST be bounded by a
configurable cap, and a snapshot taken before this feature (with no scrollback)
MUST restore exactly as before (an empty pane), requiring a `user_version` bump
with an additive, null-defaulted column.

#### Scenario: A restored pane shows its recent history

- **WHEN** a session with a pane containing scrollback is persisted and later
  restored
- **THEN** the restored pane repaints the captured tail of its scrollback

#### Scenario: An old snapshot restores unchanged

- **WHEN** a snapshot persisted before this feature is restored
- **THEN** its panes restore with no scrollback and no error

### Requirement: Stale agent state is coerced to a settled state on restore

thegn SHALL run each persisted "running"/"active" agent or activity state
through an age-based guard at restore, downgrading any state older than a
configurable grace threshold to a settled state, so a session killed mid-run does
not resurrect a phantom forever-running indicator. States fresher than the
threshold MUST pass through unchanged, and the guard MUST run only at resurrection
without altering the live sticky-state machine.

#### Scenario: A stale running state is downgraded

- **WHEN** a session is restored whose persisted agent state was "running" and
  whose dispatch is older than the grace threshold
- **THEN** the restored state is downgraded to a settled state, not shown as
  running

#### Scenario: A fresh running state survives restore

- **WHEN** a session is restored whose persisted "running" state is newer than the
  grace threshold
- **THEN** the state is restored as running

### Requirement: Repo trust-on-first-use approvals are persisted

The state database SHALL record trust-on-first-use decisions for a repo's gated
sandbox requests in a `repo_trust` table (schema v32, added by the additive
migration ladder), keyed by `(repo_root, canonical request JSON)`. The canonical
request JSON is the security match key; the recorded `request_id` is a display
handle only. Reading the approved set for a repo yields the canonical request
strings whose decision is `approved`.

#### Scenario: An approval is recorded and read back

- **WHEN** a gated request is approved for a repo root
- **THEN** the repo's approved set includes that request's canonical JSON

#### Scenario: A denied request is not in the approved set

- **WHEN** a gated request is denied for a repo root
- **THEN** the repo's approved set excludes it, though the decision is listed

#### Scenario: The table is added without disturbing existing data

- **WHEN** a pre-v32 database is opened
- **THEN** the `repo_trust` table is created additively and existing rows survive

### Requirement: Zones and workspace membership are persisted

The state database SHALL persist zones and workspace membership: a `zones` table
(unique name) and a nullable `workspaces.zone_id` (schema v33, added by the
additive migration ladder; NULL = unzoned). Membership is exclusive (one column,
not a join table). The store SHALL resolve a worktree's zone by mapping the
worktree to its repo's workspace and thence its zone, falling back to treating the
argument as a repo path.

#### Scenario: A worktree resolves to its workspace's zone

- **WHEN** a repo is assigned to a zone and a worktree under that repo is queried
- **THEN** the worktree resolves to that zone

#### Scenario: Membership is added without disturbing existing data

- **WHEN** a pre-v33 database is opened
- **THEN** the `zones` table and `workspaces.zone_id` column are created
  additively and existing rows survive

#### Scenario: An unzoned worktree resolves to no zone

- **WHEN** a worktree whose workspace has no zone is queried
- **THEN** it resolves to no zone

### Requirement: The shared dispatch roster stores durable review-task state

The state database SHALL represent watched-PR review tasks as a nullable
projection of `agent_dispatches`, leaving ordinary issue/pipeline dispatch rows
unchanged. Each review row SHALL durably store its task kind, canonical source
key, source revision, bounded prompt, expected PR head, forge-action attempt
count, and optional next forge-action time. A partial unique index over review
task kind and source key SHALL enforce one row per provider thread while
allowing non-review rows to retain NULL review metadata.

These fields SHALL be introduced by additive schema v64 after THE-27's v63
`pr_review_cache` schema. Migration SHALL be idempotent and preserve existing
rows; the change MUST NOT add a per-PR thread fingerprint or agent override to
`pr_queue`.

#### Scenario: A THE-27 database upgrades without losing dispatches

- **WHEN** a schema-v63 database containing ordinary `agent_dispatches` and
  cached review snapshots is opened
- **THEN** schema v64 adds nullable review metadata and the partial unique index,
  preserves every prior row/cache entry, and ordinary dispatch projections
  remain unchanged

#### Scenario: Reconciliation revises one durable row

- **WHEN** a review task with a known source key receives a new source revision,
  prompt, role, and expected head
- **THEN** an atomic upsert updates the same roster id and a second row with that
  task-kind/source-key pair cannot be inserted

#### Scenario: Forge cooldown survives restart

- **WHEN** a transient provider failure records an attempt count and next action
  time for a review task
- **THEN** both values are present after restart and prevent resolution retry
  before the durable cooldown expires

#### Scenario: Resolution is scoped to the current source

- **WHEN** a resolved transition names the durable task id and canonical source
  key
- **THEN** only that matching row becomes done and its forge retry bookkeeping
  is cleared

### Requirement: Dispatch rows record terminal lane dispositions

The durable dispatch status SHALL support `landed`, `superseded`, `abandoned`,
and `keep` as terminal lane dispositions. Reads and writes SHALL round-trip
these values through the typed status model. `landed` MAY follow `running`,
`done`, `pr_open`, or legacy `merged`; `superseded` and `keep` MAY close an
active, `done`, `failed`, or `merged` row. These statuses SHALL not be treated
as active or eligible for redispatch. A `keep` row SHALL hold its worktree from
pruning and cleanup, and dispatch retention SHALL NOT delete a `keep` row.

#### Scenario: A landed lane remains identifiable after restart

- **WHEN** a dispatch is marked `landed` and the roster is reopened
- **THEN** the same durable row reads as terminal `landed`

#### Scenario: A lane can be retained or closed as superseded

- **WHEN** an active or completed dispatch is marked `keep` or `superseded`
- **THEN** the durable row records that terminal disposition, prevents
  redispatch, and `keep` prevents worktree pruning

### Requirement: Calendar events are cached in the state database

The state database SHALL carry a `calendar_events` table holding one row per
event per account, and a `calendar_sync` table holding each account's provider
cursor, last fetch time, last error, and synced horizon. Both SHALL be added by
an additive migration with a `user_version` bump, so an existing database
upgrades in place without losing its other data.

One row per event, rather than one document per account, is required so that an
incremental sync can apply a single deletion without refetching the account, and
so a one-month query does not deserialize a year.

Both tables are caches — the provider is the source of truth — so dropping them
MUST be safe and MUST result only in a re-sync.

#### Scenario: An older database gains the tables on open

- **WHEN** a database created before the calendar existed is opened
- **THEN** both tables are created, `user_version` is advanced, and every
  pre-existing row in other tables is preserved

#### Scenario: Events survive a restart

- **WHEN** events are synced and thegn is restarted
- **THEN** the calendar shows them without waiting for a new fetch

### Requirement: A range query includes recurrence masters

A query for events in a date window SHALL return every recurring event
regardless of its own start and end, in addition to non-recurring events
overlapping the window. A recurrence master's own span is unrelated to when its
occurrences fall, so filtering it by that span would silently hide a repeating
event from every month after the first.

#### Scenario: A recurring event defined years earlier

- **WHEN** a weekly event whose first occurrence was years ago is queried for the
  current month
- **THEN** the event is returned so it can be expanded

#### Scenario: A finished one-off event

- **WHEN** a non-recurring event that ended before the window is queried
- **THEN** it is not returned

### Requirement: A failed sync never damages the cache

Recording a sync failure SHALL leave the account's cached events and its
provider cursor unchanged, so a transient failure degrades to stale data rather
than to no data, and the next attempt can still resume incrementally. A
subsequent success SHALL clear the recorded error.

A full fetch returning no events SHALL be applied only when the account has
nothing cached. When the account does have cached events, the empty result MUST
be treated as suspect and recorded rather than applied, because a provider or
proxy returning an empty body would otherwise erase the calendar with no error
to explain it.

#### Scenario: A transient fetch failure

- **WHEN** an account's fetch fails
- **THEN** its cached events and cursor are unchanged and the error is recorded

#### Scenario: An empty result against a populated cache

- **WHEN** a full fetch returns no events for an account that has cached events
- **THEN** the cached events are kept and the anomaly is recorded

#### Scenario: An empty result against an empty cache

- **WHEN** a full fetch returns no events for an account with nothing cached
- **THEN** the result is accepted and no error is recorded

### Requirement: The event cache is bounded

Cached events SHALL be pruned on a growth bound so a long-lived install does not
accumulate history indefinitely. Pruning MUST NOT remove recurrence masters,
whose old start dates still generate current occurrences.

#### Scenario: Pruning old events

- **WHEN** the prune runs
- **THEN** non-recurring events that ended long ago are removed and recurring
  events are kept

### Requirement: Startup pruning is best-effort under write contention

The once-per-process startup prune SHALL run as a single immediate write
transaction that gives up at once, without waiting out the SQLite busy
timeout, when another connection holds the write lock. A skipped prune SHALL
NOT fail the database open or delete any rows. The once-per-process flag SHALL
still be consumed by a skipped attempt, so the same process does not retry it;
a later process opening the database SHALL attempt the prune again. The growth
bounds for expired read notifications, attention rows, and the event cache
therefore remain best-effort: under sustained write contention expired rows may
persist until a later open, but startup never stalls behind a writer. The
retention predicates and recurrence-master protection are unchanged.

#### Scenario: Another connection holds the write lock during startup

- **WHEN** a process opens the state database while another connection holds
  the write lock
- **THEN** the startup prune returns without waiting, the open succeeds, and
  the prune deletes nothing

#### Scenario: A later process tries the skipped prune again

- **WHEN** the next process opens the database after the write lock is released
- **THEN** it attempts the startup prune again and removes expired rows within
  the growth bounds

### Requirement: The PR queue is persisted in the state database

The state database SHALL carry a `pr_queue` table keyed by repository and pull
request number, recording the branch, base branch, forge, status, current
blocker, the worktree the entry was queued from (which MAY be absent), the agent
attempt count, the last head commit thegn observed, and an optional typed
PR-agent admission refusal together with the head it was observed at. The
table SHALL be added by an additive migration with a `user_version` bump, so an
existing database upgrades in place without losing its other caches. The refusal
columns SHALL likewise be additive, so rows written before them read as having
no refusal.

#### Scenario: An older database gains the table on open

- **WHEN** a database created before the PR queue existed is opened
- **THEN** the `pr_queue` table is created, `user_version` is advanced, and every
  pre-existing row in other tables is preserved

#### Scenario: Existing rows have no refusal after migration

- **WHEN** a database whose PR queue rows predate the refusal columns is
  upgraded
- **THEN** those rows keep their status, blocker, and attempt count and report no
  admission refusal

#### Scenario: A queued pull request survives a restart

- **WHEN** a pull request is queued and thegn is restarted
- **THEN** the entry is still present with its status, blocker, and attempt count

### Requirement: PR file viewed state is cached per worktree

The state database SHALL store viewed PR file paths by worktree, PR number, and
file path, with a viewed timestamp. The table SHALL be introduced by an additive
migration with a `user_version` bump; a database without prior viewed-state rows
SHALL report no files as viewed.

#### Scenario: Viewed files remain scoped to their worktree and PR

- **WHEN** a file is marked viewed for one worktree and PR
- **THEN** reads for another worktree or PR do not include that file

#### Scenario: An older database gains an empty viewed-state table

- **WHEN** a database created before viewed-state support is upgraded
- **THEN** it gains the table without losing existing state and reads no files as viewed

### Requirement: The state DB caches only complete identity-bearing PR reviews

The state database SHALL store at most one complete PR review snapshot per
canonical worktree key in additive schema v63. A row SHALL carry worktree,
branch, PR number, head OID, fetched time, and one atomic payload containing the
PR-head diff plus complete conversation. Reads SHALL reject identity-mismatched
or malformed payloads. A partial or transient fetch SHALL NOT overwrite the last
complete row. This table is a best-effort cache; the forge remains authoritative.

#### Scenario: A complete review refresh succeeds

- **WHEN** both the PR diff and conversation are fetched for the same worktree, branch, PR, and head
- **THEN** one atomic cache row replaces the prior matching review snapshot

#### Scenario: A refresh is partial

- **WHEN** either the diff or conversation fetch fails after a complete row exists
- **THEN** the complete row remains unchanged and may be presented with stale/error status

#### Scenario: Cached identity no longer matches

- **WHEN** a cached row's branch, PR number, or head OID differs from the active review
- **THEN** the row is ignored or labeled stale and its feedback is not attached to the active diff

#### Scenario: A pre-v63 database migrates

- **WHEN** an older database containing unrelated state is opened by an authorized migrator
- **THEN** the `pr_review_cache` table is added idempotently, existing rows survive, and `user_version` advances through the normal migration ladder

### Requirement: The agent-dispatch roster is durable and parseable

The state database's `agent_dispatches` table SHALL serve as the durable
orchestration roster — issue, worktree, agent, dispatch time, status — that a
restarted supervisor reads back to resume without re-dispatching. Statuses
SHALL be a closed, parseable set including terminal outcomes (done, failed)
alongside the lifecycle states, every writer MUST go through the typed status
(never a free string), and reads MUST tolerate legacy or unknown stored
strings by presenting them visibly rather than erroring — the
never-reset-user-data contract applies.

Operational reaper reads SHALL select only candidate statuses and SHALL have
an explicit row limit. Because classification depends on the worker report,
those reads MAY include its bounded prefix up to the report write limit, but
MUST omit progress-note bodies.

#### Scenario: A finished worker's row is parseable

- **WHEN** a dispatched agent's pane exits and the exit handler records the
  outcome
- **THEN** the stored status is a member of the closed set (done or failed) and
  round-trips through the status parser

#### Scenario: A supervisor resumes from the roster

- **WHEN** a supervisor restarts and lists dispatches
- **THEN** rows still running are distinguishable from finished and abandoned
  ones, so no running row is dispatched twice

#### Scenario: A legacy status string does not break the roster

- **WHEN** a row written before the closed set existed carries an unrecognized
  status string
- **THEN** listing still succeeds, presenting the raw value as unknown rather
  than failing the read

#### Scenario: Reaper candidates do not materialize the full roster payload

- **WHEN** the reaper reads active candidate rows
- **THEN** the query is status scoped and row limited, reads at most the
  supported report length for each candidate, and does not read progress notes

### Requirement: The dispatch roster records pipeline structure

The `agent_dispatches` roster SHALL carry, per row, the pipeline stage it
belongs to, the row it was chunked out of, the session running it, and the path
of its handoff artifact. A dispatch made outside a pipeline MAY have no stage
or artifact. A stage row SHALL receive its deterministic row-id-based artifact
path in the same insertion transaction, including when inserted through a
low-level database API. Historical stage rows whose artifact cannot be
established SHALL remain held and MUST NOT be treated as plain dispatches. The
artifact field SHALL hold a **pointer** to a file committed in the worktree,
never the artifact's content — git remains the source of truth for what a
stage produced.

These columns are **structure, not judgment**: the system SHALL store, group and
render them, and MUST NOT advance a stage, enforce a stage's concurrency, or
expire a stage on a timeout. Stage transitions belong to the supervising agent.

#### Scenario: A pre-existing database gains the columns without losing data

- **WHEN** a state database written before the pipeline columns existed is
  opened
- **THEN** every existing dispatch row survives with its issue, worktree, agent
  and status intact, its pipeline fields read as absent, and the schema version
  stamp advances

#### Scenario: A chunk row records its parent and stage

- **WHEN** a supervisor records a dispatch with a stage, a parent row, a session
  and an artifact path
- **THEN** reading the roster back returns all four alongside the existing
  fields, from both the whole-roster read and the by-id read

#### Scenario: A stage row inserted without an artifact gets its durable identity

- **WHEN** any database insertion path creates a row with a non-blank stage and
  no explicit artifact path
- **THEN** the deterministic row-id-based artifact path is stored before the
  insertion transaction commits, while a plain dispatch keeps no artifact

#### Scenario: The roster is not a scheduler

- **WHEN** a stage's dispatch reaches a terminal status
- **THEN** no row's stage advances on its own — the next stage exists only when
  a supervisor records it

### Requirement: A finished worker's outcome is attributed to its own row

When a worker finishes, the system SHALL resolve which roster row it was by its
recorded session first, and only otherwise by the most recent **active** row for
its worktree. Rows in a terminal status MUST NOT be selected, and when no row
matches the outcome MUST be treated as "not an agent worker" rather than as an
error or a guess.

#### Scenario: Two stages share one worktree

- **WHEN** two active dispatches exist for the same worktree and one of their
  workers finishes
- **THEN** the outcome is stamped on the row whose session ran that worker, not
  on whichever row is newest

#### Scenario: A finished row is not re-stamped

- **WHEN** an ordinary program exits in a worktree whose dispatches have all
  reached a terminal status
- **THEN** no roster row is modified and no agent-finished notification is
  raised; the exit is handled as an ordinary process exit

#### Scenario: A worker with no recorded session

- **WHEN** a worker launched without a recorded session finishes in a worktree
  with one active dispatch
- **THEN** that active row receives the outcome

### Requirement: Canonical schema migration fails closed without runtime policy

Opening the canonical shared state database SHALL require an installed migration
runtime decision before schema advancement. An absent decision SHALL return a
typed refusal and SHALL NOT migrate an existing application schema. Canonical
path aliases SHALL receive the same treatment as the configured shared path. An
explicit database path MAY initialize without shared-runtime policy only when it
is proven distinct from the canonical database.

#### Scenario: A library reaches the canonical DB without policy

- **WHEN** a process with no installed migration runtime opens the canonical DB and its schema is older than the build
- **THEN** open returns a typed policy-uninstalled refusal and the on-disk schema is unchanged

#### Scenario: A path alias names the canonical DB

- **WHEN** a caller uses an explicit lexical or filesystem alias that resolves to the canonical shared database
- **THEN** the shared migration policy still applies and the alias cannot obtain the temporary-database exemption

#### Scenario: A fresh canonical database bootstraps

- **WHEN** the canonical database has no prior application schema and migration authority is not explicitly disabled
- **THEN** it may initialize under the documented bootstrap rule without electing a production controller

#### Scenario: A hermetic test opens a temporary DB

- **WHEN** a process opens an explicit path that is not the canonical shared DB
- **THEN** the temporary DB may initialize without installing shared migration policy

### Requirement: Operations declare schema compatibility independently of authority

Every shared-DB access SHALL select either the full current-schema opener or a
typed operation from a closed compatibility catalog. Each compatibility
operation SHALL declare minimum readable/writable schema requirements and its
required tables/columns, distinct from migration authority. A client MAY use a
compatible older schema without permission to migrate it.
Compatibility access SHALL join the schema lease and SHALL NOT initialize,
migrate, prune, or advance `user_version`. The schema lease SHALL be opened or
created owner-private without following a final-component symlink, and a
read-write compatibility open SHALL restrict the database file and any existing
sidecars before SQLite opens them. If a required table, column, guard, or side
effect is unavailable, the operation SHALL refuse before issuing incompatible
SQL or return an explicit degraded result; it SHALL NOT silently report
ordinary success.

#### Scenario: A git-only operation is compatible with the older schema

- **WHEN** a client lacks migration authority but the on-disk schema satisfies the operation's declared requirements
- **THEN** the operation may use the DB without advancing its schema

#### Scenario: An undeclared compatibility operation is requested

- **WHEN** code needs older-schema access for an operation absent from the closed catalog
- **THEN** it cannot obtain a compatibility handle by supplying a string or caller-selected version and must add a reviewed declaration first

#### Scenario: A safety guard requires a newer schema

- **WHEN** an operation's remote-target guard cannot be evaluated on the on-disk schema
- **THEN** it refuses or returns an explicit degraded outcome instead of silently omitting the guard

#### Scenario: A controller races a compatible client

- **WHEN** a controller migration and a client compatibility open overlap
- **THEN** the client observes one lease-protected schema version, executes only declared-compatible operations, and never advances the schema

#### Scenario: A compatibility open uses owner-private state files

- **WHEN** a read-write compatibility operation opens an existing database with
  wider file permissions or an existing wider-mode sidecar
- **THEN** the schema lease is created or opened owner-only without following a
  symlink, and the database and sidecars are tightened before SQLite opens them

### Requirement: CI job logs are cached bounded and pre-redacted

The store SHALL carry a `ci_log_cache` table keyed by (worktree, run id, job
id, attempt key) holding redacted log text, a truncation flag, and `fetched_at`, with the
schema `user_version` bumped for its introduction. Rows MUST only ever contain
text that has passed the CI redaction chokepoint; retention MUST evict the
oldest runs' rows per worktree beyond the configured `[ci] log_cache_runs`
count; and the table remains a cache — deleting it loses nothing the CI
provider cannot restore. A known attempt is stored under its positive attempt
key and the unknown-attempt sentinel is reserved for providers that omit
attempt metadata; an attempt value that cannot fit the SQLite key is not cached.
An exact attempt lookup never falls back to the unknown-attempt row.

#### Scenario: A cached log round-trips

- **WHEN** a failing job's redacted log tail is written and later read back
- **THEN** the text, truncation flag, and fetched-at stamp are returned
  unchanged, and no re-fetch is triggered for that terminal run

#### Scenario: Dropping the cache is safe

- **WHEN** `ci_log_cache` rows are deleted
- **THEN** thegn behaves as on first run for those logs — surfaces report
  not-cached and the next failure repopulates the table

CI log retention MUST enforce finite row-count, byte, and age budgets across
all worktrees, including worktrees that are no longer refreshed. Container
audit events MUST enforce finite row-count and age budgets for both exec and
network streams. Retention work MUST run in database maintenance, off the host
event loop.

#### Scenario: Inactive worktree logs expire

- **WHEN** a CI log row is older than the configured cache age or exceeds the
  global storage budget, even for an inactive worktree
- **THEN** maintenance removes the oldest excess rows and keeps remaining rows
  available as a disposable cache

#### Scenario: Container event ingestion stays bounded

- **WHEN** sustained exec or network events exceed the event storage budget
- **THEN** maintenance evicts oldest rows while preserving the configured age
  horizon and event ingestion does not perform pruning on the event loop

### Requirement: Model-proxy accounting lives in new tables, never the orphaned legacy set

The state database SHALL carry a `model_proxy_requests` table (per-request
metadata: timestamps, route, backend, model, protocol, caller scope,
input/output/cache-read/cache-creation token counts, cost in USD with its
source, duration, time-to-first-byte, and outcome classification) and a
`model_proxy_budget_state` table (per-scope rolling-window anchors and
accumulators). Both SHALL be added by an additive migration with a
`user_version` bump. The pre-alpha `proxy_*` tables that may exist orphaned in
user databases MUST NOT be reused, migrated, read, or dropped — the
multi-branch shared-DB contract stands. No message content of any kind is
stored in these tables.

#### Scenario: An older database gains the tables on open

- **WHEN** a database created before the model proxy existed is opened by a
  build with this change
- **THEN** the `model_proxy_*` tables are created, `user_version` advances, and
  every pre-existing row — including any orphaned `proxy_*` table — is preserved

#### Scenario: Legacy orphans stay inert

- **WHEN** a database still carries the excised `proxy_requests` table
- **THEN** the resurrected proxy neither reads nor writes it, and its rows are
  untouched

#### Scenario: Accounting survives a restart

- **WHEN** requests have been audited and budget windows accumulated, and thegn
  restarts
- **THEN** spend history and budget state are intact
