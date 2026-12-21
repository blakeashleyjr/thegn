# managed-tools Specification

## Purpose

An acquire-and-pin resolver that provisions and version-pins managed developer tools (declared under [managed_tools.<name>]) for use inside worktrees.

## Requirements

### Requirement: npm and Cargo installers run inside a private install boundary

Managed npm and Cargo installers SHALL run with a synthetic home and a
credential-minimal environment. The contained profile SHALL expose only an
explicit read-only runtime and toolchain allowlist, isolate its network
namespace, and SHALL NOT inherit proxy settings or user package-manager
configuration. Until a registry broker can restrict authentication and
destinations, contained installs may use only already-available local cache
data. Today each install gets a fresh synthetic home with empty Cargo and npm
caches, and thegn does not seed those caches from the host. Therefore a
registry-backed contained install cannot fetch or reuse registry packages and
fails until a broker or cache-seeding mechanism exists. Installer-created output
SHALL be checked before publication, and version markers SHALL be written
through a held private directory handle. On platforms that support atomic
directory exchange, an existing managed install SHALL remain available until the
replacement is ready. When containment is unavailable, installation SHALL fail
before installer code runs unless the user explicitly selects the interactive
unsafe host-install option.

Package lifecycle scripts and Cargo build scripts MAY run only inside the same
containment profile. The unsafe host-install option remains an explicit
interactive exception and MUST warn that those scripts receive host authority.
An install whose process-tree cleanup is uncertain SHALL fail before
promotion.

#### Scenario: Contained installer has no ambient network

- **WHEN** a managed npm or Cargo installer runs under bubblewrap
- **THEN** it cannot use the host network or inherited proxy configuration

#### Scenario: Fresh contained installer cache has no registry packages

- **WHEN** a registry-backed npm or Cargo managed tool is installed in the
  current implementation
- **THEN** its fresh synthetic home has no seeded package cache, so the
  contained offline install fails unless a future broker or cache-seeding
  mechanism supplies the package

#### Scenario: Containment failure prevents execution by default

- **WHEN** bubblewrap is unavailable or unusable
- **THEN** the installer is refused before package code runs unless the user
  explicitly opts into an interactive unsafe host install

#### Scenario: Rust installers retain the host toolchain

- **WHEN** a Rust-based managed installer runs with no explicit
  `RUSTUP_HOME`
- **THEN** the installer keeps its synthetic `HOME`, uses the resolved host
  home's absolute `.rustup` directory, and exposes that same toolchain path to
  containment

#### Scenario: Explicit unsafe install bypasses containment

- **WHEN** the user selects `--unsafe-host-install` from an interactive
  terminal
- **THEN** the installer runs without bubblewrap and the CLI warns that it has
  host access

#### Scenario: Installer output is redacted before presentation

- **WHEN** a managed npm or Cargo installer writes output
- **THEN** the CLI and diagnostic logs expose only bounded, redacted output

#### Scenario: Truncated output does not expose boundary fragments

- **WHEN** bounded capture truncates an incomplete line or a PEM block whose
  framing may be outside the retained window
- **THEN** the ambiguous retained fragment is discarded before presentation

#### Scenario: Installer output cannot follow a staged marker link

- **WHEN** an installer creates a version-marker symlink to a file outside the
  managed install
- **THEN** publishing the marker replaces the link atomically and leaves the
  external file unchanged

#### Scenario: Installer residue is rejected before publication

- **WHEN** an installer leaves unexpected root entries or a non-executable
  expected binary in staging
- **THEN** the replacement is refused and the previous install remains intact

#### Scenario: Registry broker scopes authenticated acquisition

- **WHEN** a managed installer needs a registry artifact
- **THEN** a broker supplies only the declared registry credential, verifies
  each destination after DNS resolution and redirect handling, and records the
  resolved artifact identity and digest without exposing credentials to scripts

This broker scenario remains an open implementation requirement. Current
contained acquisition remains offline-only until the broker and its fixture
coverage are delivered.

### Requirement: A managed tool is described by a declarative spec

thegn SHALL represent each externally-acquired tool as a declarative
`ManagedTool` spec carrying a stable name, an acquisition source, a pinned
version, an update policy, and PATH fallback command names. The spec MUST be
substrate-agnostic domain data in `thegn-core` (no HTTP client, no tokio, no
side effects), so its resolution logic is unit-testable and coverage-gated.
Configured override paths SHALL be trimmed before being returned as the
resolved executable path; a whitespace-only path is treated as unset.

The source MUST be one of: a GitHub release (repository plus a per-platform,
per-architecture asset selector) or an npm package. The update policy MUST be
one of `always`, `once`, or `never`.

#### Scenario: Spec round-trips as pure data

- **WHEN** a `ManagedTool` spec is constructed for a GitHub-release or npm tool
- **THEN** it exposes its name, source, pinned version, update policy, and PATH
  fallback names without performing any I/O

#### Scenario: GitHub-release source selects an asset per platform

- **WHEN** a GitHub-release tool spec is asked for its asset on a given
  `(os, arch)`
- **THEN** it returns the matching asset name for that platform/architecture, or
  reports that the platform is unsupported

### Requirement: Tools resolve by a fixed three-tier order

Resolving a managed tool SHALL follow a fixed, pure decision order and return
which tier satisfied it: (1) an explicit user override (a configured binary path
and optional extra arguments), then (2) a lookup on the project shell PATH by any
of the tool's fallback command names, then (3) the managed download-and-pin
location under `~/.thegn`. The decision MUST be computable without performing
the download; the actual fetch is a separate side-effecting step.

#### Scenario: User override wins

- **WHEN** the user has configured a binary path for a tool
- **THEN** resolution selects the override tier and uses the configured path and
  arguments, without PATH lookup or download

#### Scenario: Override whitespace is removed

- **WHEN** an override path has surrounding whitespace
- **THEN** resolution returns the trimmed path; a whitespace-only override is
  treated as unset

#### Scenario: PATH fallback before download

- **WHEN** no override is configured and one of the tool's fallback command names
  is found on the project shell PATH
- **THEN** resolution selects the PATH tier and uses that binary, without
  downloading

#### Scenario: Managed location as last resort

- **WHEN** no override is configured and no fallback name is on PATH
- **THEN** resolution selects the managed tier at the deterministic
  `~/.thegn` location for that tool

### Requirement: Pinned tools install once and re-verify by policy

A managed tool SHALL record its installed version with a per-tool version marker
and be considered current only when the marker equals the pinned version. The
resolver MUST compute whether an install/refresh is required from the pinned
version, the recorded marker, and the update policy, so an already-pinned tool
skips the expensive fetch unless a refresh is forced or the policy requires a
recheck.

#### Scenario: Already-pinned tool skips reinstall

- **WHEN** the recorded version marker equals the pinned version and no refresh
  is forced
- **THEN** the resolver reports the tool as current and no download/install runs

#### Scenario: Version bump triggers refresh

- **WHEN** the pinned version differs from the recorded marker
- **THEN** the resolver reports that an install/refresh is required

### Requirement: Core decides, host fetches

The download/install side effects SHALL live in `thegn-host`, driven by the
core spec: npm-sourced tools install via an `npm` subprocess, and GitHub-release
tools download the selected asset only when a reviewed SHA-256 pin for that
tool, version, and asset ships with thegn, verify it, and mark it executable.
Without a pin, the GitHub-release download MUST be refused before any network
access. The fetch MUST NOT run on the event loop (it runs on the CLI path or
`spawn_blocking`) and MUST surface failures rather than silently degrading the
primary action.

#### Scenario: Unpinned GitHub-release asset is refused

- **WHEN** a GitHub-release tool has no shipped reviewed SHA-256 pin for the
  selected asset
- **THEN** the host refuses the download before any network access and the tool
  resolves through an override, PATH, or an already-installed managed copy

#### Scenario: Fetch stays off the event loop

- **WHEN** a managed tool is installed while the compositor is running
- **THEN** the install runs off the event loop and its failure is surfaced, never
  blocking rendering

### Requirement: doctor reports managed tools

`thegn doctor` SHALL report each managed tool: which resolution tier applies,
the resolved path, and the pinned-versus-installed version state, so a user can
see whether a tool is overridden, found on PATH, or managed — and whether the
managed copy is current. Doctor SHALL report an unavailable managed install
(unsupported platform, no release asset, or no reviewed pin) with its reason and
how to provide the tool, in both text and JSON through
`managed_install_available` and `managed_install_note`.

#### Scenario: doctor lists a managed tool's resolution

- **WHEN** `thegn doctor` runs with a managed tool configured
- **THEN** its output names the tool, the tier that resolves it, its path, and
  whether the managed copy matches the pinned version

#### Scenario: doctor reports an unavailable managed install

- **WHEN** a managed install is unavailable because the platform is unsupported,
  no release asset exists, or no reviewed pin ships
- **THEN** text and JSON doctor output report the reason and how to provide the
  tool, with `managed_install_available` and `managed_install_note` in JSON

### Requirement: Managed tools support a Cargo source

The managed-tool resolver SHALL support a `Cargo` acquisition source in addition
to `GithubRelease` and `Npm`: a crates.io crate installed with `cargo install
<crate> --version <version> --root <managed_dir>`, whose binary lands at
`<managed_dir>/bin/<name>`. As with the other sources, core describes the spec
purely (no I/O) and the host performs the `cargo install`; a `Cargo` source has
no GitHub-release asset.

#### Scenario: Cargo tool resolves to its managed bin path

- **WHEN** a `Cargo`-sourced tool falls through to the managed tier
- **THEN** its resolved path is `<managed_dir>/bin/<name>` and it reports no
  release asset for any platform

#### Scenario: Cargo tool installs via cargo

- **WHEN** a `Cargo`-sourced tool needs installation
- **THEN** the host runs `cargo install <crate> --version <version> --root
<managed_dir>` off the event loop and records the version marker on success

### Requirement: agent-browser is an opt-in pinned native release tool

The host SHALL describe the native `agent-browser` CLI as a GitHub-release
managed tool pinned to `v0.45.0`, with a reviewed SHA-256 digest for each
supported platform asset. Resolving or installing this CLI SHALL NOT run its
`install` command or download Chrome for Testing; browser acquisition remains a
separate explicit action performed by the user. The host SHALL expose an
explicit setup action that installs the pinned CLI through the shared
managed-tool installer. The pinned CLI's domain policy MUST be treated as
browser-level filtering rather than the sandbox's network boundary. Its source
refuses `--allowed-domains` with `--cdp` before navigation because WebRTC
containment cannot be installed before existing page scripts run.

#### Scenario: Native tool assets resolve only for pinned platforms

- **WHEN** the host resolves agent-browser for a supported `(os, arch)` pair
- **THEN** it selects that release's native binary and verifies its shipped
  SHA-256 before installing it

#### Scenario: Installing agent-browser does not install Chrome

- **WHEN** the host installs the pinned native CLI
- **THEN** it downloads only the selected agent-browser release asset and does
  not invoke Chrome for Testing acquisition

#### Scenario: CDP attachment refuses the domain allowlist

- **WHEN** agent-browser attaches to an existing CDP browser with
  `--allowed-domains`
- **THEN** it refuses the launch before navigation with the unsupported
  combination diagnostic, and sandbox network policy remains the egress
  boundary
