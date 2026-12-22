# Distribution

## ADDED Requirements

### Requirement: The Nix batteries package is self-contained and user-local

The Nix batteries package SHALL compose the pinned Thegn binary, Alacritty, and
Fira Code Nerd Font, generate Fontconfig state for that font, create a writable
user-local Alacritty configuration from the immutable template, and launch
Thegn through Alacritty with `THEGN_ALACRITTY_CONFIG`. It MUST NOT replace an
existing terminal or install system-wide fonts/configuration.

#### Scenario: Nix batteries launches without host terminal setup

- **WHEN** a compatible host runs `nix run .#batteries`
- **THEN** the packaged terminal starts Thegn using the packaged font and a
  writable generated configuration

### Requirement: Supported batteries paths are explicit

Release documentation SHALL publish a matrix for Linux (Nix and non-Nix),
macOS, and Windows. For each path it MUST identify bundled, generated
user-local, and host-delegated terminal/font/config components and whether the
path is shipped, partial, or deferred. Unsupported paths MUST provide a clear
fallback rather than imply parity.

#### Scenario: An undecided Windows path is not advertised

- **WHEN** no Windows batteries artifact has passed rehearsal
- **THEN** the matrix marks it deferred, links a bounded decision/implementation
  issue, and provides fallback instructions

### Requirement: Standalone Linux has an opt-in deterministic batteries path

The standalone Linux installer SHALL expose an explicit batteries mode or
document and test a deterministic package-native equivalent. It MUST NOT
silently replace the user's default terminal or mutate system-wide font
configuration, and repeated installation SHALL have defined upgrade/uninstall
behavior.

#### Scenario: Ordinary install preserves terminal choice

- **WHEN** a user performs a standard non-batteries install
- **THEN** existing terminal/font configuration is unchanged and missing
  requirements are reported actionably

### Requirement: Claimed artifacts use verified release inputs and rehearsals

Every batteries artifact SHALL consume the checksummed/attested release inputs
owned by THE-52 and SHALL be exercised on a clean representative host/VM before
being advertised. The rehearsal record MUST name artifact identity, exact
install/launch commands, terminal/font/config diagnostics, and recovery or
uninstall behavior.

The shared packaging consumer SHALL verify the release-manifest attestation for
the pinned repository and release workflow, bind the manifest to the requested
tag and source commit, verify the selected target archive against the signed
manifest, and stage the binary with its release identity and SHA-256 metadata.
It MUST NOT expose a binary when attestation, release identity, target archive,
archive size, or archive digest verification fails.

The staged release metadata SHALL use schema version 1 and identify its context
as `release`. Linux installer and Nix batteries launchers SHALL expose the
installed executable path, release metadata path when available, context, and
reinstall command through `THEGN_BATTERIES_BINARY`,
`THEGN_BATTERIES_RELEASE_METADATA`, `THEGN_BATTERIES_CONTEXT`, and
`THEGN_BATTERIES_REINSTALL`. Each launcher SHALL implement
`--batteries-info`, printing a JSON descriptor with schema version, context,
binary path, optional release metadata path, and reinstall command before it
tries to launch the packaged binary. The command SHALL work when the binary or
metadata is missing. Source installs SHALL persist the descriptor separately
from the verified release metadata. A source reinstall SHALL remove stale
release metadata and report `development`. A version 1 release record without
`context` SHALL be interpreted as `release`; an explicitly different context
is invalid. Source-built Nix batteries SHALL identify their context as
`development`.

#### Scenario: A packaging consumer stages only the verified target binary

- **WHEN** a consumer requests a target using a pinned repository, workflow,
  tag, and source commit
- **THEN** it verifies the manifest attestation and signed target archive before
  staging the binary and writing release identity and binary digest metadata
- **AND** it leaves no staged binary when any identity or archive check fails

#### Scenario: A rendered artifact is not yet supported

- **WHEN** an artifact builds but has no recorded clean-host rehearsal
- **THEN** installation documentation does not advertise it as a supported
  batteries path

#### Scenario: Release batteries inputs are verified before assembly

- **WHEN** the standalone installer or release-only Nix entry consumes a
  release binary
- **THEN** it requires metadata emitted after archive attestation verification,
  binds that metadata to the staged binary digest, and refuses missing or
  mismatched inputs before replacing installed files or producing an artifact
- **AND** the ordinary `.#batteries` development flake path continues to use
  the source-built Thegn package

### Requirement: Diagnostics cover the complete launch chain

For each supported path, startup and `thegn doctor` SHALL distinguish missing
terminal, unavailable Nerd Font, unwritable generated configuration, absent
launcher component, and an invalid/unverified binary input, with path-specific
recovery guidance.

The Nix batteries launcher SHALL expose its bundled terminal and font package
paths to `thegn doctor`, so diagnostics can inspect the composed launch on
Linux and macOS without relying on host PATH or a standalone-installer marker.
Doctor SHALL treat an existing but non-regular standalone marker as a broken
installation, and SHALL continue searching sibling font directories when a
font directory cannot be read.

#### Scenario: Generated config is unwritable

- **WHEN** the selected batteries launcher cannot create or update its
  user-local terminal configuration
- **THEN** startup/doctor names the path and corrective action rather than
  silently falling back to an unrelated terminal configuration

#### Scenario: Nix batteries is launched on macOS

- **WHEN** the Nix batteries launcher starts Thegn on macOS
- **THEN** `thegn doctor` reports the bundled Alacritty, FiraCode Nerd Font,
  writable user-local config, and running Thegn binary rather than labeling
  the batteries components unsupported

#### Scenario: Marker path is a directory

- **WHEN** the standalone marker path exists as a directory
- **THEN** doctor reports its components as missing with a non-regular-marker
  detail, rather than reporting that batteries are not installed

#### Scenario: One font directory cannot be read

- **WHEN** a `share/fonts` subdirectory cannot be listed but a sibling contains
  a regular `.ttf` file
- **THEN** doctor continues the search and reports the sibling font as present
