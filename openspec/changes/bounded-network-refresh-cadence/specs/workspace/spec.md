## ADDED Requirements

### Requirement: Background network refreshes have an idle request budget

The host SHALL schedule tracker, My Work, PR, CI, and enabled usage refreshes
according to the documented activity and focus policy. Periodic tracker lists
SHALL run no more frequently than once every five minutes by default. Explicit
refresh requests MAY run sooner. Provider failures SHALL leave tracker cache
timestamps unchanged and SHALL be eligible for retry on the next admitted
pass. Existing CI, forge, and release error backoff SHALL be retained.

The user help SHALL document the aggregate default idle request budget across
the UI refresh paths and armed daemon producers, including the 60-second issue
cache TTL separately from polling intervals. It SHALL state request
deduplication scope and the cost of unchanged responses, including pagination
and multiple provider operations per pass.

Equivalent tracker requests MAY share results only when credentials, origin,
and filter/repository/query scope match. Usage request deduplication SHALL
happen before provider dispatch for equivalent credentials. Distinct scopes
and credentials SHALL remain isolated.

#### Scenario: Idle hour with configured tracker accounts

- **WHEN** the host remains idle for one hour with tracker accounts configured
- **THEN** periodic refreshes SHALL respect the documented idle admission
  policy and request bound
- **AND** equivalent account/filter requests across Issues, My Work, and an
  armed daemon tick SHALL be coalesced where their scopes match
- **AND** the measured provider call count SHALL remain within the documented
  aggregate idle budget

#### Scenario: Refocus resumes scheduled refreshes

- **WHEN** the terminal regains focus after scheduled refreshes were paused
- **THEN** periodic work SHALL resume without losing the next eligible slot

#### Scenario: Explicit tracker refresh bypasses the schedule

- **WHEN** the user explicitly requests a tracker refresh before the next
  periodic slot
- **THEN** the request MAY bypass the periodic cadence
- **AND** it SHALL not be discarded by scheduled-work admission or coalescing

#### Scenario: Provider failure can be retried

- **WHEN** a tracker list request fails
- **THEN** its cache timestamp SHALL remain unchanged
- **AND** the next eligible admitted pass SHALL be able to retry it

#### Scenario: Supported endpoints report unchanged data

- **WHEN** a supported endpoint returns an unchanged response, such as HTTP
  `304 Not Modified`
- **THEN** the host SHALL retain the cached result and update its validator
  state without replacing the result with an empty value
- **AND** the documented cost SHALL reflect any request and pagination still
  required by that endpoint
