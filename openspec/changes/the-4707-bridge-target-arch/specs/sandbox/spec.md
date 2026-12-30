## ADDED Requirements

### Requirement: The resident bridge matches the sandbox CPU

Before installing a resident bridge the host SHALL detect the CPU of the live
sandbox and SHALL install only the bytes of a bridge whose ELF header names that
CPU. An explicit `THEGN_BRIDGE_BINARY` SHALL be subject to the same check. A
file without a supported ELF header SHALL never be installed. A detected CPU
SHALL NOT be reused for a later sandbox of the same name, and simultaneous
detections for one sandbox SHALL share one probe.

#### Scenario: An ARM sandbox without an ARM bridge

- **WHEN** a provider sandbox reports `aarch64` and the host has only an x86_64
  bridge
- **THEN** nothing is pushed and no resident bridge is connected
- **AND** a warning names the CPU and the `thegn-musl-arm64` file to add

#### Scenario: An ARM sandbox with an ARM bridge

- **WHEN** a provider sandbox reports `aarch64` and `thegn-musl-arm64` sits
  beside `thegn`
- **THEN** that file is installed and verified

#### Scenario: A sandbox is replaced under the same name

- **WHEN** an x86_64 sandbox is replaced by an ARM one with the same
  environment and name
- **THEN** the next install detects the CPU again and uses the ARM bridge

#### Scenario: The host cache needs a compatible bridge

- **WHEN** `host_cache = true` and the host has no bridge for the sandbox's CPU
- **THEN** provisioning configures neither the loopback Nix substituter nor its
  signing key, and the host cache does not make Nix mandatory

## MODIFIED Requirements

### Requirement: Provider panes need no remote preinstall

When the host has a static `thegn-musl` resident bridge built for the sandbox's
CPU, Sprites SHALL use it: upload it to a digest-addressed path through a staged
file, verify its SHA-256 before publishing it, and verify it again before every
launch. When the host has no compatible bridge, it SHALL upload nothing, SHALL
warn once while that state lasts, and SHALL run git per operation. Vercel SHALL
run its bridge through the host-side `vercel-exec` and provider exec API,
without installing a resident executable in the sandbox.

#### Scenario: A fresh Sprites sandbox gets a verified bridge on demand

- **WHEN** a Sprites pane opens in a fresh sandbox and the host has a static
  bridge built for the sandbox's CPU
- **THEN** the bridge is uploaded and verified without any manual remote
  install, and it does not run when its digest does not match

#### Scenario: No compatible bridge for a fresh Sprites sandbox

- **WHEN** a Sprites pane opens in a fresh sandbox and the host has no bridge,
  or none built for the sandbox's CPU
- **THEN** nothing is uploaded, a warning says why the bridge was skipped, and
  git runs per operation

#### Scenario: A fresh Vercel sandbox needs no resident executable

- **WHEN** a pane opens in a fresh Vercel sandbox
- **THEN** `vercel-exec` uses the provider API without preinstalling or retaining
  a bridge executable in the sandbox
