## ADDED Requirements

### Requirement: Linux sandbox probing is a read-scoped CLI capability

The capability catalog SHALL include `sandbox.probe` with required scope `read` and surface `Cli` only. It MUST be listed in `cli_control_caps()`.

#### Scenario: CLI coverage includes sandbox probe

- **WHEN** the capability catalog and CLI control capability table are inspected
- **THEN** `sandbox.probe` is present with read scope and the `Cli` surface only

#### Scenario: Other surfaces do not expose the probe

- **WHEN** catalog projections are checked for `sandbox.probe`
- **THEN** it is absent from HTTP, gRPC, MCP, and Plugin surfaces
