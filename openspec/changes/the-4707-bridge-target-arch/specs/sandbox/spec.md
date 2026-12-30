## ADDED Requirements

### Requirement: The resident bridge matches the sandbox CPU

Before installing a resident bridge the host SHALL detect the sandbox's CPU and
SHALL install only a bridge built for it. An explicit `THEGN_BRIDGE_BINARY`
SHALL be subject to the same check.

#### Scenario: An ARM sandbox without an ARM bridge

- **WHEN** a provider sandbox reports `aarch64` and the host has only an x86_64
  bridge
- **THEN** nothing is pushed and no resident bridge is connected
- **AND** a warning names the CPU and the `thegn-musl-arm64` file to add

#### Scenario: An ARM sandbox with an ARM bridge

- **WHEN** a provider sandbox reports `aarch64` and `thegn-musl-arm64` sits
  beside `thegn`
- **THEN** that file is installed and verified
