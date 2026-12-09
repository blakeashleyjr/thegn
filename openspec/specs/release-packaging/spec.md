# release-packaging Specification

## Purpose

TBD - created by archiving change ship-release-bridge. Update Purpose after archive.

## Requirements

### Requirement: Release archives ship the resident bridge

Every unix release archive SHALL contain an executable `thegn-musl` (static
x86_64-linux-musl) at the archive root, and the Homebrew, AUR, deb and rpm packages
SHALL install it next to `thegn` with its executable bit set. The Homebrew
formula SHALL install it as `thegn-musl` in `bin` and install `tg` as a symlink
to `thegn`. On macOS, this Linux helper is present for remote Linux sandboxes
and is not runnable locally. Release validation SHALL reject an archive without
it.

#### Scenario: archive missing the bridge

- **WHEN** a unix release archive lacks `thegn-musl`
- **THEN** release validation fails with a missing-root-file error
