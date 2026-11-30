## MODIFIED Requirements

### Requirement: Transcript token rollups stay out of startup

When `[usage] token_rollups` is enabled, the background transcript rollup SHALL
wait at least 60 seconds after the first usage gather before scanning and SHALL
remain separate from the per-account usage windows. Its existing opt-in default
and hourly refresh interval SHALL remain unchanged.

#### Scenario: Usage is gathered during startup

- **WHEN** a usage gather requests a transcript token rollup during the first
  minute after the initial gather
- **THEN** no transcript scan is scheduled
- **AND** per-account usage windows continue to refresh normally

#### Scenario: Startup delay has elapsed

- **WHEN** at least 60 seconds have passed after the first usage gather
- **THEN** the transcript rollup may run if the hourly refresh interval is due
