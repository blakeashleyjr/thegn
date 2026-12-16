## ADDED Requirements

### Requirement: Remote repository seeding preserves shallow boundaries

Provider sandbox seeding SHALL transfer a shallow branch tip by default,
including when the local source repository has full history. The sandbox SHALL
have the requested branch checked out at the requested commit and preserve the
shallow boundary. Setting `[env.<name>.provider] seed_full_history = true`
SHALL opt into transferring the full reachable history. When the local source
repository is already shallow, seeding SHALL preserve its boundary.

#### Scenario: Seed from a depth-one clone

- **WHEN** a provider sandbox is seeded from a repository cloned with `--depth 1`
- **THEN** the sandbox branch is checked out at the source tip and its Git
  shallow boundary is preserved

#### Scenario: Seed a full clone shallowly by default

- **WHEN** a provider sandbox is seeded from a full local clone without
  `seed_full_history`
- **THEN** the sandbox branch is checked out at the source tip with a shallow
  boundary at that tip

#### Scenario: Keep full history when explicitly configured

- **WHEN** a provider sandbox is seeded with
  `[env.<name>.provider] seed_full_history = true`
- **THEN** the sandbox receives the full reachable branch history

### Requirement: Provider seed artifacts upload in retryable chunks

Provider seed artifacts SHALL be split into bounded chunks, with each chunk
retried after a transient transport failure. The sandbox SHALL assemble the
artifact only after every chunk uploads successfully. If seeding fails, human
and JSON CLI errors SHALL include the seed failure cause.

#### Scenario: A chunk upload transiently fails

- **WHEN** one seed artifact chunk fails once and a retry succeeds
- **THEN** all chunks are assembled in order and seeding continues

#### Scenario: Seed transport failure reaches the CLI

- **WHEN** a seed upload fails with a provider status or timeout
- **THEN** the CLI error includes the transport cause

### Requirement: Failed seeding rolls back a newly created sandbox

If a required provisioning step fails after the current provisioning operation
created a provider sandbox, the sandbox SHALL be destroyed. Existing sandboxes
SHALL NOT be destroyed by this rollback.

#### Scenario: Seed fails after sandbox creation

- **WHEN** the seed operation fails after provisioning created a sandbox
- **THEN** provisioning fails and destroys that sandbox
