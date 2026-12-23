# Usage tracking default restoration

## MODIFIED Requirements

### Requirement: Usage tracking is enabled by default

`[usage] enabled` SHALL default to `true`, including in the stable channel and
the shipped example configuration. Fresh configurations SHALL gather local
usage data and show the statusbar gauge and Usage overlay. `[usage] allow_network`
SHALL remain `false` by default. With live consent off, the overlay SHALL show
one inline hint naming the `n` shortcut and `[usage] allow_network`, regardless
of whether visible live-provider rows are available. Hidden accounts SHALL NOT
affect whether the hint is shown. When `[usage] enabled = false`, usage gathering
and token rollups SHALL return without scanning credential homes, reading
credential files, making provider requests, or scanning transcripts. Proxy
budget notifications SHALL continue when the model proxy and its budget are
enabled, even when usage tracking is disabled, without gathering usage accounts.

#### Scenario: Fresh stable configuration gathers local usage

- **WHEN** a fresh configuration runs in the stable channel without a `[usage]` table
- **THEN** the statusbar gauge and Usage overlay are available with local-only data
- **AND** live provider fetching remains disabled

#### Scenario: Live fetch hint is independent of available account rows

- **WHEN** live consent is off and the Usage overlay is visible
- **THEN** one inline hint names `n` and `[usage] allow_network`
- **AND** the hint does not repeat as a toast

#### Scenario: Explicit opt-out leaves usage idle

- **WHEN** `[usage] enabled = false`
- **THEN** usage gathering makes no provider request, credential-file read, token rollup, or transcript scan

#### Scenario: Proxy budget alerts remain active with usage disabled

- **WHEN** usage tracking is disabled and the model proxy budget is enabled
- **THEN** periodic budget checks run without gathering usage accounts

#### Scenario: Disabled usage overlay opens immediately

- **WHEN** the usage overlay opens while usage tracking is disabled
- **THEN** it displays the disabled state without scheduling usage work

### Requirement: Live consent gates credential reads and requests

Claude and Antigravity credential files SHALL be read only when
`[usage] allow_network = true`. With live consent disabled, those providers
SHALL report consent-off without reading tokens or making a request. Credential
values and unvalidated provider header text SHALL NOT be written to logs or
included in debug bundles.

#### Scenario: Live consent is off

- **WHEN** usage is enabled but live consent is off
- **THEN** Claude and Antigravity report consent-off without reading tokens or
  contacting providers

#### Scenario: A debug bundle is created

- **WHEN** a usage credential file contains a sentinel token
- **THEN** the sentinel does not appear in logs or the debug bundle
