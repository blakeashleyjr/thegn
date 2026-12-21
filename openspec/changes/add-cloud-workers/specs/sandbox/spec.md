# Sandbox

## ADDED Requirements

### Requirement: Cloud worker environments remain gated until live graduation

Claude Cloud `agent-only` environments SHALL remain available on dev and SHALL
be removed by the stable channel clamp while `Feature::CloudWorkers` remains
experimental. Graduation requires the Claude Cloud adapter and two green live
runs on different days on the owner's account.

#### Scenario: Stable config hides a Claude Cloud environment pending proof

- **WHEN** a stable binary loads an `agent-only` environment configured with
  `provider = "claude-cloud"`
- **THEN** the environment is removed by the cloud-worker channel clamp

#### Scenario: Dev config keeps a Claude Cloud environment

- **WHEN** a dev binary loads an `agent-only` environment configured with
  `provider = "claude-cloud"`
- **THEN** the environment remains in the loaded configuration

### Requirement: Agent-only placements refuse shell transport

Thegn SHALL represent providers that accept worker requests but expose no shell
as `Placement::AgentOnly { provider, environment }`. Any operation that requires exec, a
PTY, SSH, or port forwarding MUST refuse before side effects with the shared
message: “`<env>` runs cloud workers only; use `thegn worker spawn --env <env>`”.

#### Scenario: Opening a shell pane in an agent-only environment

- **WHEN** a shell pane is requested for an agent-only environment
- **THEN** no process is spawned and the canonical refusal message is shown

#### Scenario: A host operation requires transport

- **WHEN** exec, SSH, sync, port-forward, devcontainer, mise activation, or a
  Job requests a shell transport for an agent-only environment
- **THEN** the operation returns the same refusal before performing I/O
