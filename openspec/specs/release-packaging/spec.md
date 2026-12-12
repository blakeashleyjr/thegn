# release-packaging Specification

## Purpose

TBD - created by archiving change ship-release-bridge. Update Purpose after archive.

## Requirements

### Requirement: Release archives ship the resident bridge

Every unix release archive SHALL contain an executable `thegn-musl` (static
x86_64-linux-musl) at the archive root, and the Homebrew, AUR, deb and rpm packages
SHALL install it next to `thegn`. Release validation SHALL reject an archive
without it.

#### Scenario: archive missing the bridge

- **WHEN** a unix release archive lacks `thegn-musl`
- **THEN** release validation fails with a missing-root-file error

### Requirement: Tarball install instructions verify before installation

Documented tarball install commands SHALL download into a private staging
directory, require a sidecar entry naming the expected archive, and verify that
archive's digest before extraction or replacement of an installed binary.
Downloads SHALL fail on HTTP errors. Optional provenance verification SHALL be
available before extraction and installation, and SHALL stop installation when
requested verification fails.

#### Scenario: checksum rejects a corrupt archive

- **WHEN** a user follows the documented tarball install commands with an
  archive whose checksum does not match
- **THEN** the commands stop before extraction and leave the existing install
  untouched

#### Scenario: sidecar names a different archive

- **WHEN** a user follows the documented tarball install commands with a
  sidecar that verifies another filename
- **THEN** the commands stop before extraction and leave the existing install
  untouched

#### Scenario: requested provenance verification fails

- **WHEN** a user enables provenance verification and GitHub attestation
  verification fails
- **THEN** the commands stop before extraction and leave the existing install
  untouched
