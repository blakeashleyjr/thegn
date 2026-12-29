# Lead

## ADDED Requirements

### Requirement: The Lead is set up from inside the app

When the Lead jump key is pressed or its sidebar row is clicked and `[lead]` is absent, or the Lead
is not logged in (its private home has `.credentials.json` or, on macOS, its Claude Code Keychain
item), or the daemon's Lead listener is not up, thegn SHALL open a guided setup instead
of opening the Lead. The
setup SHALL check bubblewrap, preview the `[lead]` and `[daemon] enabled` lines before writing them with
the config writer, confirm before restarting the daemon, run the agent and MCP logins by running
`thegn lead login` in a thegn pane, and offer a reset that removes `[lead]`. Only claude SHALL be offered as the Lead's agent.

#### Scenario: Unconfigured jump

- **WHEN** the jump key is pressed with no `[lead]`
- **THEN** the setup menu opens and no Lead terminal is created

#### Scenario: Resume

- **WHEN** the setup is interrupted and the jump key is pressed again
- **THEN** the step shown is derived from the effective config and host state, not remembered state

#### Scenario: Login tab exits

- **WHEN** the login tab the setup opened exits
- **THEN** setup probes the login again and shows the next step without a key press
- **AND** when no login was saved it says so and offers the login tab again

#### Scenario: Config cannot be edited in place

- **WHEN** the config step is reached and `config.toml` is a link or read-only, or the write is
  refused as read-only
- **THEN** setup shows the exact TOML to add where the file is generated and a "check again" row
- **AND** it does not edit the file

#### Scenario: Config comes from another layer

- **WHEN** the effective config already names the agent and enables the daemon and the preview, but
  the user config file does not state them
- **THEN** the config step is skipped

#### Scenario: Resume with a delimiter in the configured Claude agent name

- **WHEN** `[lead] agent` names a configured Claude agent whose name contains `;` or `|`, and
  the daemon's Lead listener is not up
- **THEN** setup preserves that agent name in its menu rows and offers the daemon restart path
- **AND** the ready step can still reset the Lead config

#### Scenario: Stable channel

- **WHEN** the running channel is stable
- **THEN** the setup describes the Lead as a preview, writes `[lead] preview = true` with the rest
  of the config, and continues to the daemon restart with no relaunch step

#### Scenario: Login command with quoted program path

- **WHEN** the Lead's configured Claude command begins with a quoted executable path containing spaces
- **THEN** login and sandbox admission resolve that complete path as the program
- **AND** a command beginning with a `NAME=value` assignment is refused

#### Scenario: Login seeds missing Claude state

- **WHEN** the login writes `.credentials.json` and `.claude.json` in its temporary directory
- **AND** the Lead's private home has no `.claude.json`
- **THEN** both files are copied into the private home
- **AND** an existing `.claude.json` in the private home is preserved

#### Scenario: Login installs a macOS Keychain credential

- **WHEN** Claude Code writes its login credential to the Keychain for the temporary login config dir
- **THEN** login copies the credential into the Lead's private harness home
- **AND** setup and doctor recognise a Keychain credential for that harness home when the file is absent

#### Scenario: MCP login ignores the operator's working directory

- **WHEN** `thegn lead login --mcp <server>` runs from a directory holding a project `.npmrc`,
  `node_modules/.bin` or `pyproject.toml`
- **THEN** the server's configured argv runs from the login's fresh temporary directory, never the
  operator's working directory

#### Scenario: Lead hides portable standard-profile credentials and account-home secret files

- **WHEN** the Lead launches and `~/.aws`, `~/.kube`, `~/.docker/config.json` or another
  entry in the portable credential list that every `standard` pane hides exists
- **THEN** each is masked inside the Lead sandbox
- **AND** a `file:~/...` secret reference is masked at the account home as well as at `$HOME`

#### Scenario: MCP config publication fails during prepare

- **WHEN** Lead MCP prepare mints a pairing and cannot publish its config file
- **THEN** prepare revokes the pairing minted by that call
- **AND** any newer pairing for the same label remains live

### Requirement: Lead readiness is probed truthfully and off the event loop

The Lead jump key SHALL perform no file, process or network I/O on the event loop. Hydration workers
SHALL cache the readiness facts of a configured Lead, and only while `[lead]` is configured. The jump
SHALL open a Lead that valid, recent cached facts call ready, and SHALL otherwise probe on a worker
and decide on that answer. A probe SHALL be tied to the config it read: a result probed before a
config reload or setup change SHALL be probed again rather than acted on, and a jump key pressed
while its probe is pending SHALL join it. The facts SHALL come from the admitted effective config (a
config that startup or reload refuses, such as a final link, SHALL be reported as such, never
replaced by defaults). The setup and the doctor SHALL decide the listener from the same source: it
counts as up only when this state directory's verified daemon reports that Lead listener, the
published address (read without following links, bounded) is that address, and it answers. A login
SHALL count when the private home's credentials file (read bounded, regular files only) holds one,
or, on macOS with keychain access allowed, when the keychain holds the item for that same home. A
keychain answer the user gave SHALL be what the effective config says before setup counts the config
as written, and an explicit `macos_keychain` in any layer is a recorded answer. The login and daemon
stop that setup runs SHALL carry its `--config` and `--set` values. On macOS the temporary keychain
item SHALL be removed only after the login was installed.

#### Scenario: Stale listener address

- **WHEN** the control address file exists and no daemon is running
- **THEN** the listener reads as not up

#### Scenario: Another service at the stale address

- **WHEN** the daemon runs without a Lead listener and an unrelated service answers at the published
  address
- **THEN** the listener reads as not up

#### Scenario: Probe overtaken by a config change

- **WHEN** a readiness probe finishes after a config reload that began after it
- **THEN** its result is not delivered as current and the probe runs again

#### Scenario: Keychain login

- **WHEN** the Lead's login exists only as the keychain item for its private home
- **THEN** the Lead reads as logged in

#### Scenario: Jump with nothing cached

- **WHEN** the jump key is pressed before any readiness facts are cached
- **THEN** a worker probes them and the jump is decided on its answer

### Requirement: Stable keeps an explicitly set-up Lead

On the stable channel the config clamp SHALL keep `[lead]` only when `[lead] preview = true`, and
SHALL still remove a `[lead]` without it. Panes and the daemon stop the flow starts SHALL NOT force
`THEGN_CHANNEL=dev`, and the doctor SHALL accept a stable daemon for a preview Lead.

#### Scenario: Marker present

- **WHEN** a stable build loads a config with `[lead] preview = true`
- **THEN** `[lead]` stays configured and the doctor channel check passes

#### Scenario: Marker absent

- **WHEN** a stable build loads a config with `[lead]` and no `preview`
- **THEN** `[lead]` is clamped off as before

### Requirement: Entry points, inline checks and a counted restart

The sidebar SHALL show a "Lead — set up" row, on both channels, while no `[lead]` is configured, and
the welcome tour's agents chapter SHALL offer a key that leaves the tour and opens the same flow.
The flow SHALL run the Lead checks in a background task and show the report in its last step, and
its restart confirm SHALL state how many live daemon sessions would end.

#### Scenario: Setup row

- **WHEN** no `[lead]` is configured and the sidebar row is activated
- **THEN** the setup flow opens and no Lead terminal is created

#### Scenario: Click the Lead row while setup is needed

- **WHEN** the Lead row is clicked while `[lead]` is absent or the Lead is not ready
- **THEN** the guided setup opens instead of activating a project worktree

#### Scenario: Activate a configured Lead row by keyboard

- **WHEN** the user presses Enter on a configured Lead sidebar row
- **THEN** the row uses the Lead readiness path and opens setup when the Lead is unavailable

#### Scenario: Counted restart

- **WHEN** the user chooses to restart the daemon with 3 live sessions
- **THEN** the confirm says 3 live daemon sessions would end before anything is stopped

### Requirement: Lead startup failures remain readable and recoverable

The Lead startup screen SHALL wrap the complete failure detail at narrow widths in a fixed reserve
after the step rows, so the remaining step rows keep their positions as the cursor advances. A
cold-switch panel load SHALL replace its skeleton with panel content or an explicit error and retry
instruction;
it SHALL NOT leave a skeleton after its worker exits without a panel result.
Jumping to an existing Lead whose listener is unavailable SHALL open the setup flow, which offers
the documented daemon restart path. Confirming SHALL run `thegn daemon stop` off the event loop,
wait for the stop to finish, and reopen the Lead so its next attach starts a daemon with the
listener.
When the current channel or host prerequisites prevent launch, the sidebar Lead entry SHALL show a
one-line reason and route to setup rather than launching a failing Lead.

#### Scenario: Narrow startup error

- **WHEN** the Lead startup screen has a failure message wider than its subline at a narrow terminal
- **THEN** the complete message, including its recovery instructions, is
  wrapped in the reserved detail rows

#### Scenario: Panel hydration fails

- **WHEN** a cold-switch panel worker cannot load the selected path or database
- **THEN** the panel replaces its skeleton with an error and tells the user how to retry

#### Scenario: Existing Lead lost its listener

- **WHEN** the user jumps to an existing Lead whose daemon has no Lead listener
- **THEN** the setup flow offers to restart the daemon and retry the Lead

#### Scenario: Restart retries Lead

- **WHEN** the user confirms restart from the setup flow
- **THEN** the UI waits for `thegn daemon stop` to finish and reopens the Lead

#### Scenario: Lead launch is unavailable

- **WHEN** the current channel or host lacks a Lead requirement
- **THEN** the sidebar entry shows the reason and opens setup instead of launching Lead
