# Merge Queue

## ADDED Requirements

### Requirement: Sealed merge gate

When `[merge_queue] gate_sandbox = "sealed"` (global, trusted-profile, or
trusted workspace configuration), thegn SHALL run `gate_setup_command`,
`gate_command` and `regenerate_command` inside the repo's sealed sandbox, with
network none, an allowlisted environment, and only the gate checkout and its
target dir writable. A trusted workspace overlay may raise `off` to `sealed`,
but repo-authored overlays cannot set this value. thegn MUST NOT run any of
these commands on the host in sealed mode.

#### Scenario: Sandbox cannot start

- **WHEN** the sealed sandbox is refused or fails to start
- **THEN** the gate verdict is an infrastructure error and the land asks for approval

#### Scenario: OCI backend is refused before provisioning

- **WHEN** sealed gate resolution selects Docker or Podman
- **THEN** the gate reports an actionable infrastructure refusal before ensuring the container or running its preflight
- **AND** it directs the user to configure a local bwrap backend or opt out of the sealed gate

#### Scenario: Gate needs the network

- **WHEN** a sealed gate needs a dependency download
- **THEN** the gate is red, its log starts "sandboxed gate (network: none)", and it never lands

### Requirement: Unattended drain and the fixer

An unattended drain SHALL NOT hand a red gate or a conflict to the fixer agent.

#### Scenario: Red gate in an unattended drain

- **WHEN** an unattended drain meets a red gate
- **THEN** the entry is left red for a human and the fixer agent is not started

#### Scenario: Conflict in an unattended drain

- **WHEN** an unattended drain meets a merge conflict
- **THEN** the entry is left conflicted for a human and the fixer agent is not started
