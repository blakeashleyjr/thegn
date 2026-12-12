## ADDED Requirements

### Requirement: Remote repository seeding preserves shallow boundaries

When the local source repository is shallow, provider sandbox seeding SHALL
transfer the reachable branch objects together with the source repository's
shallow boundary. The sandbox SHALL have the requested branch checked out at
the requested commit without attempting to read parents missing from the source
clone.

#### Scenario: Seed from a depth-one clone

- **WHEN** a provider sandbox is seeded from a repository cloned with `--depth 1`
- **THEN** the sandbox branch is checked out at the source tip and its Git
  shallow boundary is preserved

### Requirement: Failed seeding rolls back a newly created sandbox

If a required provisioning step fails after the current provisioning operation
created a provider sandbox, the sandbox SHALL be destroyed. Existing sandboxes
SHALL NOT be destroyed by this rollback.

#### Scenario: Shallow seed fails after sandbox creation

- **WHEN** the seed operation fails after provisioning created a sandbox
- **THEN** provisioning fails and destroys that sandbox
