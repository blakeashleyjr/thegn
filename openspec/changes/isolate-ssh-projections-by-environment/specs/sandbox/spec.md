## ADDED Requirements

### Requirement: SSH projections are isolated by environment

For `sshfs` and `sync` data modes, thegn SHALL include the selected environment
name in the local projection mountpoint key and ownership identity. Different
environment names MUST NOT reuse the same local projection directory, even when
their SSH host and remote directory are equal.

#### Scenario: Same SSH target, different environments

- **WHEN** two named environments use the same SSH host and remote directory
- **THEN** their projection mountpoints and owner identities differ

#### Scenario: Same environment is recomputed

- **WHEN** the same environment and SSH target are resolved again
- **THEN** the projection mountpoint remains stable
