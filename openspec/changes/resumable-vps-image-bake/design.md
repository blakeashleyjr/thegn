# Design: resumable VPS image-bake transaction

## Current behavior verified in this tree

`crates/thegn-host/src/cmd/env_image.rs` creates a provider-safe random bake
name, runs create/provision/poweroff/snapshot, then destroys and polls the
provider inventory for absence. `bake_outcome` returns an error if either bake
or cleanup fails. These are synchronous command-local facts; no durable bake
operation is reopened after restart. The random name is a resource name, not a
stable transaction generation or provider idempotency key.

`crates/thegn-svc/src/vps/mod.rs` writes a generic `creating` record before
server creation and finalizes it as `ready`; its fields do not encode a bake
stage or mandatory terminal cleanup. `crates/thegn-host/src/vps_reaper.rs`
recognizes bake names with unfinalized records and quarantines them rather than
deleting from a generic row. A live finalized record is also not an orphan.

Some snapshot correctness work is already present. `poweroff` only succeeds
when `parse_power_state` yields `Some(false)`. Hetzner snapshot creation stores
the response action/image ids in the active call, polls the action, then polls
the image to `available` and checks the source server. DigitalOcean captures
the pre-action snapshot id set, polls the typed action, and accepts exactly one
new id. These proofs are not persisted across a lost response or restart, and
the shutdown/snapshot calls have no durable transaction stage around them.

## Operation record and authority

The operation store is the authority for an image-bake transaction. Its key is
an unpredictable operation id plus a monotonically unique generation, and its
immutable scope binds provider kind, canonical API authority, authenticated
account/controller identity, source resource generation, image/spec digest,
provisioning closure, and the upstream spend reservation. The provider's
vendor instance id and create request/idempotency identity are recorded as soon
as they are known. A local name is only a lookup hint and never authorizes
mutation or deletion by itself.

Persist an intent and reserve capacity before any provider billable request.
Transitions use compare-and-swap or an equivalent exclusive claim, validate
the expected previous stage and generation, and durably record timestamps,
attempt counts, action ids, snapshot ids, primary errors, cleanup errors, and
retry deadlines. Corrupt, unreadable, stale-generation, or conflicting records
quarantine the operation and spend reservation; they do not trigger a new
create or destructive action. The cleanup obligation is monotonic once a
source may exist and cannot be cleared by user cancellation or a successful
snapshot.

## Stages and retry rules

The operation moves through `reserved`, `create-pending`, `source-ready`,
`scripts-running`, `source-quiescing`, `snapshot-pending`,
`snapshot-verifying`, `source-delete-pending`, then one of `complete`,
`failed-clean`, or `cleanup-pending`. The persisted source and snapshot action
identities make each transition resumable. An outcome that is unknown after a
transport error remains pending until queried under the exact bound authority.

For create, retry first queries by provider idempotency/request identity or
lists by the unique reserved generation label. It may issue another POST only
when the provider contract proves the earlier request was rejected or absent
and the same reservation/generation remains active. For snapshot, persist a
pre-POST request marker and action identity before polling and reconcile it
after response loss. A one-image inventory difference is insufficient when a
concurrent image may be visible while this operation's image is delayed.
Accept an output only when it is bound to this request/action, or when a
terminal-ready image has an operation-specific identity under the bound
authority. If the provider cannot supply that proof, keep publication pending
and record the provider dependency; do not issue a second snapshot. Retain
stale or duplicate outputs until ownership and retention rules prove they are
safe to delete.

Shutdown accepts only a positively parsed stopped state. Snapshot publication
requires terminal provider readiness, exact source generation and image/spec
digest ownership, and an immutable snapshot id. The operation first retains
that id; cleanup of duplicates or stale outputs is a separate ownership-checked
step. The command prints a template only after source absence is positively
verified. Provider list/auth/store failures and unknown inventory preserve the
cleanup obligation and reservation.

## Reconciliation, scripts, and surfaces

The host reaper scans operation records before generic VPS orphan/lifetime
logic. It cleans up only records whose authenticated account, controller, API
authority, source generation, and reservation all match. It never infers that a
live source is safe because a generic registry row says `ready`. Incomplete
`ready` records can also describe an active bake: the CLI's live claim and
process identity fence takeover, and cancellation/generic expiry use the same
ownership decision. A reaper may take over only an abandoned claim whose
process is proven stopped or absent. `cleanup-pending` is retryable. A missing
operation record, identity mismatch, or incomplete inventory is quarantined;
no foreign resource is deleted.

Bake subprocess execution uses the bounded process-tree contract from THE-251.
The stage driver persists `scripts-running` and a recoverable process identity
before launch and records exit, timeout, or cancellation. It must confirm the
entire owned local/remote tree has stopped before poweroff, snapshot, or
deletion can advance. Cancellation requests stop work and enter source
cleanup; it does not waive cleanup. When remote process termination cannot be
proven, keep cleanup pending and track the missing proof under THE-251.

CLI `status`, `resume`, and `cancel` operate on the stable operation id and
generation. Status reports stages, source/snapshot identities, last primary
and cleanup errors, next retry, reservation, accumulated retained snapshots,
and unresolved active cost. Doctor/UI consume the same structured operation
view rather than reconstructing state from VPS names.

## Mergeable implementation slices

Tasks are ordered by data ownership and safety dependencies. Each slice remains
small and lands with its own focused acceptance tests; provider-live evidence
is a final gate, not a substitute for deterministic tests. Provider authority,
capacity, snapshot ownership, process-tree and immutable-image prerequisites
must land from THE-438, THE-524, THE-439, THE-442, THE-251, THE-156, and
THE-525 before their respective consumers.
