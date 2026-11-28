## ADDED Requirements

### Requirement: Native provider pane network admission

Until native provider exec carries a launch-time attestation for the effective
egress policy, the host SHALL refuse to open a native pane when the effective
sandbox requests `network = "none"` or has active hostname allow/block rules.
The refusal SHALL happen before the provider exec session is opened and before
credentials or account uploads are sent. A provider-managed pane SHALL remain
reported by doctor and isolation-floor reporting as
`provider-managed (unverified)`, never as a passed isolation floor. Adding that
status to the visible pane label is tracked separately in this change's tasks.

#### Scenario: Native pane requests offline networking

- **WHEN** a provider-native pane resolves `network = "none"`
- **THEN** the pane refuses before opening provider exec or forwarding
  credentials

#### Scenario: Native pane requests hostname filtering

- **WHEN** a provider-native pane resolves active `network_allow` or
  `network_block` rules
- **THEN** the pane refuses before opening provider exec or forwarding
  credentials
