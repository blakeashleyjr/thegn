## MODIFIED Requirements

### Requirement: The perf harness isolates agent homes and disables token scans

The perf harness SHALL redirect provider-specific agent home variables into
its temporary tree and SHALL disable usage token rollups in its default config.
An opt-in token-rollup run MAY enable them explicitly with
`TG_PERF_TOKEN_ROLLUPS=1`.

#### Scenario: Ambient agent-home variables are set

- **WHEN** the perf harness starts with `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, or
  another supported agent-home variable inherited from the caller
- **THEN** each variable points inside the harness temporary directory
- **AND** no usage scan reads transcripts from the caller's home

#### Scenario: Default idle measurement starts

- **WHEN** the perf harness writes its default configuration
- **THEN** `[usage] token_rollups` is false

#### Scenario: Token rollup measurement is requested

- **WHEN** `TG_PERF_TOKEN_ROLLUPS=1` is set for a perf run
- **THEN** `[usage] token_rollups` is true and the harness can measure that work
