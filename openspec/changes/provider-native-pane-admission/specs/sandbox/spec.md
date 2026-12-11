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

#### Scenario: Native pane requests offline networking

- **WHEN** a provider-native pane resolves `network = "none"`
- **THEN** the pane refuses before opening provider exec or forwarding
  credentials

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
