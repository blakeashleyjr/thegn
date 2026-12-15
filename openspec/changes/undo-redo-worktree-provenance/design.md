# Design: exact undo and redo event provenance

## Authority and identity

Every plan and reset is scoped to a canonical repository/worktree execution
identity supplied by the authority layer, not to `GitLoc::path()` or the
host-side path cache key. The identity distinguishes provider placements and
SSH authorities even when their in-environment path and commit objects match.
The mutation owner supplies a generation that changes when the retained
worktree or its relevant Git administration state is replaced. A caller must
hold and verify this owner across observation, reset, and recovery. Until the
THE-372 and THE-384 contracts support a route, that route remains unavailable
for undo/redo mutation.

## Event model and persistence

Replace `undo_marks` as the planner's source of truth with an append-oriented
event ledger. An event has a unique operation ID, canonical execution
identity, owning thegn session, operation direction (`undo` or `redo`), full
before and after object IDs, exact reflog selector plus event identity,
worktree generation, and monotonic per-identity sequence with wall-clock
timestamp for diagnostics. Direction is persisted at the operation boundary;
it is never reconstructed from mutable adjacent reflog rows. The schema also
records a pending intent and terminal outcome so a restart can distinguish
not-started, completed, failed-before-reset, and reset-outcome-unknown states.

The database migration retains legacy data only where its prior host key is
still unambiguous for the already-supported host worktree identity. It does
not fabricate event IDs, direction, selectors, or remote authority for legacy
SHA rows. Such rows are retired from planning and reported as legacy
unavailable provenance. A migration/read/corruption failure yields a typed
unavailable state; it never yields an empty event history.

## Mutation and crash protocol

Git refs and SQLite cannot be committed atomically together. Use a recoverable
write-ahead protocol within the generation-fenced mutation transaction:

1. Read and validate the current generation, exact HEAD object ID, and strict
   reflog boundary; verify the confirmed plan still names this state.
2. Durably record an operation intent with the before object ID, direction,
   operation ID, session, identity, generation, and expected selector/event
   boundary. If the intent cannot be committed, do not reset.
3. Execute the reset with compare-and-swap semantics against the planned
   generation and before state. Capture the resulting full object ID and the
   exact newly created reflog event while the owner is still held.
4. Durably commit the terminal event and intent outcome. If Git may have
   changed but this commit fails, report provenance unavailable and retain a
   recoverable pending record; do not say that the action is normally
   undoable.
5. On restart or the next owned operation, reconcile pending intents against
   the exact generation and reflog event. Promote only a unique exact match;
   otherwise leave history unavailable for that operation and require
   explicit recovery. Never guess based on matching target OIDs.

The transaction seam must cover local, SSH, and provider execution. A bridge
connection without a retained owner capability and generation check is not
mutation authority. A reset that cannot obtain a strict, collision-proof
reflog event identity remains unclassified and does not receive a successful
provenance result.

## Planning, confirmation, and history

The core planner consumes strict reflog records and typed ledger state. It
matches a Thegn event only when execution identity, generation, selector/event
identity, and full before/after object IDs agree. OID prefix matching is never
event identity. A reset with no unique matching Thegn event is a user action,
even if its target equals a prior Thegn target. Undo and redo cycles use the
persisted direction and event order, so repeated cycles to the same OIDs keep
their polarity.

The plan result carries the observed generation, HEAD, event boundary, chosen
action, and target. The confirmation retains this complete plan token. Apply
re-reads and verifies it under the mutation owner before writing intent; a
changed generation, HEAD, or selector boundary invalidates the confirmation
and requires a fresh plan. It must not silently apply a stale target.

History storage is bounded by live reflog chronology, not by deduplicating
targets or dropping the oldest N rows. A ledger event can be pruned only after
Git proves its corresponding reflog event is absent due to expiry/rotation and
no pending recovery references it. Reconciliation retains manual resets as
user actions, including resets to an OID also used by a Thegn event. Malformed,
truncated, ambiguous, or prefix-colliding reflog records never classify as
Thegn events.

The planner returns a typed unavailable/stale result for database failures,
invalid migrations, unresolved intents, or generation uncertainty. Host and
confirmation UI surface that state and do not offer a destructive plan from a
default mark set. No new action, keybind, zone, or panel is introduced; update
the existing undo/redo help text only if the surfaced recovery/unavailable
message changes what users need to do.

## Slice boundaries

Tasks are ordered so each implementation slice can land independently with
its own acceptance tests. Upstream authority, mutation, and reflog contracts
are prerequisites rather than duplicate implementations here. Until all
prerequisites for a slice exist, tests must assert fail-closed behavior at the
missing seam. The event schema and matching model land before host transaction
integration; UI and expiry reconciliation consume those stable typed models.

This change does not touch rendering composition or event-loop scheduling.
There is no new SQLite user_version number in this proposal; migration tasks
use `migrate_vNEXT` / `verify_vNEXT_schema`, and the integrator assigns the
version when the wave folds.
