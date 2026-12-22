# Terminal Hosts

## MODIFIED Requirements

### Requirement: Connection kind drives the spawned process

A terminal's `kind` SHALL determine the spawned process: `local` drops into
`$HOME`, `ssh`/`mosh` exec the connection binary instead of `$SHELL`, and a
connector terminal SHALL use the selected connector's supervised exec or PTY
operation. Missing connection binaries or unavailable connector capabilities
SHALL degrade gracefully with an actionable error rather than crashing the
session.

#### Scenario: Remote terminal connects

- **WHEN** an `ssh` terminal is opened
- **THEN** the pane execs `ssh <connection>` rather than a local shell

#### Scenario: Registered SSH host keeps its connection settings

- **WHEN** the user creates a terminal from a registered SSH host
- **THEN** its SSH command carries the configured port, jump host, identity,
  ssh config, agent forwarding and extra arguments through to the pane

#### Scenario: Registered SSH arguments retain their boundaries

- **WHEN** a registered SSH host has an identity path, SSH config path or extra
  argument containing whitespace
- **THEN** the pane receives each configured value as one SSH argument

#### Scenario: Manual SSH name uses the connection target

- **WHEN** a manual SSH connection includes options or a remote command
- **THEN** the generated terminal name uses the first target after its options,
  not a later remote-command argument

#### Scenario: SSH option values do not become the terminal host

- **WHEN** a manual SSH or Mosh connection uses options with values, including
  grouped OpenSSH short options
- **THEN** the generated terminal name uses the destination host

#### Scenario: SSH jump host does not change terminal grouping

- **WHEN** terminals connect to the same host with and without SSH options
- **THEN** they share one sidebar host group whose label is the destination

#### Scenario: Connector terminal connects

- **WHEN** a terminal selects a configured connector placement
- **THEN** the pane uses that connector's exec or PTY operation and retains
  the connector's argument boundaries

#### Scenario: Missing connector capability

- **WHEN** the selected connector cannot provide the requested PTY or exec
  operation
- **THEN** the session reports the unavailable capability without crashing

#### Scenario: Missing connection binary

- **WHEN** the connection binary for a terminal is not installed
- **THEN** an error is shown rather than crashing the session
