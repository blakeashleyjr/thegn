## MODIFIED Requirements

### Requirement: A subprofile scopes one subsystem in-process

A subprofile switch SHALL re-scope a single subsystem (its storage handle,
credential scope, and pane set) without touching other subsystems, and MUST NOT
introduce any polling.

Subsystem and subprofile storage path components SHALL use separate, versioned,
collision-resistant IDs derived from NFC-normalized names. Human-readable names
remain display aliases and SHALL NOT be joined directly into storage paths.
Empty, reserved, ambiguous, and overlong names SHALL be rejected before storage
mutation. Legacy display-name-derived database filenames SHALL be refused until
a safe claim or migration can establish their owner. Legacy display-name-
derived subsystem directories SHALL also be refused before creating the
versioned subsystem directory.

Every opened generation SHALL have an owner-only manifest binding the canonical
profile, subsystem, and subprofile IDs, schema version, immutable generation,
database object, and lifecycle state. Storage SHALL be opened through a
verified profile-root capability using platform-appropriate no-follow
operations that prevent ancestor or leaf replacement from redirecting the
database. A path, filename, display name, or currently open handle SHALL NOT by
itself establish ownership. If the platform cannot meet this contract, opening
authoritative subprofile storage SHALL fail closed.

The same containment, owner, restrictive-mode, no-follow, replacement-race,
and generation guarantees SHALL cover SQLite WAL, shared-memory,
rollback-journal, and other sidecar files. No SQLite opener SHALL be reachable
from authoritative storage before the owner manifest is validated on every
open. If SQLite cannot be prevented from accessing a redirected sidecar, the
platform SHALL refuse before opening the primary database.

A switch SHALL prepare and validate storage before changing active ownership,
persist intent and one unambiguous commit decision, and serialize concurrent
switchers. A prepared handle SHALL be bound to its canonical profile,
subsystem instance, and subprofile; commit SHALL consume that identity and
reject mismatched names or handles from another owner, even when generation
counters match. Pane/task admission and exits SHALL be serialized with the
ownership snapshot: admission SHALL close and in-flight admission decisions
finish before the exact resource set is snapshotted, so no unowned admission
can occur between snapshot and fence. Before commit, any definite failure
SHALL leave the old generation, storage, admissions, panes, tasks, and resources
wholly active and restore its admission gate after rollback. If commit-write
durability is uncertain, both generations SHALL remain closed to admission
until journal reconciliation establishes the durable decision. After commit,
cleanup failure SHALL retain the new active generation and exact old generation
and resource ownership in a visible draining or failed state. Typed transition
results SHALL preserve those IDs on every error or partial-cleanup path.

The lifecycle SHALL persist enough manifest and journal state for restart
reconciliation. A crash before commit SHALL restore the old active generation;
a crash after commit SHALL restore the new active generation and continue to
own the old generation until it is reaped. Teardown SHALL be idempotent and
generation-specific. Status SHALL report `active`, `preparing`, `draining`, or
`failed` truthfully and SHALL never name closed storage as active.

Pane events, background tasks, credentials, attachments, caches, and storage
mutations SHALL be bound to an immutable generation capability. After fencing,
new admissions and stale writes SHALL be rejected; only explicitly owned
cleanup may operate on a draining generation. Every subprofile consumer,
including Comms, SHALL use this identity and transition boundary.

Automatic legacy migration SHALL fail closed unless a durable explicit claim
establishes one unique canonical owner. This includes existing opaque
unmanifested `v1-*.db` files as well as slug- and display-name-derived files.
Migration SHALL preserve the source until the destination manifest and commit
are durable and SHALL be restart-recoverable. Colliding or unknown claimants
SHALL remain closed and require explicit resolution; ownership SHALL never be
inferred from a filename, slug, display name, traversal order, or open handle.

#### Scenario: Secure open cannot be redirected by filesystem replacement

- **WHEN** a symlink, reparse point, wrong-owner entry, or replacement race is
  present in an ancestor or database leaf
- **THEN** storage opening refuses before SQLite can access a different object
  and reports an explicit platform refusal if safe handle binding is
  unavailable

#### Scenario: Comms switch leaves workspace untouched

- **WHEN** the comms subsystem switches from `work` to `personal`
- **THEN** comms panes and storage rebind while workspace panes and state remain
  unaffected and no idle wakeups are added

#### Scenario: Canonical Unicode aliases resolve to one subprofile identity

- **WHEN** two subprofile names differ only by canonical Unicode composition
- **THEN** their storage identity is the same versioned ID, independent of the
  display spelling

#### Scenario: Manifest proves the complete storage owner

- **WHEN** a manifest's profile, subsystem, subprofile, schema, generation, or
  database object does not match the requested canonical identity
- **THEN** the database is not opened and the mismatch remains visible for
  repair

#### Scenario: Preparation failure retains the active generation

- **WHEN** storage open, migration, schema validation, permissions, or disk
  capacity fails before the commit decision
- **THEN** the old database remains open and active with all pane, task, and
  resource ownership unchanged

#### Scenario: Commit retains old ownership until drain completes

- **WHEN** a switch commits and cancellation, join, pane reap, or close fails
- **THEN** the new generation is active and status identifies the exact old
  generation and resources still owned for retry

#### Scenario: Successful commit identifies both owned generations

- **WHEN** a switch commits from `work` to `personal`
- **THEN** the transition identifies `personal` as the active generation and
  carries the `work` storage handle and exact pane/task IDs as draining
  ownership until those resources are reaped

#### Scenario: Uncertain commit does not admit either generation

- **WHEN** writing the commit decision returns an uncertain durability result
- **THEN** neither generation accepts new work until journal reconciliation
  establishes whether the new generation committed

#### Scenario: SQLite sidecars share the database ownership boundary

- **WHEN** SQLite creates or opens WAL, shared-memory, or rollback-journal
  files for an owned generation
- **THEN** each sidecar remains beneath the verified root, satisfies the same
  owner and no-follow checks, and cannot be redirected to another identity

#### Scenario: Restart reconciles both sides of the commit point

- **WHEN** the process crashes during a switch and starts again
- **THEN** the durable commit decision selects exactly one active generation
  and all un-reaped old resources remain owned

#### Scenario: Stale work cannot cross a generation boundary

- **WHEN** a pane event, background result, credential request, attachment/cache
  operation, or storage write arrives for a fenced generation
- **THEN** it is rejected unless it is explicitly authorized cleanup for that
  draining generation, and no other generation accepts the same operation

#### Scenario: Legacy aliases never select an implicit owner

- **WHEN** multiple profile, subsystem, or subprofile names could claim a
  legacy slug database
- **THEN** automatic open and migration refuse until an explicit unique
  ownership claim is recorded

#### Scenario: Existing opaque v1 storage requires an explicit claim

- **WHEN** an unmanifested opaque `v1-*.db` file exists from an earlier host
  version
- **THEN** it remains unopened until an explicit unique owner claim is durable,
  and interruption during migration leaves the source available for recovery
