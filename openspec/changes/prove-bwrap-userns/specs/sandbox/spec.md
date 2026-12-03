# Sandbox backend availability

## ADDED Requirements

### Requirement: Prove local bwrap user namespace support

The system SHALL select local bwrap only after a bounded probe successfully
creates the namespaces required by the sandbox. An unavailable, denied, timed
out, or unknown probe SHALL make bwrap unavailable. A successful result SHALL
be memoized for the process; a negative result SHALL be re-probed after 30
seconds. Constructing configuration or a backend list SHALL NOT run the probe.

#### Scenario: AppArmor denies Ubuntu user namespaces

- **WHEN** bwrap is installed but AppArmor denies unprivileged user namespaces
- **THEN** bwrap is unavailable and doctor reports the profile remedy, rootless
  Podman, or a lower isolation floor

#### Scenario: The host denies the bwrap uid map

- **WHEN** bwrap reports `setting up uid map: Permission denied`
- **THEN** bwrap is unavailable and doctor reports that user namespaces are
  blocked by host or container policy and names rootless Podman as an alternative

#### Scenario: Host permits required namespaces

- **WHEN** the bounded bwrap probe exits successfully
- **THEN** local backend selection may report bwrap available
