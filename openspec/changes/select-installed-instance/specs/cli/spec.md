## MODIFIED Requirements

### Requirement: Select an installed instance

The CLI SHALL accept `thegn --instance stable|dev <command>` alongside the
existing global options before startup resolves configuration, migration or
daemon paths. It SHALL reject duplicate selectors before handoff, clear
inherited instance-routing and credential environment variables, set the
selected installation's config and state roots, preserve `XDG_RUNTIME_DIR`,
and preserve native command arguments without shell parsing. The resolver
SHALL use the host-supplied installation paths. `thegn instance env
stable|dev [--json] [--unset]` SHALL describe the same environment and redact
credential-like values. `thegn instance exec stable|dev -- <command...>` SHALL
run the first operand as the program, pass remaining operands unchanged, and
preserve the command's exit status. A selected command SHALL refuse a schema
mismatch before opening a migration path.

Every pane, agent, Lead and hook launch SHALL carry exactly the running
instance's environment. The launch environment SHALL be built from the curated
host allowlist with every instance routing variable removed (including from
the caller's overlay), then the daemon-owned launch context (session and socket
identity, worktree and hook context), then the instance's exports (state and
config roots, `PATH` led by the instance binary directory, `HOME`,
`THEGN_BIN` as an absolute path, and `THEGN_INSTANCE`). A remote or confining
launcher SHALL receive the scrubbed environment without instance exports. A
local shell, including behind wrappers such as `systemd-run` or `env`, SHALL
restore the exports and remove stale routing variables after its rc files run,
once per shell: a command invocation (`-c`, `-lc`) runs the restoration before
its script, interactive bash prepends it to any existing `PROMPT_COMMAND`, zsh
runs it at the first prompt and fish as an init command. The once-marker is
shell-local and safe under `set -u`.

#### Scenario: Pane rc resets state and PATH

- **WHEN** a dev pane's rc files export the stable `XDG_STATE_HOME` and a
  stable-first `PATH`
- **THEN** the shell restores the dev state root and a `PATH` that leads with the
  dev binary directory, so `thegn doctor --json` reports the dev instance and
  `command -v thegn` resolves to the dev binary

#### Scenario: Agent child environment

- **WHEN** an agent or Lead child is launched from a process carrying poisoned
  instance variables and arbitrary ambient variables
- **THEN** the child sees only the allowlisted infrastructure, the selected
  instance and the launch's own context, for both stable and dev

#### Scenario: Hook environment

- **WHEN** a repository hook runs from a dev instance
- **THEN** it sees the dev instance exports restored after its login shell,
  alongside the existing hook context and credential firewall

#### Scenario: Stable command from a dev shell

- **WHEN** a caller runs `thegn --profile work --instance stable api call
issues.list` with dev overrides in its environment
- **THEN** the stable binary sees stable config and state paths, and none of
  the inherited instance overrides or credentials

#### Scenario: Hook executes a command without a shell

- **WHEN** a hook runs `thegn instance exec stable -- git push`
- **THEN** git and its hooks receive the stable environment, preserve argv
  boundaries, and return the command's exit status unchanged

#### Scenario: Unix no-shell program lookup

- **WHEN** `thegn instance exec` runs a bare program name on Unix
- **THEN** it searches the child's `PATH` in order, treating an empty program as
  not found and skipping entries that are missing or not directories
- **AND** an explicitly empty `PATH` or empty element names the current
  directory, while a `PATH` absent from the effective environment searches
  `/bin:/usr/bin`
- **AND** a program containing `/` is executed as named and reports its own
  error, including `ENOTDIR`

#### Scenario: Unknown or uninstalled instance

- **WHEN** an unknown instance is selected or its binary is unavailable
- **THEN** the CLI exits with status 3 and reports known instance names or an
  installation hint

#### Scenario: Non-absolute PATH entries never select an installation

- **WHEN** `PATH` contains a relative or drive-rooted (non-absolute) entry that
  holds a `thegn` executable
- **THEN** discovery ignores that entry, falling back to the managed stable
  binary when no absolute PATH installation exists, and selects an absolute
  PATH installation when one is present

#### Scenario: Schema mismatch

- **WHEN** a selected instance's database schema does not match the selected
  binary's supported schema
- **THEN** the command reports the mismatch and leaves the database version
  unchanged
