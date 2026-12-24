# developer-workflow Specification

## Purpose

Build identity must follow the checkout being compiled, including linked worktrees, without a permanently missing Cargo watch.

## Requirements

### Requirement: Build identity follows the selected Git checkout

The build script SHALL identify the checkout being compiled and register existing
Git metadata inputs needed to invalidate that identity when HEAD changes.

#### Scenario: A commit changes only the branch ref

- **WHEN** the selected branch advances without changing application source
- **THEN** the next build refreshes its embedded commit identity

#### Scenario: An unchanged linked checkout is built twice

- **WHEN** the checkout and its Git identity are unchanged
- **THEN** the second build remains fresh without an invalid gitfile/HEAD watch

#### Scenario: A source archive is built

- **WHEN** Git metadata is unavailable
- **THEN** the build succeeds with empty commit identity and no missing Git watches

### Requirement: The default development shell provides OpenSpec on supported hosts

The default development shell SHALL provide the pinned OpenSpec CLI on
`x86_64-linux` and `aarch64-darwin` hosts.

#### Scenario: Enter the default shell on Linux

- **WHEN** a developer enters the default shell on `x86_64-linux`
- **THEN** the pinned OpenSpec CLI is available on `PATH`

#### Scenario: Enter the default shell on Apple silicon

- **WHEN** a developer enters the default shell on `aarch64-darwin`
- **THEN** the pinned OpenSpec CLI is available on `PATH`

### Requirement: The mobile development shell provides a pinned Android SDK

The `.#mobile` development shell SHALL provide the pinned Android SDK and NDK
and export `ANDROID_HOME`, `ANDROID_SDK_ROOT`, `ANDROID_NDK_ROOT`, and
`ANDROID_NDK_HOME` on supported hosts. The Android unfree licence acceptance
and package predicate SHALL be scoped to that shell's Android SDK composition.

#### Scenario: Prepare Android development on Apple silicon

- **WHEN** a developer enters `nix develop .#mobile` on aarch64-darwin
- **THEN** the shell exports its SDK and NDK paths and provides the pinned
  platform, build-tools, and NDK revisions

#### Scenario: Evaluate mobile shells on other supported hosts

- **WHEN** `.#mobile` is evaluated on x86_64-linux
- **THEN** it provides the same pinned SDK and NDK versions

#### Scenario: Evaluate the mobile shell on Linux ARM

- **WHEN** `.#mobile` is evaluated on aarch64-linux, where Google does not
  provide the NDK host build
- **THEN** the shell remains evaluable without exporting Android SDK or NDK paths

### Requirement: Smoke and just recipes use the active Cargo binary

The smoke script and just recipes that build and run `thegn` SHALL resolve the
binary from `CARGO_TARGET_DIR` when it is set, including when smoke is invoked
without an explicit binary argument. Smoke SHALL refuse to run a binary whose
embedded commit differs from the checkout's `HEAD`, and SHALL refuse a failed
or unrecognized revision probe. A recognized SHA-less package build remains
permitted.

#### Scenario: Smoke uses the selected target directory

- **WHEN** `just smoke` runs with `CARGO_TARGET_DIR` set
- **THEN** it runs the binary built at `$CARGO_TARGET_DIR/debug/thegn`

#### Scenario: Direct smoke uses the selected target directory

- **WHEN** `test/smoke.sh` runs without a binary argument and `CARGO_TARGET_DIR` is set
- **THEN** it selects `$CARGO_TARGET_DIR/debug/thegn`

#### Scenario: Smoke refuses a stale binary

- **WHEN** the binary's embedded commit differs from the checkout's `HEAD`
- **THEN** smoke refuses to run its checks

#### Scenario: Smoke refuses an unreadable revision

- **WHEN** the binary's revision command fails or does not return the recognized revision format
- **THEN** smoke refuses to run its checks with a probe diagnostic

#### Scenario: Smoke permits a recognized SHA-less package build

- **WHEN** the binary reports the recognized unavailable revision marker
- **THEN** smoke permits its checks without comparing a commit to `HEAD`

### Requirement: Mobile remote steps use the shared remote runner

The mobile workflow SHALL ship the current worktree through
`scripts/test-remote.sh` and run a named step inside `nix develop .#mobile`.
The step SHALL check the mobile shell bootstrap, evaluate its exported
environment, and only then run the requested tool probes or build command.
Fetched artifacts SHALL be regular files within the remote runner work
directory and SHALL be published under their basename in the local fetch
directory.

#### Scenario: Check the remote mobile environment

- **WHEN** a developer runs the `doctor` step on a configured Mac
- **THEN** bootstrap check and environment evaluation precede the five version
  probes

#### Scenario: Fetch a mobile artifact

- **WHEN** a successful step names a file beneath the remote runner work
  directory
- **THEN** the shared runner copies the regular in-root file to the local
  mobile artifact directory

#### Scenario: Build and fetch the Android debug APK

- **WHEN** a developer runs `step=apk-debug` on a configured Mac
- **THEN** the pinned mobile shell builds
  `gui/platform/android/app/build/outputs/apk/debug/app-debug.apk`, which the
  shared runner can fetch by its path relative to the remote work directory

#### Scenario: Verify the Mac toolchain

- **WHEN** the separate Mac verifier runs the five-version check
- **THEN** its result is recorded before this requirement is considered verified
