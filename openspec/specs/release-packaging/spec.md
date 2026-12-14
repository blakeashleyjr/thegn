# release-packaging Specification

## Purpose

TBD - created by archiving change ship-release-bridge. Update Purpose after archive.

## Requirements

### Requirement: Release archives ship the resident bridge

Every unix release archive SHALL contain an executable `thegn-musl` (static
x86_64-linux-musl) at the archive root, and the Homebrew, AUR, deb and rpm packages
SHALL install it next to `thegn` with its executable bit set. The Homebrew
formula SHALL install it as `thegn-musl` in `bin`, preserve its executable bit
through Homebrew cleanup, and install `tg` as a symlink to `thegn`. On macOS,
this Linux helper is present for supported remote Linux sandboxes such as
Sprites and is not runnable locally. Vercel SHALL use `vercel-exec` instead of a
resident bridge. Release validation SHALL reject an archive without it.

Before a release tag is created, maintainers SHALL build the Nix
`packages.x86_64-linux.thegn-musl` output on an x86_64-linux-capable builder so
the cross-built bridge derivation used by `.#default` is verified. The x86_64
CI workflow-dispatch gate builds this output and `.#default`.

#### Scenario: archive missing the bridge

- **WHEN** a unix release archive lacks `thegn-musl`
- **THEN** release validation fails with a missing-root-file error

#### Scenario: pre-tag Nix bridge check

- **WHEN** a maintainer verifies release readiness before creating a tag
- **THEN** the x86_64-linux-capable builder builds `packages.x86_64-linux.thegn-musl`
  and fails if the Nix bridge derivation does not link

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
