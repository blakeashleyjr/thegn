## ADDED Requirements

### Requirement: Connection inventory status is safe and attributable

A Connections inventory SHALL identify each provider account and client, its
acting identity, workspace and profile associations, and whether it is a native
account, harness-owned MCP connection, or Thegn MCP proxy. It MUST NOT contain
credential values. A verification record SHALL identify the exact account and
client, include its check time, and distinguish verified permissions,
authentication failure, insufficient permissions, network failure, and unknown
status. Displayed write access SHALL be backed by positively verified write
permission.

#### Scenario: Multiple accounts retain independent results

- **WHEN** two accounts use the same provider and only one is checked
- **THEN** the result and timestamp are attached to that account and client
- **AND** the other account remains unverified

#### Scenario: Read-only verification does not imply write access

- **WHEN** a provider confirms read permission but not write permission
- **THEN** the inventory reports read access only
- **AND** it does not imply that write actions are available

#### Scenario: Provider failures have distinct text labels

- **WHEN** verification fails or is inconclusive
- **THEN** the inventory distinguishes authentication, permission, network, and unknown outcomes in text
