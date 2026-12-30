## ADDED Requirements

### Requirement: Compositor uses its explicit scoped control origin

When both `THEGN_CONTROL_ADDR` and `THEGN_CONTROL_TOKEN` are present and
non-empty, the compositor SHALL route daemon-backed panes and attach-on-open
probes through that TCP control origin. Failure to reach or use the selected
origin SHALL NOT trigger discovery or startup of a local admin daemon. The
credential SHALL remain in the compositor process and SHALL NOT be copied to
pane arguments, environment, or logs.

When the pair is absent or incomplete, the compositor SHALL retain its default
local daemon discovery and startup behavior.

#### Scenario: Explicit scoped origin reaches a loopback daemon

- **WHEN** the compositor selects a scoped control address served by a loopback
  daemon fixture
- **THEN** daemon-backed operations use that fixture and its scoped bearer token
- **AND** no local daemon socket is created

#### Scenario: No explicit origin keeps the local route

- **WHEN** neither a complete address/token pair nor a remote origin is set
- **THEN** the compositor retains the configured local daemon route

### Requirement: A selected remote server resolves new panes

When a remote control origin is selected, the compositor SHALL open new panes
through `launch.open` with only the launch-catalog id, the server's worktree and
the terminal size. The request SHALL NOT carry an argv, environment, secret
file path or parent session resolved on the client. The server SHALL compose
the command, sandbox, credentials and CPU cap from its own configuration.

A launch the server cannot express as one catalog entry and one pane SHALL be
refused with a visible reason and SHALL NOT open on the client instead.

#### Scenario: An agent pane uses the server's configuration

- **WHEN** the client and the server configure the same agent name with
  different commands and homes, and the user opens that agent with the server
  selected
- **THEN** the pane runs the server's command
- **AND** nothing of the client's command, environment or paths is sent

#### Scenario: A command resolved on the client is refused

- **WHEN** a pane would run a command resolved on the client while a server is
  selected
- **THEN** no session opens on the server and no process starts on the client
- **AND** the reason is shown

#### Scenario: A shell pane keeps the remembered agent

- **WHEN** a remote pane opens the `shell` entry in a worktree
- **THEN** the agent the server remembers for that worktree is unchanged

#### Scenario: The request itself is refused for a remote address

- **WHEN** the client builds the open for a launch it resolved and the control
  address is anything but the local socket
- **THEN** it returns the refusal and no request is built

### Requirement: Only the local owner vouches for its own launch preparation

The server SHALL honour `already_capped` and `secret_env_file_path` in an open
only from its local owner. For every other caller, whatever its scopes, the
server SHALL ignore `already_capped` and apply its own CPU cap, and SHALL refuse
an open that sets `secret_env_file_path` before anything starts. The rule SHALL
cover every route that accepts these fields, `actions.invoke` included.

#### Scenario: A remote peer claims its argv is already capped

- **WHEN** a paired remote peer opens a session with `already_capped: true`
- **THEN** the session opens with the server's CPU cap

#### Scenario: A remote peer names a secret file

- **WHEN** a paired remote peer opens a session with `secret_env_file_path`
- **THEN** the open is refused naming the field and no session starts

#### Scenario: The local compositor is unchanged

- **WHEN** the owner opens a session over the local socket with both fields
- **THEN** the argv is not capped twice and the file is adopted
