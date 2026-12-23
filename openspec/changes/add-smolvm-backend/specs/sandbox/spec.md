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

### Requirement: Sealed refuses guest-kernel backends without a read-only root

A guest-kernel VM boundary MUST NOT count as the `read-only-root` integrity
control by construction (owner decision O23: refuse). A backend has
`read-only-root` only when its manifest lists it and live evidence shows a
read-only or discard root filesystem, including a same-instance cross-pane
check: a write to the root made in one pane MUST NOT be visible to any later
pane of the same running instance, including repeated enters, and MUST NOT be
visible after stop/start. A discard that happens only on stop does not satisfy
this. The `sealed` profile MUST refuse any
backend without it, naming the backend and the missing control. Admitting the
guest-kernel boundary instead requires a B23 amendment.

#### Scenario: smolvm without a verified read-only or discard rootfs

- **WHEN** a pane resolves to the `sealed` profile on smolvm
- **AND** smolvm's manifest records `read_only_root = "unsupported"` or the
  rootfs check is unverified
- **THEN** sealed admission refuses smolvm and names the missing
  `read-only-root` control
- **AND** it does not fall back to treating the guest-kernel boundary as a
  read-only root, because writes to a writable guest root can persist across
  panes of the same instance

#### Scenario: The spike finds a read-only or discard rootfs option

- **WHEN** live verification records a passing read-only or discard rootfs
  check for smolvm, including the same-instance cross-pane check (write to a
  root file in one pane, then read it from a second and a third enter of the
  same running instance, and again after stop/start), and the shipped `create`
  template applies that option
- **THEN** smolvm's manifest may list `read-only-root` among its integrity
  controls
- **AND** sealed admission evaluates smolvm like any other backend that claims
  the control

#### Scenario: A writable overlay discarded only after the next pane could see it

- **WHEN** smolvm's rootfs is a writable overlay that is discarded only on
  stop or delete
- **AND** a later pane of the still-running instance can observe a root write
  from an earlier pane (for example a modified executable or configuration)
- **THEN** the check fails, `read_only_root` stays `"unsupported"`, and sealed
  admission refuses smolvm
- **AND** a passing stop/start-only check without the cross-pane observation
  leaves the control unverified and sealed admission still refuses
