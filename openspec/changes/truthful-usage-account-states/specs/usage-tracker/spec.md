## ADDED Requirements

### Requirement: Usage account state names its cause

Each unavailable usage account SHALL carry a structured reason that
distinguishes disabled network consent, signed-out credentials, expired
sessions, rate limiting, unreachable endpoints, HTTP status, missing
installation, missing sessions, and other failures. The usage overlay SHALL
render actionable text for these reasons without exposing credential values.
Claude credentials with a past local expiry SHALL be classified as expired
without issuing a request. Missing Antigravity homes SHALL not create rows.

#### Scenario: Network consent is off

- **WHEN** live usage is disabled by `[usage] allow_network = false`
- **THEN** the account says live fetch is off and no request is sent

#### Scenario: A Claude session expired locally

- **WHEN** `expiresAt` is in the past
- **THEN** the account says the session expired and no request is sent

#### Scenario: A provider limits or rejects a request

- **WHEN** a usage request returns HTTP 429 or another non-success status
- **THEN** the reason preserves rate limiting and `Retry-After`, or the HTTP
  status, respectively

### Requirement: Usage identity uses readable labels

The usage overlay SHALL use readable plan, tier, and seat labels, collapse
whitespace in names, and identify the default Claude account from either its
home identity file or `$HOME/.claude.json`. An organization named
`<email>'s Organization` SHALL be presented as personal. Raw identity values
remain available on the account snapshot.

### Requirement: Usage overlay groups provider accounts

The usage overlay SHALL group accounts in `[usage] providers` order and sort
each provider's reporting accounts by peak usage descending. Each available
window SHALL show a 24-cell bar, a percentage, and its reset information. Stale
snapshots SHALL be dimmed and labelled with the age of their last successful
fetch. Empty discovery and disabled usage SHALL have distinct explanatory
states. When all discovered Claude accounts have `ConsentOff`, the overlay
SHALL replace their individual rows with one consent banner that explains that
Claude usage is not stored locally and names the network endpoint receiving the
saved token when consent is enabled.
