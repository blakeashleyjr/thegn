# Sandbox

## ADDED Requirements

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
