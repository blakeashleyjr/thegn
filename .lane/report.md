# THE-2955 gate follow-up

## Clippy

- No clippy diagnostics were reported in the supplied gate output.

## Failing tests

All four failures had one cause: the new checks parsed complete TOML documents as `toml::Value`. With toml 0.8, the document parser is `toml::Table`; `toml::Value` parsing here fails at root table content before schema validation runs. Added `parse_toml_document` in `crates/thegn-core/tests/config_example.rs` to parse a `toml::Table` and wrap it as `toml::Value`, then used it for both help fences and inline fixtures.

- `configuration_help_toml_keys_exist_in_config_schema`: the first `[database]` fence could not parse as a document. Fixed via `parse_toml_document`.
- `configuration_help_schema_check_accepts_agent_env_maps`: the `[[agents]]` document could not parse as a document. Fixed via `parse_toml_document`.
- `configuration_help_schema_check_rejects_unknown_tables_and_nested_fields`: the `[sandbox.typo_table]` fixture could not parse as a document. Fixed via `parse_toml_document`; the unknown-path assertions remain unchanged.
- `configuration_help_hook_array_table_snippet_parses_and_matches_schema`: the `[hooks]` array fixture could not parse as a document. Fixed via `parse_toml_document`; the schema assertion remains unchanged.

## Verification and uncertainty

- `git diff --check` passed.
- No build, clippy, or test commands were run, per instruction.
- The integration gate should be rerun to confirm document parsing and schema-walker behavior together. No other gate errors were included in the supplied output.
