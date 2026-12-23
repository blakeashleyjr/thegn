# git-custom-commands Specification

## Purpose

Custom Git commands run user-configured argv or shell templates against the selected repository object, and repository-controlled values stay inert arguments.

## Requirements

### Requirement: Repository values remain inert command arguments

Custom Git commands SHALL compile into typed argument data or validated shell text before dispatch. Argument templates SHALL keep each value in its original argument. Shell templates with placeholders SHALL require explicit safe policy admission and SHALL reject unsupported or ambiguous contexts before execution. Missing values, invalid paths/filters and NUL SHALL fail closed.

Config writes MAY retain existing legacy command definitions while validating every added or edited definition. In shell templates with placeholders, carriage return and form feed SHALL NOT delimit safe words.

In argv and quoted shell expansion, a selected file path that begins an argument and starts with `-` SHALL be passed as `./<path>`, and a branch name or upstream that begins an argument and starts with `-` SHALL fail closed, so neither is read as an option; the explicit `dangerously_unquoted_shell` raw opt-in is unchanged. Free text (commit subject and author, stash message, prompt answers) SHALL be passed unchanged.

An empty commit id, branch name, upstream, selected file or worktree path SHALL count as a missing value. Free text (a commit subject or author, a stash message, a prompt answer) MAY be empty; in argv templates and safe shell templates it SHALL stay one argument. An explicitly unsafe raw unquoted shell expansion MAY drop an empty free-text value, because raw expansion keeps ordinary shell word splitting.

#### Scenario: Empty checked-out branch name

- **WHEN** a command references the checked-out branch name while the panel has no branch name to offer
- **THEN** compilation refuses instead of passing an empty argument

#### Scenario: Hostile commit subject

- **WHEN** a selected subject contains quotes, newlines, backticks, redirections or command substitutions
- **THEN** safe expansion passes it as one argument and executes no embedded shell syntax

#### Scenario: Selected file named like an option

- **WHEN** the selected file is `--output=x` and a template passes `{{.SelectedFile}}` as a whole argument
- **THEN** the program receives `./--output=x`, and the same value embedded after literal text is unchanged

#### Scenario: Legacy or quoted placeholder

- **WHEN** a shell template omits its migration policy or embeds a placeholder in a quote, assignment or unsupported shell context
- **THEN** validation identifies the command field and invocation refuses without discarding unrelated configuration

#### Scenario: Retained legacy command during a config repair

- **WHEN** a config write keeps an existing invalid legacy command while removing a sibling command
- **THEN** the retained definition does not block the write, and every newly added or edited definition is still validated

#### Scenario: CR or form feed beside a shell placeholder

- **WHEN** a shell template uses carriage return or form feed between a command word and a placeholder
- **THEN** validation rejects the template because those bytes do not safely delimit shell words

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
