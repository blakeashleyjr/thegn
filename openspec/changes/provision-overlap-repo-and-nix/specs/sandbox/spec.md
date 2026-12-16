# Sandbox

## ADDED Requirements

### Requirement: Provider provisioning overlaps the repository and Nix installs

When a provider env plan has a repository step (`bundle_seed` or `clone`)
followed by steps that only touch the checkout, and then the Nix and direnv
install steps, thegn SHALL run those two lanes at the same time. Each lane MUST
keep its own step order, and no later step MAY start until both lanes have
finished. A fatal failure in either lane MUST stop both lanes before their next
step and fail the provision. The overlap MUST NOT cross the split between
foreground and deferred steps.

#### Scenario: Seed and Nix install run together

- **WHEN** a seeded worktree with a flake dev shell is provisioned
- **THEN** the repository seed and the Nix install are both running, and the
  dev shell build starts only after the seed, local parity, Nix and direnv
  steps have finished

#### Scenario: A failed seed stops the Nix lane

- **WHEN** the repository seed fails while the Nix install is running
- **THEN** the Nix verify and direnv steps never start and the provision fails
  with the seed's error

#### Scenario: A panicking step marks its row failed

- **WHEN** a provisioning step panics while the overlap window is running
- **THEN** its row changes to Failed and the other lane stops before its next
  step

### Requirement: Local parity capture detects worktree content changes

Before publishing local parity artifacts, thegn SHALL compare the source
worktree before and after capture using its HEAD, tracked diff bytes, untracked
file names, bytes and archive-relevant file modes, and Git status. If those
values change during capture, thegn SHALL retry once and then fail without
uploading artifacts. The host capture directory SHALL be owner-only when it is
created. Captured files SHALL be uploaded into a fresh operation-scoped sandbox
directory. Thegn SHALL request the provider's private-file write operation,
then read each artifact back and verify the returned bytes' size and digest
before replay can mutate the checkout. This read-back check does not guarantee
exclusive creation or owner-only file modes on providers whose file API falls
back to ordinary writes.

#### Scenario: Tracked or untracked bytes change without a status change

- **WHEN** a tracked or untracked file's contents change while local parity is
  being captured, while its Git status remains the same
- **THEN** the capture is recognized as incoherent and is retried or rejected
  before any artifacts are uploaded

#### Scenario: An upload differs from its captured artifact

- **WHEN** a subsequent provider read returns bytes that differ from the
  captured size or digest
- **THEN** replay is rejected before checkout mutation and the parity operation
  reports failure

#### Scenario: Host capture data is private from creation

- **WHEN** the host creates a directory for parity capture
- **THEN** its permissions are owner-only before Git or tar writes any artifact
