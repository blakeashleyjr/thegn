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

Native pane credential categories SHALL be denied by default. A trusted
`[env.<name>.provider]` config MAY grant `passthrough`, `nix-config`, and
`uploaded-account` separately, scoped to the exact provider id, the effective
token reference (including provider defaults and trimming), and the native pane
purpose. These grants supplement the existing model-credential policy: a grant
SHALL NOT override an explicit or remembered Sprites refusal for model keys or
agent login uploads. Credential checks SHALL run before provider setup execs
and account uploads as well as before pane attach. An untrusted repo overlay
SHALL NOT add or widen those grants. Removing a grant SHALL revoke the
corresponding category on the next resolution.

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

#### Scenario: Native pane has no credential grant

- **WHEN** native pane resolution has no matching trusted provider-account grant
- **THEN** it sends no passthrough credentials, token-derived `NIX_CONFIG`, or
  uploaded-account export

#### Scenario: Native pane grant names another provider account

- **WHEN** a trusted grant names a different `api_key_env` account reference
- **THEN** it sends none of the grant's credential categories

#### Scenario: Native pane grant is revoked

- **WHEN** the matching grant is removed from trusted provider config
- **THEN** the next resolution sends none of the previously granted categories

#### Scenario: Native pane grant does not override model credential refusal

- **WHEN** a matching trusted grant allows passthrough and uploaded accounts but
  Sprites model credentials are explicitly or remembered as `none`
- **THEN** provider exec receives no fixed model API keys and no agent login
  account upload

#### Scenario: Untrusted overlay cannot grant native pane credentials

- **WHEN** a repo overlay contains a complete provider-account grant
- **THEN** the overlay is rejected and provider exec receives no synthetic
  credential or account upload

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
