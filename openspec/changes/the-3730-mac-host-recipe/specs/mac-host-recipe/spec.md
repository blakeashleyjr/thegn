# Mac host recipe

## ADDED Requirements

### Requirement: Supervised per-user launchd agent

The Mac host recipe SHALL install `thegn serve --no-pair-url --bind HOST:PORT`
as a per-user LaunchAgent in the user's `gui/<uid>` domain with `RunAtLoad`
and `KeepAlive` set, a restart throttle, an owner-only umask, dedicated state
(`XDG_STATE_HOME`), config (`THEGN_CONFIG_DIR`) and app-home (`THEGN_DIR`)
directories of mode 0700, and stdout and stderr log paths under
`~/Library/Logs/thegn-serve`. The agent's `ProcessType` SHALL be `Standard`,
not `Background`, because the server hosts interactive panes, agents and
builds. The recipe SHALL NOT change the serve contract.

#### Scenario: Agent survives a restart

- **WHEN** the server process exits while the agent is loaded
- **THEN** launchd starts it again after the throttle interval

#### Scenario: Agent returns after reboot

- **WHEN** the Mac reboots and the serving user logs in, automatically or by hand
- **THEN** launchd starts the agent without manual steps

#### Scenario: Agent is not a background job

- **WHEN** the recipe renders the LaunchAgent plist
- **THEN** its `ProcessType` is `Standard`

### Requirement: Login session preflight

Install and upgrade SHALL check that the user's `gui/<uid>` launchd domain
exists, and install SHALL also check that the login Keychain is unlocked,
before creating or changing anything. A failed check SHALL exit non-zero with
instructions to log in at the screen or by Screen Sharing and to run
`security unlock-keychain`.

#### Scenario: Install over SSH without a GUI session

- **WHEN** the operator installs over SSH and the user has no GUI login session
- **THEN** the installer exits non-zero with that guidance and leaves no files behind

#### Scenario: Install over SSH with a locked Keychain

- **WHEN** the GUI session exists but the login Keychain is locked
- **THEN** the installer exits non-zero with that guidance and leaves no files behind

### Requirement: Health bind stays on loopback or the tailnet

The recipe renderer SHALL accept a bind only on a loopback address or, with an
explicit plaintext opt-in, a local interface address in the tailnet ranges
(`100.64.0.0/10` or `fd7a:115c:a1e0::/48`), and SHALL refuse LAN, wildcard,
hostname, scoped and non-core socket-address spellings. The smoke
script SHALL fail when the running server listens outside those ranges.

#### Scenario: A LAN bind is refused

- **WHEN** the operator renders the agent with a LAN or wildcard bind
- **THEN** rendering fails and no plist is written

### Requirement: Seal key in the login Keychain

The install step SHALL create (without replacing) a random seal key in the login Keychain under
service `thegn-seal`, trusted for `/usr/bin/security`, without placing the key
on any command line, and SHALL write a starter config selecting
`[secrets].key_source = "keychain:ACCOUNT"`. An inconclusive Keychain lookup
SHALL abort; a duplicate create race SHALL verify and reuse the item. Install
SHALL render both artifacts before provisioning and SHALL preserve an existing
config only when its key source agrees. Upgrades SHALL resolve omitted settings
from the installed config and agent. Until RT-48, upgrades and restart checks
SHALL be scheduled when no agents are running.

#### Scenario: Sealed store unlocks headlessly

- **WHEN** the smoke script runs `thegn secret seal` with the agent's
  environment after install or upgrade
- **THEN** the store unlocks with the login Keychain key without a prompt
