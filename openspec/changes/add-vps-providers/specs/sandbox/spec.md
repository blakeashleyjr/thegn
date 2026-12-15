# Sandbox

## ADDED Requirements

### Requirement: A commodity VPS can serve as a managed sandbox provider

thegn SHALL support commodity-VPS vendors (Hetzner Cloud first) as managed
sandbox providers: an `[env.<name>.provider]` with a VPS kind SHALL create the
instance via the vendor's REST API (cloud-init user-data, the managed ssh key,
and thegn identity labels), wait until it is reachable over ssh, and run the
standard provisioning pipeline over an ssh exec/files transport that satisfies
the provider `files` capability. Panes and control-plane git/fs reads MUST
attach through a `thegn vps-ssh <name> --` self-bridge (the default
control/interactive prefix when no `exec_command` is configured) — no vendor
CLI is required. Secrets MUST NOT appear on any command line (host or remote);
provisioning env rides the ssh transport's stdin.

#### Scenario: Provisioning a VPS env yields an interactive pane

- **WHEN** a worktree resolves to a VPS provider env with its API token set and
  is provisioned
- **THEN** an instance is created via the vendor API with the managed key and
  thegn labels, the provisioning pipeline runs over ssh, and the pane
  attaches through the `vps-ssh` self-bridge

#### Scenario: The self-bridge is the default exec prefix

- **WHEN** a VPS provider env has no `exec_command` configured
- **THEN** the placement's control and interactive prefixes are the
  `thegn vps-ssh <resolved-id> --` self-bridge, and chrome git/fs reads and
  the persisted worktree location route through it

#### Scenario: A stale instance IP self-heals

- **WHEN** the attach bridge finds no usable ledger record for an instance
- **THEN** it re-resolves the IP via the vendor API and re-persists the record

### Requirement: VPS instances are leak-safe by construction

thegn SHALL write an intent record to the local instance ledger **before**
the create API call and finalize it (instance id, IP) after; every destroy
SHALL retry transient vendor errors and clear the record. A label-scoped reaper
(instances labeled as thegn-managed **and** created by this host) SHALL only
use labels as candidate locators. Lifecycle lookup, attach, stop, snapshot,
and destroy SHALL require the exact provider account, controller generation,
and immutable provider object id recorded locally. Failed reads, ambiguous
candidates, and changed objects fail closed; a same-name successor is never
retargeted for deletion. The reaper drops ledger records with no live instance
only after a complete provider inventory, and enforces the env's
`max_lifetime_secs` ceiling. Creates MUST be refused beyond the env's
`max_instances` cap (default 5).

#### Scenario: A lost create response is reconciled from its durable intent

- **WHEN** the create POST may have succeeded but its response was lost
- **THEN** a later lifecycle attempt reads the persisted request identity and
  recovers only one exact object whose authenticated account, controller and
  object generation, request identity, immutable ID, and policy all match
- **AND** failed inventory or ambiguous evidence retains the intent and
  quarantines every candidate without issuing another create or a delete

#### Scenario: Another host's instances are never reaped

- **WHEN** two thegn hosts share one vendor account
- **THEN** host labels only locate candidates, while authenticated account,
  controller generation, exact immutable ID, and worktree policy authorize
  lifecycle consideration

#### Scenario: The instance cap refuses runaway creates

- **WHEN** the ledger already holds `max_instances` managed instances
- **THEN** a further create fails with an actionable error instead of minting
  another billing instance

## MODIFIED Requirements

#### Scenario: A same-name successor is not deleted

- **WHEN** the provider replaces an instance after the local record was
  written, and the replacement reuses its name or labels
- **THEN** lifecycle operations revalidate the recorded generation immediately
  before mutation and retain the record when the object changed

### Requirement: VPS envs have no checkpoint semantics; speed comes from baked images

Because a stopped VPS still bills, thegn SHALL NOT expose
checkpoint/suspend semantics for VPS providers: the provider's `checkpoints`
capability is absent, the provisioning plan's checkpoint step is skipped, and
warm-pool spares (which record no checkpoint) MUST be destroyed — never
recycled in place — when stale or surplus. `thegn env image-bake` SHALL
build the speed substitute: a throwaway instance runs the repo-independent
provisioning prefix (Nix, direnv; docker via first-boot cloud-init), is
snapshotted and destroyed. The snapshot template is printed only after the
snapshot is verified complete and retained and authoritative inventory proves
the exact source generation absent under the bound provider authority. If
cleanup cannot be verified, the snapshot remains retained, cleanup stays
pending, and the command fails without publishing the template.

#### Scenario: Stale VPS pool spares destroy instead of recycling

- **WHEN** a VPS warm-pool spare ages past the idle ceiling
- **THEN** the lifecycle destroys it (no restore-in-place path exists)

#### Scenario: image-bake publishes only after terminal cleanup

- **WHEN** `thegn env image-bake` finishes with verified snapshot readiness
  and source absence
- **THEN** the source is destroyed and the snapshot template line is printed
  for the env config

#### Scenario: Cleanup remains pending after snapshot verification

- **WHEN** the snapshot is verified and retained but source absence cannot be
  proven
- **THEN** the command fails, retains the snapshot and cleanup obligation, and
  does not print a template line
