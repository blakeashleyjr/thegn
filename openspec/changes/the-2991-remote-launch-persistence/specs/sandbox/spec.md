# Sandbox — THE-2991 remote launch persistence delta

## ADDED Requirements

### Requirement: SSH panes refuse launch without persistence

An SSH pane SHALL start only when its configured transport can preserve the
pane: plain SSH requires usable `dtach`, and mosh requires an available
`mosh-server`. If mosh bootstrap fails and falls back to SSH, that fallback
SHALL require usable `dtach`. Otherwise the launch SHALL print an actionable
warning and exit with status 125 before running the backend command. Doctor
SHALL resolve named-host SSH environments through the same placement
configuration used by launch and warn when the configured transport has no
usable persistence tool.

#### Scenario: SSH fallback refuses without dtach

- **WHEN** mosh bootstrap fails and the remote host has neither a usable
  `mosh-server` nor `dtach`
- **THEN** the SSH fallback prints the persistence warning, exits with status
  125, and does not run the backend command

#### Scenario: Named-host SSH environment warns before refusal

- **WHEN** doctor probes an SSH environment bound to a named host with neither
  `dtach` nor an available `mosh-server` for its configured transport
- **THEN** its report includes the persistence refusal warning

#### Scenario: Probe accepts only a complete record

- **WHEN** the SSH probe receives banner text or an incomplete probe record
- **THEN** it does not report tool availability unless one complete marked
  record reports both `dtach` and `mosh-server`
