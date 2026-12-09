# AI Account Usage Specification

## Purpose

Defines the opt-in usage gauge and its credential and network boundaries.

## Requirements

### Requirement: Usage tracking is opt-in

`[usage] enabled` SHALL default to `false`, including in the stable channel.
When disabled, usage gathering and token rollups SHALL return without scanning
credential homes, reading credential files, making provider requests, or
scanning transcripts. An explicit `[usage] enabled = true` opts into local
usage gathering.

#### Scenario: Fresh stable configuration leaves usage idle

- **WHEN** a fresh configuration runs in the stable channel
- **THEN** usage gathering is disabled and makes no provider request or
  credential-file read

### Requirement: Live consent gates credential reads and requests

Claude and Antigravity credential files SHALL be read only when
`[usage] allow_network = true`. With live consent disabled, those providers
SHALL report consent-off without reading credentials or making a request.
Credential values SHALL NOT be written to logs or included in debug bundles.

#### Scenario: Live consent is off

- **WHEN** usage is enabled but live consent is off
- **THEN** Claude and Antigravity report consent-off without reading tokens or
  contacting providers

#### Scenario: A debug bundle is created

- **WHEN** a usage credential file contains a sentinel token
- **THEN** the sentinel does not appear in logs or the debug bundle
