## ADDED Requirements

### Requirement: Failed provisioning cleans up a newly created provider sandbox

When provider provisioning fails after `ensure_exists` creates a sandbox, thegn
SHALL attempt to destroy that sandbox and report whether the destroy succeeded.
Provisioning failures MUST NOT destroy a sandbox that existed before the run.

#### Scenario: A fresh sandbox fails provisioning

- **WHEN** a provisioning step fails after this run created the provider sandbox
- **THEN** thegn destroys the new sandbox and includes that result in the error

#### Scenario: An existing sandbox fails provisioning

- **WHEN** a provisioning step fails for a sandbox that existed before the run
- **THEN** thegn leaves that sandbox intact

### Requirement: Vercel Nix provisioning identifies blocked egress requirements

Before running a Nix provisioning plan on Vercel, thegn SHALL check whether the
configured egress permits `nixos.org`, `cache.nixos.org`, `releases.nixos.org`,
and `github.com`. If any host is blocked, thegn SHALL fail with a message naming
the `[env.<name>.provider]` `egress` and `egress_allow` keys and the hosts to
allow. This check MUST NOT widen or change the configured policy.

#### Scenario: Vercel egress blocks a Nix plan

- **WHEN** a Vercel provider's egress blocks one or more Nix provisioning hosts
- **THEN** provisioning fails before running the Nix plan and the error names
  the relevant config keys and all four hosts

#### Scenario: Vercel egress already permits all Nix hosts

- **WHEN** a Vercel provider's egress permits all Nix provisioning hosts
- **THEN** the egress hint does not reject the plan
