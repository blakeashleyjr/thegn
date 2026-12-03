# Update notice Specification

## Purpose

Describe how stable releases notify users of newer public releases without
making startup or rendering depend on network availability.

## Requirements

### Requirement: Check and present newer stable releases

Stable builds SHALL check the latest public GitHub release at most once per day
in the background, cache the result in the state directory, and fail silently
when the network is unavailable. The request SHALL have a five-second timeout
and SHALL NOT delay startup or the first rendered frame. The check SHALL be
disabled by `[update] check = false` or `THEGN_UPDATE_CHECK=false`; the
environment setting overrides config when present. Dev-channel builds SHALL
skip it unless explicitly enabled in config or the environment. The request
SHALL be a bodyless GET with `Accept: */*` and `User-Agent: thegn/<version>`;
no account credentials or other application data SHALL be sent. Invalid
response bodies SHALL be ignored. When a release is newer than the running
version, the statusbar SHALL show a dismissible notice and `thegn doctor` SHALL
report the version and an install-appropriate upgrade command.

#### Scenario: Newer release is available

- **WHEN** a stable build receives a newer release tag
- **THEN** the statusbar shows an update notice and doctor reports its version
  and upgrade command

#### Scenario: Network is unavailable

- **WHEN** the release endpoint cannot be reached
- **THEN** startup and rendering continue without an error notice

#### Scenario: User disables checks or runs a dev build

- **WHEN** `[update] check = false` or `THEGN_UPDATE_CHECK=false`, or the
  channel is dev with no explicit enablement
- **THEN** no release request is made

#### Scenario: Environment disables checks

- **WHEN** `THEGN_UPDATE_CHECK=false`
- **THEN** no release request is made by startup or doctor, even if config enables it

#### Scenario: Endpoint stalls or returns malformed JSON

- **WHEN** the release endpoint stalls or returns a non-release body
- **THEN** the first frame is not delayed and no error notice is shown
