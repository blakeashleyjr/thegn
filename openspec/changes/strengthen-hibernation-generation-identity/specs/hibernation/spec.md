## ADDED Requirements

### Requirement: Hibernation generations have collision-resistant identities

Each hibernation capture SHALL include a cryptographically generated 128-bit
random value in its immutable snapshot id. Captures with the same HEAD and
second-level timestamp SHALL therefore address separate generations with
overwhelming probability.

#### Scenario: Same-second captures of the same HEAD

- **WHEN** two captures have the same HEAD and timestamp
- **THEN** each capture receives an independently generated 128-bit suffix
- **AND** each generation is published under its own immutable id

### Requirement: Snapshot authority is versioned and controller-scoped

The store authority SHALL include a version marker, the canonical repository
and worktree identities, the environment, and the controller database identity.
Restore SHALL NOT fall back to a legacy lossy prefix that cannot be attributed
to the current controller.

#### Scenario: Two controllers share a backend

- **WHEN** two controllers have matching repository slugs, worktree basenames,
  and environments
- **THEN** their snapshot authority prefixes SHALL differ
- **AND** retention and restore under either prefix SHALL not select the other
  controller's generations

### Requirement: Capture fails closed on incomplete artifact enumeration

The capture script SHALL report completion only after all required Git
enumeration, diff, archive, and artifact metadata steps succeed. An incomplete
report SHALL abort hibernation before the sandbox enters destruction.

#### Scenario: An artifact capture step fails

- **WHEN** Git enumeration, diff, archive creation, or artifact hashing fails
- **THEN** the host SHALL reject the capture report
- **AND** the live sandbox SHALL remain available
