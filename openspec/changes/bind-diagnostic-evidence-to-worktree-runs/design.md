# Design — canonical diagnostic and hook evidence

## Current boundary

At this branch, `thegn_core::identity` provides 32-byte `RepositoryId` and
`WorktreeId` values plus a 16-byte `WorktreeGeneration`. Repository identity is
constructed from the exact canonical Git common-directory path. Registered
worktree inspection preserves native path bytes and captures the generation.
`WorktreeId::from_parts` combines repository, generation, branch, and path-mode
bytes. The inspector does not currently return that combined ID, so callers
must not recreate it from a display path or use the existing log tag as an
authority key.

The current log tag is a bounded label plus a full digest of normalized native
path bytes, with an explicit `unbound` case. It separates many path aliases but
does not bind persisted rows to repository identity or a Git admin generation.
The Logs panel filters by that tag and host-global rows; unbound and legacy rows
are excluded from the selected worktree. Its present scope toggle is binary.
Hook directories use a bounded slug and full digest of the worktree string.
Allocation reserves a file exclusively under a private directory and pruning
uses held directory handles, but final writing reopens the parent from its
pathname and atomically replaces the reserved filename. The existing
two-allocator regression exercises independent in-memory indexes in threads,
not two operating-system processes.

## D1 — Evidence identity envelope

Add a diagnostic evidence type in `thegn-core` whose scope is one of:

- `ProcessGlobal`: explicitly emitted with no repository/worktree authority.
- `Repository { repository_id }`: repo-wide evidence, with the complete
  canonical repository ID.
- `Worktree { repository_id, worktree_id, generation }`: evidence from one
  registered worktree generation.
- `Unknown { reason }`: legacy, unresolved, unsupported, or invalid evidence.

The serialized envelope has its own schema version, separate from
`identity::IDENTITY_ENCODING_VERSION`. It carries the full fixed-width ID
bytes (canonical lowercase hex in text form), never a truncated digest. Labels
are bounded display-only strings and are never parsed as identity. Scope
construction is fallible: unresolved identity becomes `Unknown`, not an
unscoped row that looks global. Add a canonical resolver at the host/core seam
that consumes the registered-worktree inspection result and the existing
repository/worktree identity APIs. Path aliases resolve through Git inspection;
unsupported byte/path encodings remain unknown with a surfaced diagnostic.

Do not serialize identity as an ordinary message token. Text logs use a
dedicated, parseable metadata segment before the body; JSON logs use a structured
field. The message parser preserves body text byte-for-byte (subject to existing
redaction and terminal-safety handling). Old rows without the envelope parse
as `Unknown { reason: Legacy }`; an empty old tag is not upgraded to
`ProcessGlobal` unless the old record format explicitly established that
meaning.

## D2 — Shared projection and visible provenance

Represent Logs scope as three explicit modes:

| Mode          | Included evidence                                                                                                                                 |
| ------------- | ------------------------------------------------------------------------------------------------------------------------------------------------- |
| This worktree | Exact repository ID, worktree ID, and generation for the active registered worktree; process-global rows are included and labeled global.         |
| This repo     | Exact repository ID, including all worktree generations in that repository, repo-wide rows, and process-global rows; each category stays labeled. |
| All           | All rows, with global, repo, worktree, and unknown/legacy provenance visible.                                                                     |

Unknown/legacy rows are excluded from the first two modes. A selected mode
without resolvable active identity fails closed: it shows only explicitly
global rows and a visible explanation that scoped evidence cannot be matched.
The implementation has one projection object/predicate. Rendering, error
counts, cursor/drilldown, copy, and export consume that same projection. Copy
and export include a stable scope label and full canonical IDs where applicable
(or the unknown classification), even when the compact on-screen row uses a
short bounded label. Identity is not hidden by message parsing.

The projection is pure and independently testable with synthetic IDs. Test
fixtures cover same basenames across repositories, punctuation/case/Unicode
labels, invalid native-byte aliases, symlink/path aliases resolved to one
canonical worktree, replacement generations, and deliberately colliding
display labels. A test-only digest seam may create a synthetic digest
collision; production identity remains the full THE-516 canonical value.

## D3 — Ring and persisted log propagation

Carry the envelope on each scoped tracing record before it reaches the ring or
file formatter. Thread-local attribution stores the typed envelope, not a
string tag. Ring snapshots retain the typed scope. Text and JSON parsers round
trip version, IDs, generation, and classification. Crash reports and support
bundles reuse those parsed records so retained evidence cannot lose its
provenance. A process-global event is explicit. Missing attribution, malformed
metadata, unsupported versions, and legacy lines remain visibly unknown.

Keep persistence off the compositor path. Identity resolution that probes Git
or the filesystem occurs at an existing worker/admission boundary; event-loop
logging only reads a prepared immutable typed value. If exact identity is not
available there, record unknown rather than probe synchronously or use a path
fallback.

## D4 — Hook artifact manifest and lifecycle

One hook run owns one artifact from exclusive reservation through finalization.
The manifest records schema version, unpredictable unique run ID, event,
canonical scope envelope, start and finish wall-clock timestamps, outcome,
exit code when known, elapsed duration, truncation markers, and redacted
stdout/stderr. The artifact remains bounded by the existing output limit and
explicit total artifact limits. Commands remain redacted; do not persist shell
text as identity or provenance.

Generate the run ID from the operating system random source. If entropy is
unavailable, fail persistence with a typed error instead of falling back to a
PID, timestamp, or process-local counter. Open the configured root owner-only
and without following a symlink. Perform
directory creation/open, filename reservation, writes, atomic finalization,
listing, and pruning relative to pinned directory handles. The filename is a
fixed-size encoding of run ID (and optionally event), not a worktree path or
slug. Reserve with exclusive creation; never scan a numeric maximum and reuse
it. Write to a private temporary entry and atomically rename within the pinned
directory, or keep a unique reserved inode and finalize it without reopening
through a path. Ensure readers ignore incomplete temporary artifacts. A
failure to resolve scope or persist a manifest is returned as a typed surfaced
`log_error` while preserving the hook's actual outcome.

Retention enforces newest-count, max age, and aggregate-byte caps under the
pinned root, including concurrent processes. Pruning never follows symlinks,
never removes active reservations, and never trusts an artifact's displayed
worktree label. Components and total paths have explicit bounds. If a platform
cannot provide the needed no-follow/relative/atomic primitives, the operation
returns an explicit unsupported/persistence error; it does not weaken the
ownership contract.

## D5 — Legacy migration and compatibility

Do not rewrite ambiguous legacy evidence into a current worktree scope. Old
text/JSON rows, ring snapshots, and hook files are parsed as unknown/legacy and
remain readable, exportable, and visibly marked. Legacy hook artifacts do not
satisfy provenance or automated evidence gates. They may be pruned according
to the same bounded retention policy after safe no-follow inspection. New
writers emit only the versioned schema. Keep old parser entry points tolerant
for existing logs, but require callers to handle the typed legacy class.

## Acceptance evidence mapped to slices

- Canonical scope codec tests prove versioned round-trip and fail-closed legacy
  handling.
- Resolver tests prove canonical path aliases share identity while distinct
  repository/worktree generations do not, including non-UTF-8 inputs and
  detached or unsupported inspection states.
- Pure projection tests prove all three modes and synthetic display/digest
  collisions cannot mix worktrees; panel tests prove visible, copied, exported,
  counted, and navigated rows agree.
- Ring, text, JSON, crash report, and bundle tests prove identity survives each
  persistence boundary without message-token ambiguity.
- Hook tests use two separate child processes with a barrier to allocate the
  same event concurrently and assert distinct complete manifests, no
  interleaved body, owner-only permissions, bounded paths, and no-follow
  behavior. Deep paths and synthetic name collisions must either yield a
  bounded artifact or a surfaced typed persistence error.
- Retention tests exercise count, age, aggregate bytes, active reservations,
  symlink substitution, and legacy files under the same pinned-directory
  operations.

## Dependencies and limits

THE-516's primitives are present on the audited branch, but the diagnostic
consumer seam must expose a canonical worktree ID for every supported
registered-worktree state. The implementation's first slice owns any minimal
accessor/constructor needed for that; it does not redefine THE-516 identity
semantics. The existing `fsperm::PrivateDir` operations provide a starting
point for owner-only and no-follow work. Each target platform must be checked
for equivalent relative exclusive-create and atomic-finalization behavior;
unsupported operations fail closed. THE-119 still owns copying evidence out of
the Muse case directory before cleanup, and this change cannot prove that
external collector behavior.
