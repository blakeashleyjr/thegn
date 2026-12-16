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

### Requirement: Release validation covers first-run startup

Release validation SHALL launch the native release binary on Linux and macOS
with an empty HOME, no Git identity, no network access, and an empty tool PATH.
The smoke SHALL observe the welcome tour, complete the normal quit confirmation,
and verify that application writes stay within the isolated XDG directories and
that no process created by the run survives quit. This gate is tracked by
THE-3011.

Before creating a release tag, the pre-push `just smoke` gate SHALL run the
first-run smoke and its harness regression test on both Linux and macOS. Linux
SHALL use the network-isolated smoke container; macOS SHALL run the smoke
natively.

#### Scenario: first-run startup escapes its fixture

- **WHEN** the release binary cannot complete the welcome and normal quit flow,
  writes outside its XDG directories, or leaves a run-owned process alive
- **THEN** release validation fails

#### Scenario: first-run smoke fails before tagging

- **WHEN** a maintainer runs the pre-push smoke gate on Linux or macOS
- **THEN** the built-binary smoke and first-run harness regression test run
  before the gate succeeds

### Requirement: The pre-push test gate retains its complete log

The Thegn-owned pre-push test hook SHALL stream and retain the combined output
from the full test gate. It SHALL preserve the gate command's exit status and,
on failure, report the retained log path and the failed test names extracted
from the complete log.

#### Scenario: A failed test appears before the end of a long log

- **WHEN** a test fails and more than 60 lines follow its failure output
- **THEN** the hook keeps the complete log and reports the failed test name and
  the path to that log while returning failure
