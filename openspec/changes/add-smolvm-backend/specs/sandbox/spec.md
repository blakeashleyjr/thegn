## ADDED Requirements

### Requirement: Shipped microVM backends declare and prove their manifest

A shipped microVM backend MUST declare the runtime version range and each
manifest claim it relies on. Claims about runtime behavior MUST be supported by
recorded evidence from a live install on each host platform the backend claims
to support. The evidence MUST include the runtime version, host, exact command,
raw output, and a PASS, FAIL, or explicit difference for every required check.
An unrun check MUST be identified as unverified with its reason, and MUST NOT be
used to activate the backend or to claim support for that host platform.

#### Scenario: A host cannot run the spike

- **WHEN** the runtime cannot be installed or run on a required verification
  host
- **THEN** the verification record names the host and failure reason
- **AND** it records the runtime version if the CLI can report it, even when
  the host cannot boot a VM
- **AND** it records the version as unavailable only when the CLI cannot report
  a version
- **AND** the backend remains unverified for that host

#### Scenario: A required manifest claim fails

- **WHEN** live evidence contradicts a manifest claim
- **THEN** the recorded result identifies the observed difference
- **AND** the shipped manifest is corrected or the backend remains unshipped

### Requirement: Backends without single-file mounts report unpinnable git metadata

A sandbox backend that cannot mount individual files MUST report that git
metadata cannot be pinned by single-file mounts. Its manifest and user-facing
description MUST NOT imply that such metadata is pinned, and any dependent
integrity mode MUST refuse the backend unless an equivalent verified boundary
is provided.

#### Scenario: A backend supports directory mounts but not single-file mounts

- **WHEN** a profile uses a backend without single-file mount support
- **THEN** the backend reports git metadata as unpinnable
- **AND** an integrity mode that depends on pinned git metadata refuses that
  backend unless an equivalent integrity boundary has been verified for that
  backend under B23 and O23
