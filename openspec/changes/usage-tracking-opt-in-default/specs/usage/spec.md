## MODIFIED Requirements

### Requirement: Usage tracking is opt-in

`[usage] enabled` SHALL default to `false`, including in the stable channel and
the shipped example configuration. When disabled, opening the usage overlay
SHALL render the disabled state immediately and SHALL NOT schedule usage work.
Proxy budget notifications SHALL continue when the model proxy and its budget
are enabled, even when usage tracking is disabled, without gathering usage
accounts.

#### Scenario: Fresh stable configuration leaves usage idle

- **WHEN** a fresh configuration runs in the stable channel
- **THEN** usage gathering is disabled and makes no provider request or
  credential-file read

#### Scenario: Proxy budget alerts remain active with usage disabled

- **WHEN** usage tracking is disabled and the model proxy budget is enabled
- **THEN** periodic budget checks run without gathering account usage

#### Scenario: Disabled usage overlay opens immediately

- **WHEN** the usage overlay opens while usage tracking is disabled
- **THEN** it displays the disabled state without scheduling usage work

### Requirement: Live consent gates credential reads and requests

Claude and Antigravity credential files SHALL be read only when
`[usage] allow_network = true`. With live consent disabled, those providers
SHALL report consent-off without reading credentials or making a request.
Credential values and unvalidated provider header text SHALL NOT be written to
logs or included in debug bundles.

#### Scenario: Live consent is off

- **WHEN** usage is enabled but live consent is off
- **THEN** Claude and Antigravity report consent-off without reading tokens or
  contacting providers

#### Scenario: A debug bundle is created

- **WHEN** a usage credential file contains a sentinel token
- **THEN** the sentinel does not appear in logs or the debug bundle
