# Update notice Specification

## Purpose

Describe how stable releases notify users of newer public releases without
making startup or rendering depend on network availability.

## Requirements

### Requirement: Check and present newer stable releases

Stable builds SHALL check the latest public GitHub release at most once per day
in the background, cache the result in the state directory, and fail silently
when the network is unavailable. The request SHALL have a five-second timeout
that covers request and response-body reads, and SHALL NOT delay startup or the
first rendered frame. Stable builds SHALL enable checks by default. The check
SHALL be disabled by `[update] check = false`; `THEGN_UPDATE_CHECK=false` SHALL
be a final opt-out even over `--set update.check=true`. Otherwise precedence
SHALL be defaults, file/profile, environment, then CLI `--set`; in particular,
`THEGN_UPDATE_CHECK=true` overrides a file opt-out, while `--set` takes
precedence over environment `true`. Dev-channel builds SHALL skip by default
unless config, environment or CLI explicitly enables checking. The TUI SHALL
apply config changes after restart. `thegn doctor` SHALL synchronously refresh
the same cache when checking is enabled. The client SHALL make exactly one
direct GET to the documented endpoint: redirects, retries and system proxies
SHALL be disabled. The request SHALL have no body and SHALL send exactly
`Host`, `Accept: */*` and `User-Agent: thegn/<version>`; no account credentials,
cookies, proxy authorization or other application data SHALL be sent. Invalid
response bodies or release tags SHALL be ignored without replacing a previous
valid release. When a release is newer than the running version, the statusbar
SHALL show a dismissible notice and `thegn doctor` SHALL report the version and
an install-appropriate upgrade command.

#### Scenario: Newer release is available

- **WHEN** a stable build receives a newer release tag
- **THEN** the statusbar shows an update notice and doctor reports its version
  and upgrade command

#### Scenario: Network is unavailable

- **WHEN** the release endpoint cannot be reached
- **THEN** startup and rendering continue without an error notice

#### Scenario: User disables checks or runs a dev build

- **WHEN** the resolved `[update] check` value is `false`, or
  `THEGN_UPDATE_CHECK=false`, or the
  channel is dev with no explicit enablement
- **THEN** no release request is made

#### Scenario: Environment opt-out overrides CLI enablement

- **WHEN** `THEGN_UPDATE_CHECK=false` and `--set update.check=true`
- **THEN** no release request is made by startup or doctor, even if config enables it

#### Scenario: Endpoint stalls or returns malformed JSON

- **WHEN** the release endpoint stalls or returns a non-release body
- **THEN** the first frame is not delayed and no error notice is shown
