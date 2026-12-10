# Sandbox

## MODIFIED Requirements

### Requirement: VPS envs have no checkpoint semantics; speed comes from baked images

VPS providers SHALL have no checkpoint/suspend capability. The provisioning
plan SHALL skip checkpoint steps, and warm-pool spares SHALL be destroyed,
never recycled in place, when stale or surplus. `thegn env image-bake` SHALL
build the speed substitute by running the repo-independent provisioning
prefix on a throwaway source, quiescing it, and creating a reusable snapshot.
The source SHALL be destroyed after baking; a snapshot template SHALL be
published only after the snapshot is verified complete and retained and the
exact source generation is positively absent under the same authenticated
provider authority.

Each bake SHALL persist an operation id and generation, provider authority,
authenticated account/controller ownership, source resource generation,
capacity reservation, desired image/spec digest, provisioning closure, and
stage before any billable request. It SHALL retain the immutable vendor
instance id, create request identity, provider action ids, verified snapshot
id, stage attempts, primary and cleanup errors, and a non-clearable source
cleanup obligation whenever a source may exist. A generic `creating` or
`ready` VPS registry record MUST NOT be treated as proof that a bake source
should remain live. Unknown, partial, malformed, unauthorized, or unreadable
provider inventory and operation state MUST preserve cleanup-pending status
and reservation. Bake and cleanup errors SHALL both remain machine-readable.

#### Scenario: Stale VPS pool spares destroy instead of recycling

- **WHEN** a VPS warm-pool spare ages past the idle ceiling
- **THEN** the lifecycle destroys it (no restore-in-place path exists)

#### Scenario: image-bake never leaks its throwaway instance

- **WHEN** `thegn env image-bake` finishes successfully or with an error
- **THEN** the source is destroyed, and only a verified, retained snapshot is
  published as a template after authoritative source absence is proven

#### Scenario: Snapshot is verified but source cleanup is incomplete

- **WHEN** the snapshot is verified complete and retained but source deletion
  or authoritative absence verification fails
- **THEN** the command exits nonzero, keeps the snapshot and cleanup obligation,
  reports the operation id and cleanup error, and schedules retry

#### Scenario: Create response is lost after provider acceptance

- **WHEN** the provider accepts source creation but the response is lost
- **THEN** resume reconciles the original request/generation and does not issue
  a second create

#### Scenario: Successful bake

- **WHEN** the source scripts have terminated, the snapshot is terminal-ready
  and bound to the exact source/spec, and authoritative inventory proves the
  source generation absent
- **THEN** the command publishes the snapshot id and exits successfully

## ADDED Requirements

### Requirement: Bake reconciliation owns cleanup and retry across process restarts

The reaper SHALL process incomplete bake operation records before generic VPS
orphan/lifetime rules. It MUST retry deletion of an operation-owned live
`creating` or `ready` source and MUST NOT use generic ledger presence as a
reason to keep that source alive. It MUST verify exact account, controller,
authority, and resource generation before every destructive request. A failed,
unknown, partial, or conflicting ownership proof MUST quarantine the operation
without clearing its cleanup obligation or reservation.

#### Scenario: Reaper finds a live ready bake source

- **WHEN** a restart leaves an incomplete bake with a live `ready` source row
- **THEN** the reaper recognizes the operation cleanup obligation and retries
  deletion under its recorded authority

#### Scenario: Ownership inventory is unknown

- **WHEN** provider inventory or account/controller authentication is
  unavailable
- **THEN** the reaper keeps the operation and reservation pending and performs
  no destructive action

### Requirement: Bake retries reconcile provider actions before repeating effects

Before retrying a create or snapshot request whose response may have been lost,
the stage driver SHALL query its immutable request/action identity or a
complete generation-bound provider inventory. It MUST NOT issue a duplicate
create or snapshot while the prior outcome is ambiguous. Snapshot publication
MUST prove terminal readiness and exact source/spec ownership. A malformed or
unknown shutdown state MUST NOT mean that the source is stopped. If a provider
cannot return an action-bound output id, publication requires a proof that the
before/after inventory contains exactly one output owned by this operation.

#### Scenario: Snapshot action succeeds without an image id

- **WHEN** a provider action reports success but no exact image can be found
  or bound to its source/spec
- **THEN** the operation remains pending or fails explicitly without
  publishing an unrelated or pre-existing image

#### Scenario: Shutdown response is malformed

- **WHEN** shutdown polling is malformed, missing, or reports the source still
  running
- **THEN** the snapshot stage does not start

### Requirement: Bake scripts cannot outlive their stage ownership

The bake stage driver SHALL own bounded local and remote process trees for
provisioning scripts. Timeout, cancellation, or controller restart MUST stop
or continue reconciling those trees before poweroff, snapshot, or source
deletion proceeds. Cancellation SHALL request cleanup and MUST NOT clear the
source cleanup obligation.

#### Scenario: Script cancellation races snapshot preparation

- **WHEN** cancellation arrives while a provisioning process tree may still be
  mutating the source
- **THEN** poweroff and snapshot wait until the owned tree is confirmed
  terminated, and the source remains cleanup-pending until absence is proven

### Requirement: Incomplete bake resources remain visible and costed

CLI status, doctor, and provider cost/capacity reporting SHALL expose
incomplete operation ids, stages, source and snapshot identities, retained
snapshots, reserved or unresolved cost, last primary and cleanup errors, and
next retry. These views SHALL derive from the durable operation and ownership
records, not from resource-name heuristics.

#### Scenario: Cleanup is pending while provider inventory is unavailable

- **WHEN** an operation has a possible live source and inventory cannot be
  read
- **THEN** status and cost reporting continue to include its unresolved source
  cost and cleanup-pending state
