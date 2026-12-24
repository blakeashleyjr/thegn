## ADDED Requirements

### Requirement: The config schema is published

`docs/api/config-v1.json` SHALL hold the JSON schema that `thegn config schema`
prints, and a snapshot test SHALL fail when the two differ. The published
schema MUST NOT depend on the environment that generated it, and it MUST list
every accepted alias of an enumerated value. `config/config.toml.example` and
`config/starter.toml` SHALL name the published schema in a `#:schema` line, and
the lint gate SHALL validate both files against the committed schema without
network access.

#### Scenario: A config change without a regenerated schema

- **WHEN** a config field changes and `docs/api/config-v1.json` is not regenerated
- **THEN** the snapshot test fails and names the regeneration command

#### Scenario: An alias is a valid value

- **WHEN** a config sets an enumerated key to an accepted alias
- **THEN** a generic validator using the published schema accepts it

#### Scenario: The example disagrees with the schema

- **WHEN** the example sets a key to a value the schema rejects
- **THEN** the lint gate fails and names the file
