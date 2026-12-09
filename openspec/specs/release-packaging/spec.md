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

### Requirement: Release validation covers first-run startup

Release validation SHALL launch the native release binary on Linux and macOS
with an empty HOME, no Git identity, no network access, and an empty tool PATH.
The smoke SHALL observe the welcome tour, complete the normal quit confirmation,
and verify that application writes stay within the isolated XDG directories and
that no process created by the run survives quit. This gate is tracked by
THE-3011.

#### Scenario: first-run startup escapes its fixture

- **WHEN** the release binary cannot complete the welcome and normal quit flow,
  writes outside its XDG directories, or leaves a run-owned process alive
- **THEN** release validation fails
