## ADDED Requirements

### Requirement: Automatic collection verifies local ownership

Automatic merged-worktree collection SHALL verify registered local linked
checkout identity, common repository, branch tip and current target ancestry
before any lifecycle side effect. Unknown or inconsistent evidence SHALL refuse.

#### Scenario: A global queue contains unrelated worktrees

- **WHEN** expiry collection runs for one repository and target
- **THEN** foreign, main, unknown, remote or mismatched paths remain untouched
- **AND** their retry records remain and are not reported as collected.

#### Scenario: A forced sweep sees held rows from several repositories

- **WHEN** a forced sweep runs while the global queue contains held rows for the same target
- **THEN** it reports only rows whose recorded enqueue repository matches the swept repository
- **AND** rows without recorded repository identity are reported as informational unknowns.

### Requirement: Automatic removal preserves uncertain user work

Automatic removal SHALL use no force or recursive fallback and SHALL revalidate
after hooks/teardown. Dirty, untracked, ignored, unreadable, filter-driven or
hidden-index state SHALL prevent automatic removal.

#### Scenario: State changes while cleanup is preparing

- **WHEN** a branch, repository identity or cleanliness check changes
- **THEN** automatic cleanup refuses and retains its retry record.

#### Scenario: Registry decoding fails after an authorized hook

- **WHEN** the worktree registry initially decodes successfully but a second
  connection corrupts a decoder field after the pre-destroy hook starts
- **THEN** revalidation SHALL refuse physical removal and retain the queue,
  worktree contents and branch refs
- **AND** the already authorized hook effect remains observable; refusal does
  not claim to undo a hook that has already run.

### Requirement: Selected landed identity remains authoritative

Automatic cleanup and asynchronous panel clearing SHALL compare the complete
originally selected landed row before consuming it. Missing, requeued, reassigned
or refinalized observations SHALL revoke that selection. This is a comparison of
observed values; same-value ABA that restores every observed field is outside
this guarantee unless a durable generation is separately implemented.

#### Scenario: Only the recorded result changes after selection

- **WHEN** another connection changes the result OID to a different real commit
  while leaving the selected row's status and other fields unchanged
- **THEN** stale automatic cleanup SHALL refuse before lifecycle hooks or removal
- **AND** asynchronous clearing SHALL preserve the row and count zero deletions.

### Requirement: Automatic collection retains branches until ref-type proof exists

Automatic collection SHALL NOT mutate source, target or other branch refs.
When physical removal succeeds but branch deletion was requested, it SHALL
retain a typed queue hold without changing the original landing timestamp and
report that automatic cleanup cannot atomically prove direct source and target
ref identity.

#### Scenario: A source or target becomes a symbolic ref

- **WHEN** a source or target ref is replaced by a same-OID symbolic ref
- **THEN** automatic cleanup does not delete the symbolic ref or its referent.

#### Scenario: Reconciliation sees a held worktree already removed

- **WHEN** generic cache pruning or a later sweep observes the absent worktree
- **THEN** the recognized landed hold survives until explicit queue dismissal
- **AND** it is not counted as newly collected or cleared.
- **AND** subsequent sweeps report the hold without repeating cleanup.

#### Scenario: Landed identity derivation is refused

- **WHEN** a non-forced sweep cannot derive the missing landed commit identity
- **THEN** it records the refusal in the cleanup retry back-off
- **AND** subsequent sweeps report the deferral informationally until it is due.
- **AND** the informational deferral is emitted once per retry window.

### Requirement: Collection reports actual outcomes

Only verified physical removal SHALL be reported as collected. Refusal, dirty
state and partial bookkeeping failure SHALL be distinguishable and SHALL not
silently discard retry records.

#### Scenario: Removal cannot acquire a claim or Git refuses

- **WHEN** an automatic collection attempt cannot complete verified removal
- **THEN** the worktree is not counted as collected and its queue row remains.
- **AND** the refusal class and bounded retry deadline remain durable without
  changing the landed status, result identity or landing timestamp.
- **AND** a claim loser may advance only retry metadata; an active cleanup
  owner continues to validate the same landed row identity and consumes the
  latest retry marker when writing a branch-retained hold.
- **AND** after the claim is released and the retry is due, a later sweep can
  verify and complete collection.

#### Scenario: Immediate remove or detach cleanup fails

- **WHEN** the post-land `remove` or `detach` action cannot complete
- **THEN** its intended action and refusal class are persisted with bounded
  retry timing, independently of the landed status and result identity.
- **AND** a later sweep resumes that recorded action after its retry is due.
- **AND** `move` continues to retain its worktree and is never admitted as a
  cleanup retry.

#### Scenario: Bookkeeping resumes after the checkout is physically removed

- **WHEN** removal succeeds but registry or persisted-layout cleanup fails
- **THEN** the landed evidence remains available for reconciliation by its
  recorded enqueue repository identity, even when the checkout path is absent.
- **AND** reconciliation removes stale registry and layout state only while
  the original landed row still matches and the path remains absent.
- **AND** it does not repeat hooks, physical removal or cleanup against a path
  that has since been reused.
