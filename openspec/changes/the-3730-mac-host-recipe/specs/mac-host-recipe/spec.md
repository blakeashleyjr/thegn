# Mac host recipe

## ADDED Requirements

### Requirement: Supervised per-user launchd agent

The Mac host recipe SHALL install `thegn serve --no-pair-url --bind HOST:PORT`
as a per-user LaunchAgent in the user's `gui/<uid>` domain with `RunAtLoad`
and `KeepAlive` set, a restart throttle, an owner-only umask, a dedicated state
directory (`XDG_STATE_HOME`) and config directory (`THEGN_CONFIG_DIR`) of mode
0700, and stdout and stderr log paths under `~/Library/Logs/thegn-serve`. The
recipe SHALL NOT change the serve contract.

#### Scenario: Agent survives a restart

- **WHEN** the server process exits while the agent is loaded
- **THEN** launchd starts it again after the throttle interval

#### Scenario: Agent returns after reboot

- **WHEN** the Mac reboots and the serving user logs in, automatically or by hand
- **THEN** launchd starts the agent without manual steps

### Requirement: Health bind stays on loopback or the tailnet

The recipe renderer SHALL accept a bind only on a loopback address or, with an
explicit plaintext opt-in, a tailnet address (`100.64.0.0/10` or
`fd7a:115c:a1e0::/48`), and SHALL refuse LAN and wildcard binds. The smoke
script SHALL fail when the running server listens outside those ranges.

#### Scenario: A LAN bind is refused

- **WHEN** the operator renders the agent with a LAN or wildcard bind
- **THEN** rendering fails and no plist is written

### Requirement: Seal key in the login Keychain

The install step SHALL store a random seal key in the login Keychain under
service `thegn-seal`, trusted for `/usr/bin/security`, without placing the key
on any command line, and SHALL write a starter config selecting
`[secrets].key_source = "keychain:ACCOUNT"`. Upgrades SHALL keep the existing
key and config.

#### Scenario: Sealed store unlocks headlessly

- **WHEN** the smoke script runs `thegn secret seal` with the agent's
  environment after install or upgrade
- **THEN** the store unlocks with the login Keychain key without a prompt
