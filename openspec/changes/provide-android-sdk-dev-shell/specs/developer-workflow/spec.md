## ADDED Requirements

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
