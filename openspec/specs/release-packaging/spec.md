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

### Requirement: Instance updates reuse verified release artifacts

The stable and dev instance updater SHALL cache release archives only after
checksum, requested provenance verification, extraction, and embedded binary
version validation succeed. Cache entries SHALL be keyed by release tag and
SHA-256, and later updates SHALL verify and reuse a matching cached artifact
without downloading the archive again. Checksum-only cache reuse SHALL require
a private cache path owned by the current user. Cache publication failures
SHALL NOT prevent installation of an already verified archive. Download
timeouts SHALL apply to individual reads so transfers can continue while they
make progress, and failures SHALL report the bytes received. A failed download
SHALL explain how to retry with the archive and
its checksum sidecar. Both update targets SHALL accept `--from-file` for that
archive, and the dev target SHALL reject that option for source builds.

#### Scenario: Stable and dev use one verified download

- **WHEN** the updater installs one release into stable and then dev
- **THEN** the second update reuses the checksum-matching cached archive

#### Scenario: A release download fails

- **WHEN** an asset download fails before completion
- **THEN** the error reports the received byte count and explains how to retry
  with `--from-file` and the matching checksum sidecar

#### Scenario: Asset GET works without a HEAD response

- **WHEN** the asset GET succeeds but a size probe is unavailable
- **THEN** the updater downloads and verifies the asset using the GET response

#### Scenario: Truncated asset response

- **WHEN** the server ends an asset response before its advertised length or
  interrupts a chunked response
- **THEN** the updater reports the bytes received and gives a recovery command
  naming the archive, even when the checksum sidecar failed

#### Scenario: Rejected archive is not cached

- **WHEN** an archive passes its checksum but extraction or its embedded
  version check fails
- **THEN** the archive is not published as a cache hit

#### Scenario: Concurrent cache publication

- **WHEN** another update publishes the same verified archive concurrently
- **THEN** this update accepts the verified cache entry and continues

#### Scenario: Cache is not private

- **WHEN** a cached artifact is not under a private path owned by the current
  user
- **THEN** the updater ignores it and obtains the release through the normal
  download path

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

### Requirement: Publication reconciliation recovers verified registry receipts

The publication reconciliation operation SHALL load the approved release
generation from the durable publication ledger and read each configured
registry ref without pushing to either registry. Each approved intent SHALL
retain the metadata digests validated against the signed release manifest and,
for AUR, the verified metadata sidecar. Reconciliation SHALL bind each readback
endpoint to the intent's exact target repository and full ref, then recover a
missing ledger receipt through compare-and-swap only when the observed tip is
the approved candidate and its metadata matches both the candidate bundle and
the retained digests. A registry still at its approved old tip, including an
approved absent ref, SHALL be reported as pending; an approved ref deleted
since the intent was recorded SHALL be reported as divergent. A divergent tip, invalid
candidate metadata, unreadable registry, or failed receipt write SHALL be
reported as a distinct machine-readable per-target state, preserving the
observed OID when one was read.

#### Scenario: Candidate was pushed but its receipt was lost

- **WHEN** reconciliation reads a registry at the approved candidate tip with
  valid target metadata
- **THEN** it records the verified outcome in the publication ledger and
  reports that target as verified

#### Scenario: Registry remains at the approved old tip

- **WHEN** reconciliation reads a registry at its approved old tip
- **THEN** it reports the target as pending and does not push to the registry

#### Scenario: Registry has a maintainer update or cannot be read

- **WHEN** reconciliation reads a tip outside the approved old and candidate
  OIDs, or cannot read the configured registry
- **THEN** it reports divergent or unreadable respectively and does not replace
  the registry tip
