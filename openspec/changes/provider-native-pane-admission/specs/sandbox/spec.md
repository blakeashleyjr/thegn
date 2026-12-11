## ADDED Requirements

### Requirement: Native provider pane network admission

Native provider exec SHALL require a fresh launch-time attestation whose
immutable effective-policy identity matches the resolved sandbox policy before
it may honor required network isolation, hidden-home, or fail-closed floor
controls. A missing, stale, mismatched, or insufficient attestation SHALL
refuse before credentials or account exports are released. Hostname
allow/block rules remain refused until the provider contract can attest their
effective egress policy. A provider-managed placement SHALL never be reported as
a passed isolation floor. When doctor has no launch evidence, it SHALL report
the provider trust state as `provider-managed (unverified)`.

#### Scenario: Native pane requests offline networking without support

- **WHEN** a provider-native pane resolves `network = "none"`
- **THEN** the pane refuses before opening provider exec or forwarding
  credentials

#### Scenario: Native pane accepts a matching policy attestation

- **WHEN** a native provider reports the exact effective-policy identity and
  every required network, hidden-home, and floor control for the selected
  sandbox
- **THEN** the pane may proceed to credential authorization

#### Scenario: Native pane refuses a stale or mismatched attestation

- **WHEN** a native provider report is absent, names another effective policy,
  or lacks a required network, hidden-home, or floor control
- **THEN** the pane refuses before account exports or credential environment
  values are assembled

#### Scenario: Native pane requests hostname filtering

- **WHEN** a provider-native pane resolves active `network_allow` or
  `network_block` rules
- **THEN** the pane refuses before opening provider exec or forwarding
  credentials

### Requirement: Native provider pane trust label

The rendered border of a native provider pane SHALL show the host-owned
provider trust state before fitting the app-supplied title. A launch with a
matching, sufficient policy attestation SHALL show
`provider-managed (verified)`. A launch admitted without required attestation
evidence SHALL show `provider-managed (unverified)`. The trust state SHALL be
visible when the app-supplied title is too long to fit, and the pane's program
identity SHALL remain unchanged.

#### Scenario: Native pane has no required attestation evidence

- **WHEN** a native provider pane is admitted without a required launch-time
  attestation
- **THEN** its rendered border includes `provider-managed (unverified)` and
  retains its shell or agent program identity

#### Scenario: Native pane has a matching sufficient attestation

- **WHEN** a native provider pane is admitted with a matching, sufficient
  launch-time attestation
- **THEN** its rendered border includes `provider-managed (verified)` and
  retains its shell or agent program identity
