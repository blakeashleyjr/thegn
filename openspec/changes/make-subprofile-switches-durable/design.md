# Design: durable subprofile storage and transactional switching

## Current implementation boundary

The current `crates/thegn-host/src/subsystem.rs` already supplies useful
in-process pieces: NFC-normalized, domain-separated opaque subsystem and
subprofile IDs; name validation; rejection of known legacy paths; preparation
before commit; a generation check; a transition carrying the old DB and pane
IDs; and an `Active`/`Unbound` status. Its storage root uses
`ensure_private_dir`, but SQLite is opened by pathname after checks. The
manifest, root-capability opening contract, durable switch journal, restart
reconciliation, failed/draining status, task ownership, and stale-work fencing
for resources beyond pane adoption are not present. The design builds on the
existing in-memory transition rather than treating those pieces as absent.

## Prerequisite and scope boundary

THE-444 is a hard prerequisite. Its canonical profile firewall must expose a
stable, verified profile-root capability before this change opens or migrates
subprofile storage. A display name, environment variable, reconstructed path,
or current SQLite handle is not proof of profile ownership. Until THE-444 is
available, only identity/manifest format work that does not open storage may
land; no partial path checks may be presented as the secure-open solution.

THE-55, THE-447, and THE-419 remain adjacent contracts for profile moves,
remote-terminal persistence, and the sandbox credential boundary. This design
does not transfer live sessions across profiles or weaken those boundaries.

## Identity and durable ownership

Retain the existing versioned, domain-separated identity derivation and
validation rules. The canonical identity record contains the identity scheme
version and canonical profile, subsystem, and subprofile IDs. Display names are
aliases only. NFC-equivalent spellings resolve to one identity; distinct
canonical names, profiles, or subsystem domains do not share an ID. Reserved,
empty, whitespace-only, control-character, and overlong names fail before any
filesystem mutation. Alias uniqueness is checked in the authoritative profile
registry, not inferred from filenames.

Each storage generation has an owner-only manifest containing at least:

- manifest format version and canonical profile, subsystem, and subprofile IDs;
- schema version and immutable generation ID;
- lifecycle state (`preparing`, `active`, `draining`, or `failed`);
- the database object identity and the transition record that authorized it.

Manifest updates use a bounded, validated format and atomic replacement with
file and directory durability appropriate to the platform. A manifest that is
missing, malformed, mismatched, or newer than supported fails closed. Neither
a matching filename nor an open handle substitutes for a valid manifest.

## Storage capability and filesystem opening

The storage API accepts the verified profile-root capability from THE-444 and
resolves only opaque child IDs beneath it. It must not accept a caller-built
absolute path for authoritative storage. Directory traversal and database
creation/opening use platform primitives that refuse symlinks and reparse
points at every ancestor and leaf, verify owner and restrictive type/mode, and
pin the opened object so path replacement cannot redirect SQLite after
validation. A check-then-open sequence on a mutable pathname is insufficient.

The cross-platform implementation must document its primitive and its limits
for Unix and Windows. Where SQLite cannot consume a safe already-open handle,
the platform adapter must provide an equivalent race-free pathname/handle
contract or report that the platform is unsupported; it must not silently
degrade to ordinary `open(path)`. Concurrent creators serialize on the
canonical identity and verify the manifest after acquiring ownership.

## Transactional switch and recovery

One coordinator serializes switch and teardown operations for each subsystem.
The phases are:

1. **Prepare:** validate the requested alias, resolve canonical IDs, acquire the
   storage capability, validate or initialize the new manifest and schema, and
   open the new generation without modifying active ownership.
2. **Record intent:** durably record old and prospective generation IDs plus
   the exact owned resource IDs. Before the commit record is durable, failure
   leaves the old generation wholly active and the prepared generation
   discardable.
3. **Fence and commit:** stop new admissions to the old generation, publish a
   single durable commit decision for the new active generation, then expose
   that generation to new work. The journal has one unambiguous commit point;
   readers never infer it from whichever DB happens to open.
4. **Drain:** retain the old generation's storage capability and exact pane and
   task/resource IDs in a durable draining record until cancellation, join,
   pane reap, and handle close are confirmed. Cleanup failure remains visible
   as `draining` or `failed`; it cannot erase ownership or roll back the already
   committed active generation.
5. **Reconcile:** at startup, validate manifests and journal records, select
   only the durable commit decision, restore active and draining ownership, and
   resume idempotent cleanup. Ambiguous, corrupt, or contradictory records fail
   closed and remain visible for repair.

Preparation errors preserve the old DB, generation, admissions, panes, tasks,
and status. A crash before the commit decision restores the old active
generation and discards only an uncommitted preparation. A crash after commit
restores the new generation and continues to own the old generation until its
resources are reaped. Teardown is an idempotent generation-specific transition;
it cannot close or clear a newer generation.

The typed transition result represents preparation failure separately from
post-commit drain failure. Every error or partial-cleanup result carries the
generation and resource IDs that remain owned. `active_subprofile` and status
must never identify a closed database as active.

## Generation-bound work

Every admitted operation receives an immutable generation capability. Pane
exit events, background worker results, credential access, attachment/cache
operations, and storage mutations present that capability at the boundary.
The subsystem accepts work only when the capability names the matching active
or explicitly draining generation and operation. Old-generation writes and
new admissions are rejected after fencing; already admitted cleanup work may
continue only under the draining record. A reused display name does not revive
an earlier generation. The API must make bypassing generation checks harder
than using the checked boundary, and Comms must consume that boundary directly.

## Legacy data

Legacy slug and prior display-name-derived files are untrusted claims. Until a
manifest or explicit claim record proves one unique profile/subsystem/
subprofile owner, opening and automatic migration are refused. Migration runs
under the storage identity lock, preserves the source until the new generation
and ownership record are durable, and records enough state to resume or roll
back after a crash. If multiple names, profiles, or subsystem roots could
claim a legacy file, migration stops for explicit operator resolution; it
never chooses by traversal order or current display name.

## Bounded delivery slices

The tasks are ordered by dependency, but each is a separate mergeable change of
roughly 150–350 production lines plus focused tests. A slice must not smuggle
in the next slice's behavior. The secure-open slice depends on THE-444; later
slices depend only on the interfaces established by prior slices. Filesystem
and crash tests are acceptance gates, not claims that pathname-only unit tests
prove platform safety.
