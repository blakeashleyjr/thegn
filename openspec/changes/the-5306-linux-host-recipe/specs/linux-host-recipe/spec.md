# Linux host recipe

## ADDED Requirements

### Requirement: Supervised system service

The Linux host recipe SHALL run `thegn serve --no-pair-url` as the user `thegn`
in a systemd system unit with `Restart=always`, `UMask=0077`, an open file
limit and a memory throttling limit. Its state and runtime directories SHALL
have mode 0700 and match `HOME`, `XDG_STATE_HOME` and `XDG_RUNTIME_DIR`. The
recipe SHALL NOT change the serve contract.

#### Scenario: Server exits

- **WHEN** the server process exits for any reason other than a requested stop
- **THEN** systemd starts it again after the restart delay

#### Scenario: Agent runs out of memory

- **WHEN** the kernel kills an agent in the service for lack of memory
- **THEN** the server and its other panes keep running

#### Scenario: Admin command

- **WHEN** an operator runs an admin command as the recipe documents
- **THEN** it runs as `thegn` with the service's `HOME`, `XDG_STATE_HOME`,
  `XDG_RUNTIME_DIR` and umask, and reaches the running server
