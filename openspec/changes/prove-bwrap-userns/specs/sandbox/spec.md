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

### Requirement: Explain local namespace backend launch failures

The system SHALL retain actionable local bwrap and systemd probe failures when
an explicit backend is unavailable, and SHALL return one typed launch halt
after an automatic backend chain is exhausted. The system SHALL continue to
select an eligible fallback and apply the configured isolation admission before
launching it. The systemd liveness probe SHALL run a bounded transient user
service using the same pty launch mode as the Systemd backend. Doctor SHALL
diagnose a missing user manager only when probe evidence identifies a bus or
user-manager failure, and SHALL keep missing executables and other probe
failures distinct.

#### Scenario: bwrap user namespace failure halts once

- **WHEN** a local bwrap probe reports a denied uid map or AppArmor restriction
  and no eligible fallback can satisfy the request
- **THEN** launch returns one typed halt naming the cause and an actionable fix
- **AND** it does not respawn a shell that exits with a generic launch error

#### Scenario: systemd user service probe succeeds

- **WHEN** `systemd-run --user` can start a bounded transient pty service
- **THEN** local systemd backend selection may report it available

#### Scenario: systemd user manager is unreachable

- **WHEN** the systemd probe reports a missing or unreachable user manager
- **THEN** doctor recommends starting the user manager or using another backend
- **AND** missing `systemd-run`, spawn failures, timeouts, and unrelated errors
  keep their distinct installation or generic probe remedies
