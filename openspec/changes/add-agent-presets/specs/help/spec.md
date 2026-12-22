## ADDED Requirements

### Requirement: Agent preset help explains preset configuration

The help corpus SHALL include an `agent-presets.md` page describing the agent preset schema, layering,
evidence, repository restrictions, and agent-home split. The page SHALL be registered through
`help::pages::SOURCES` and its metadata SHALL follow the help corpus rules.

#### Scenario: Agent preset help page is registered

- **WHEN** the help corpus is built
- **THEN** `agent-presets.md` is embedded from `docs/help/` and available to users

#### Scenario: Agent preset help describes security boundaries

- **WHEN** a user reads the agent preset help page
- **THEN** it explains which preset data is accepted, how evidence affects use, and which home paths are
  writable or read-only
