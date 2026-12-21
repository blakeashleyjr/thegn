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

### Requirement: The daemon lists and applies connection actions

`bindings.list` SHALL list each account and agent-access target with its owner,
permission scope and all five actions, each supported or carrying the reason it
is not. Building the list MUST NOT contact a provider and MUST NOT include a
credential value, URL or credential path. `connections.act` SHALL require the
admin scope, SHALL accept no credential field, and SHALL rebuild the inventory
and recheck the named identity, owner and scope before its owner runs. Provider
credential homes SHALL be resolved and ownership checked by the account owner,
and removal SHALL be relative to the verified directory handle. Agent grants
SHALL recheck authentication and launch policy under the policy mutation lock.
Issue reconnect SHALL be available only for providers that implement credential
verification.

#### Scenario: Disconnect targets one managed account

- **WHEN** disconnect is confirmed for one thegn-managed coding-agent account
- **THEN** only that account's login is removed and sibling accounts stay signed in

#### Scenario: An unmanaged credential home is left alone

- **WHEN** disconnect is requested for an account whose credential home thegn does not manage
- **THEN** the request is refused with the row's reason and the login is unchanged

#### Scenario: A tracker that denies access fails closed

- **WHEN** reconnect is confirmed and the tracker answers authentication failure or permission denial
- **THEN** the action is reported as denied without quoting the tracker's answer

#### Scenario: A revoke for a binding that moved clears nothing

- **WHEN** a revoke confirmed for one account arrives after another account was bound
- **THEN** it is refused and the current binding is unchanged

#### Scenario: A managed home changes before disconnect

- **WHEN** the exact account home is relocated, unsafe, or no longer owned when disconnect runs
- **THEN** the action is refused and any marker in the foreign home remains untouched

#### Scenario: A global choice remains after a local revoke

- **WHEN** workspace and global pointers both select the same account
- **THEN** the workspace revoke is unavailable with the inherited global effect explained

### Requirement: The native client confirms identity and scope first

The native Connections view SHALL list unsupported actions with their reasons
rather than hiding them. Choosing an action SHALL first show the provider,
account, client, owner and permission scope and send nothing; only a second
nonrepeat activation of the same target SHALL send it, and any other key or
selection change SHALL withdraw it. The confirmation SHALL be exposed to
assistive technology. A refusal SHALL be shown in place.

#### Scenario: The first Enter sends nothing

- **WHEN** the user presses Enter on a supported action
- **THEN** the view shows the selected identity and scope and no request is sent
- **AND** a second Enter sends exactly that target
