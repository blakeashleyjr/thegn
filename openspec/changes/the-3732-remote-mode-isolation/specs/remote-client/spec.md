# Remote client

## ADDED Requirements

### Requirement: A remote terminal UI leaves the local machine alone

When the launch selects a remote server (`--connect`, `THEGN_CONNECT`, or the
`THEGN_CONTROL_ADDR` alias), the terminal UI SHALL NOT open the local state
database, launch `git`, or launch a forge tool. The decision SHALL be made
before configuration admission. The UI SHALL NOT start local model hydration,
the refresh ticker, the database writer, glyph scans, pull request or CI
pollers, or the startup heal, and SHALL NOT start the plugin host, at launch or
on a config reload.

The one-time brand migration is the exception. It runs before the decision, so a
remote launch on a machine that still has legacy roots renames them. Skipping it
would let the client root create the new state directory and block the
migration on a later local launch.

A local database open, git launch or forge launch in remote mode SHALL be
counted. A build with debug assertions SHALL panic at the call site; a release
build SHALL warn once per kind and continue.

#### Scenario: Attach to a server

- **WHEN** the UI attaches to a running `thegn serve` with an empty local state
  directory
- **THEN** no local database is created and no local git or forge process runs
- **AND** the only local state written is logs and the client root, apart from
  the brand migration of legacy roots

#### Scenario: Config reload on a remote client

- **WHEN** the configuration changes in a way that restarts plugins while the UI
  is attached to a server
- **THEN** no local plugin is started

#### Scenario: Local launch is unchanged

- **WHEN** the UI starts without a remote selection
- **THEN** every local subsystem runs and nothing is counted as forbidden

### Requirement: The credential audit writer opens no database at launch

The credential audit writer SHALL open the state database when the first audit
row arrives, not when the process starts. In remote mode it SHALL discard rows
and open nothing.

#### Scenario: First launch with a fresh state directory

- **WHEN** a command creates the state database for the first time
- **THEN** the audit writer does not open it while the schema is being created

### Requirement: Per-server client root

A remote client SHALL keep its own preferences under
`$XDG_STATE_HOME/thegn/clients/<daemon_id>/`, where the server's id is reduced
to one safe path component. It SHALL write nothing there before the server has
sent its id. A document saved there earlier SHALL replace the defaults the
client started with.

#### Scenario: Hostile server id

- **WHEN** a server names itself `../../etc`
- **THEN** the client root is still a direct child of `clients/`

### Requirement: Zones declare their remote source

Every zone SHALL declare whether a remote client draws it from the server's view
stream, owns it locally, or cannot draw it yet. A zone that cannot be drawn yet
SHALL show `not available on a remote server yet (<issue>)`. The set of such
zones SHALL be pinned in a list that only shrinks.

#### Scenario: Server content and placeholders

- **WHEN** a remote client is connected
- **THEN** the sidebar shows the server's worktrees under their projects, built
  from the view stream alone
- **AND** the panel and the center show the placeholder

#### Scenario: A zone starts streaming

- **WHEN** a pinned zone changes to the stream source and its line stays in the
  list
- **THEN** the check fails and says to delete the line

### Requirement: Remote input is fail-closed

In remote mode the UI SHALL run only actions that need no local session,
database or repository. Any other action SHALL do nothing except show the
placeholder message in the status bar. Mouse and paste input SHALL be ignored.

#### Scenario: New worktree on a remote server

- **WHEN** the user presses the new-worktree key in remote mode
- **THEN** no wizard opens and the status bar shows the placeholder message

### Requirement: Pairing preset for the terminal UI

`thegn pair new --preset tui` SHALL mint a code with the scopes
`read,write,git,exec` and every fixed user-level view topic, and SHALL NOT grant
`admin`. `--allow-topic` SHALL add to the preset's topics. `--preset` together
with `--scope` SHALL fail. Without either flag the scope SHALL stay `read`.

#### Scenario: Preset with an explicit scope

- **WHEN** a user runs `thegn pair new --preset tui --scope read`
- **THEN** the command fails with
  `--preset tui sets the scopes itself; drop --scope`
