# Make subprofile storage identity and switching transactional

## Why

Subprofiles hold authoritative per-subsystem state. The current host code has
already moved beyond the original slug-based implementation: it validates
names, derives domain-separated opaque storage IDs, prepares storage before
commit, retains the previous DB and pane IDs in a draining binding, and checks
binding generations. Those in-process safeguards do not yet establish durable
ownership across filesystem races, process crashes, or asynchronous subsystem
work.

Without an authoritative manifest and recoverable transition record, a path or
open handle cannot prove which profile, subsystem, subprofile, schema, or
generation owns the data. A process restart also cannot determine whether a
switch committed or which old resources remain to be drained. A future Comms
consumer must not inherit these gaps or bypass the common lifecycle boundary.

## What changes

- Define the durable ownership manifest and switch journal, bound to canonical
  versioned profile, subsystem, and subprofile identities.
- Require a no-follow, owner-only storage capability rooted beneath the
  canonical profile root before any database is opened.
- Specify prepare, fence, commit, drain, and restart reconciliation as a
  serialized state machine with truthful `active`, `preparing`, `draining`, and
  `failed` status.
- Bind panes, tasks, credentials, attachments, caches, events, and storage
  mutations to immutable generations, and reject stale work.
- Keep legacy slug and display-name-derived databases closed unless an
  authoritative claim protocol proves a unique owner; then migrate atomically.
- Require every subprofile consumer, including Comms, to use this boundary.

## Impact

- Extends the existing `profiles` contract; it does not change profile-level
  process isolation or workspace behavior.
- Depends on THE-444 providing a proven canonical profile storage root. The
  filesystem-opening slice cannot be implemented safely before that capability
  exists.
- Delivers in bounded, independently mergeable slices. No Comms feature or
  UI is introduced by the specification itself.
- No config key, CLI verb, help page, or polling loop is added.
