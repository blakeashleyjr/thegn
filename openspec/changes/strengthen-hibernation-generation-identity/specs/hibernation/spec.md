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
