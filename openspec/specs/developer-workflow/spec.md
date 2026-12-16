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

#### Scenario: Verify the Mac toolchain

- **WHEN** the separate Mac verifier runs the five-version check
- **THEN** its result is recorded before this requirement is considered verified
