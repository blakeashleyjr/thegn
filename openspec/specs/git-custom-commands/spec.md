# git-custom-commands Specification

## Purpose

Custom Git commands run user-configured argv or shell templates against the selected repository object, and repository-controlled values stay inert arguments.

## Requirements

### Requirement: Repository values remain inert command arguments

Custom Git commands SHALL compile into typed argument data or validated shell text before dispatch. Argument templates SHALL keep each value in its original argument. Shell templates with placeholders SHALL require explicit safe policy admission and SHALL reject unsupported or ambiguous contexts before execution. Missing values, invalid paths/filters and NUL SHALL fail closed.

#### Scenario: Hostile commit subject

- **WHEN** a selected subject contains quotes, newlines, backticks, redirections or command substitutions
- **THEN** safe expansion passes it as one argument and executes no embedded shell syntax

#### Scenario: Legacy or quoted placeholder

- **WHEN** a shell template omits its migration policy or embeds a placeholder in a quote, assignment or unsupported shell context
- **THEN** validation identifies the command field and invocation refuses without discarding unrelated configuration

### Requirement: Execution preserves template admission

Popup, discarded-output and terminal modes SHALL consume the same admitted command type. Local, SSH and managed-provider projections SHALL preserve argument boundaries. Diagnostics SHALL omit expanded values. Raw expansion SHALL require both a conspicuous unsafe policy and an explicit dangerous filter.

Custom Git command validation SHALL require `timeout_secs` to be in the range
`1..=86400` for popup and discarded-output commands. Terminal commands SHALL
ignore `timeout_secs`, because terminal execution is not timed.

Custom Git command menu keys SHALL warn when configured as `j`, `k` or `q`,
case-insensitively, because those keys move the menu selection or cancel it.
The command SHALL remain available through Enter, with the conflicting menu
hotkey omitted.

#### Scenario: Raw expansion without policy

- **WHEN** a dangerous raw filter is used under safe policy
- **THEN** compilation refuses before any process is started

#### Scenario: Timeout range applies only to captured output

- **WHEN** a popup or discarded-output command has `timeout_secs` outside
  `1..=86400`
- **THEN** validation rejects the command
- **WHEN** a terminal command has any `timeout_secs` value
- **THEN** validation ignores that value and validates the command normally

#### Scenario: Reserved custom command menu key

- **WHEN** a custom command uses `j`, `k` or `q` as its menu key in any case
- **THEN** config validation warns about the reserved key and the menu keeps
  the row available through Enter without assigning that hotkey
