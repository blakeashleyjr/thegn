## ADDED Requirements

### Requirement: Connection actions are value-free and exact-targeted

The Connections action contract SHALL carry only the selected provider,
account, client, owner, permission scope, and action kind. It MUST NOT carry a
credential value. Confirmation and dispatch SHALL identify one exact inventory
target, and dispatch SHALL reject a changed identity, owner, or scope.

#### Scenario: A selected action shows identity and scope

- **WHEN** a supported action is confirmed for an inventory identity
- **THEN** the confirmation contains that identity and the complete permission scope
- **AND** its summary is suitable for display before dispatch

#### Scenario: A stale or ambiguous selection fails closed

- **WHEN** the selected identity is absent, changed, or appears more than once
- **THEN** confirmation or dispatch refuses the action without invoking an owner

### Requirement: Supported actions use the configured owner

Reconnect, credential replacement, disconnect, grant, and revoke SHALL be
dispatched only through the configured provider or policy owner selected by the
target. Unsupported actions and unavailable or denying owners SHALL return an
explainable error without invoking another owner.

#### Scenario: Provider and policy actions route separately

- **WHEN** a supported action is dispatched for a provider-owned or policy-owned target
- **THEN** only the matching configured owner adapter receives the value-free confirmation
