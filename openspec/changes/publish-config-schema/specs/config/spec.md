## ADDED Requirements

### Requirement: The config schema is published

`docs/api/config-v1.json` SHALL hold the JSON schema that `thegn config schema`
prints, and a snapshot test SHALL fail when the two differ. The MCP
`thegn://config/schema` resource SHALL serve the same schema. The published
schema MUST NOT depend on the environment that generated it. For an enumerated
value it MUST list every canonical spelling and alias that strict validation
accepts, and MUST NOT list a reserved one. The schema compares spellings
literally; the trimming and case folding that thegn applies are outside it, and
the editor guidance SHALL say so. `config/config.toml.example` and
`config/starter.toml` SHALL name the published schema in a `#:schema` line, and
the lint gate SHALL validate both files against the committed schema without
network access.

#### Scenario: A config change without a regenerated schema

- **WHEN** a config field changes and `docs/api/config-v1.json` is not regenerated
- **THEN** the snapshot test fails and names the regeneration command

#### Scenario: An alias is a valid value

- **WHEN** a config sets an enumerated key to an accepted alias, spelled as listed
- **THEN** a generic validator using the published schema accepts it

#### Scenario: A reserved kind is not offered

- **WHEN** a config sets an enumerated key to a reserved kind or its alias
- **THEN** a generic validator using the published schema rejects it, as strict
  validation does

#### Scenario: An agent reads the schema over MCP

- **WHEN** an MCP client reads `thegn://config/schema`
- **THEN** it receives the schema that `thegn config schema` prints

#### Scenario: The example disagrees with the schema

- **WHEN** the example sets a key to a value the schema rejects
- **THEN** the lint gate fails and names the file

### Requirement: MCP config reads are redacted

The MCP docs router SHALL mask secrets in the config it serves, whether or not
its caller did. No MCP config read SHALL return a secret, including a dotted
key, a layer trace, and an error.

#### Scenario: A dotted key names a secret

- **WHEN** an MCP client calls `get_config` with the dotted key of a secret
- **THEN** the answer is the redaction placeholder

#### Scenario: The config source is invalid

- **WHEN** an MCP client calls `explain_config` and the config file cannot be
  parsed or violates the schema
- **THEN** the answer reports the refusal without quoting the file
