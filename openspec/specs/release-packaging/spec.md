# release-packaging Specification

## Purpose

TBD - created by archiving change ship-release-bridge. Update Purpose after archive.

## Requirements

### Requirement: Release archives ship the resident bridge

Every unix release archive SHALL contain an executable `thegn-musl` (static
x86_64-linux-musl) at the archive root, and the Homebrew, AUR, deb and rpm packages
SHALL install it next to `thegn`. Release validation SHALL reject an archive
without it.

The x86_64-linux release gate SHALL build the Nix `thegn-musl` package so the
cross-built bridge derivation used by `.#default` is verified before release.

#### Scenario: archive missing the bridge

- **WHEN** a unix release archive lacks `thegn-musl`
- **THEN** release validation fails with a missing-root-file error

#### Scenario: Nix bridge derivation fails

- **WHEN** the x86_64-linux release gate runs
- **THEN** it builds `.#thegn-musl` and fails if the Nix bridge derivation does not link
