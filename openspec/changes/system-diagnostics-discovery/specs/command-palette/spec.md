### Requirement: System CLI names find their existing read-only sections

The command palette SHALL index `keys list`, `keys validate`, and `keys hints`
to the typed action that opens System → Keys, and `logs tail` and `logs count`
to the typed action that opens System → Logs. Selecting these results MUST
navigate to the existing in-process views and MUST NOT execute the CLI.

#### Scenario: Find keybindings from a CLI command name

- **WHEN** the user searches the palette for `keys validate`
- **THEN** the System keybindings action is selectable

#### Scenario: Find diagnostic logs from a CLI command name

- **WHEN** the user searches the palette for `logs tail`
- **THEN** the System diagnostic logs action is selectable
