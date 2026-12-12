## ADDED Requirements

### Requirement: Zone choices and workspace assignment are available through control API

The control API SHALL expose the configured zones and the selected
repository's current zone, and SHALL allow an authorized caller to assign or
clear that repository's zone. Assignment MUST resolve a worktree to its main
repository root, recheck the target zone and current membership in the same
database transaction as the write, and refuse any policy-widening change
unless `confirm_widen` is true. A caller dismissing the normal zone picker or
its confirmation MUST perform no request and no write.

#### Scenario: Picker lists available zones and current assignment

- **WHEN** the native client requests zones for a repository
- **THEN** the reply contains the configured zone choices and that repository's current zone, if any

#### Scenario: Assignment applies the selection shown by the normal picker

- **WHEN** a caller assigns a zone and the change only tightens policy
- **THEN** the daemon persists the membership and returns the repository and resulting zone

#### Scenario: Widening requires confirmation

- **WHEN** a caller clears a zone or moves from one zone to another without `confirm_widen: true`
- **THEN** the daemon refuses the write and leaves the existing membership unchanged

#### Scenario: Picker cancellation is a no-op

- **WHEN** the user dismisses the zone picker or its cancel-default widening confirmation
- **THEN** the client sends no assignment request and the TUI and control API continue to report the same membership
