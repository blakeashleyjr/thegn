## ADDED Requirements

### Requirement: Linux confinement is applied by a self-exec helper that execs in place from a materialised copy

Linux confined launches SHALL invoke `thegn __sandbox-exec --policy=1.<b64> [--report-fd N] -- <argv>` through a materialised copy of the main executable, and the helper MUST exec the payload in place. The copy MUST be sourced from `/proc/self/exe`, SHA-256 addressed, written off the event loop into a 0700 directory as a 0500 file via temporary file and rename, and MUST NOT be resolved through `current_exe()`. The policy MUST contain no secret. bwrap and systemd mount-property launches SHALL use `/run/thegn/bin/thegn`; Landlock-only launches SHALL use `$XDG_STATE_HOME/thegn/bin/<sha256>/thegn`. Refusal prints exactly one stderr line `thegn-sandbox-exec: refused [<code>]: <reason>` and exits 126; payload exec ENOENT exits 127 and other exec failures exit 126.

#### Scenario: A confined payload runs through the helper

- **WHEN** a Linux launch has a resolved confinement policy
- **THEN** the materialised helper receives the versioned policy in argv and execs the requested payload in place
- **AND** a refused policy or failed payload exec returns the specified line and exit code

#### Scenario: The helper copy is created without blocking the loop

- **WHEN** the first confined launch needs a helper copy
- **THEN** the copy is hashed from `/proc/self/exe` and atomically installed with the specified directory and file modes off the event loop

### Requirement: Interactive panes keep their controlling terminal; terminal injection is blocked by seccomp

Interactive bwrap panes MUST retain their controlling terminal and MUST NOT use `--new-session`; `LaunchKind::Batch` MAY use it. Seccomp MUST block `ioctl` when the low 32 bits of its command argument equal TIOCSTI `0x5412`, TIOCLINUX `0x541C`, TIOCCONS `0x541D`, or TIOCSETD `0x5423`.

#### Scenario: Interactive bwrap pane retains job control

- **WHEN** an interactive pane launches under bwrap
- **THEN** its controlling terminal is retained and bwrap is not given `--new-session`

#### Scenario: Terminal injection ioctl is attempted

- **WHEN** a confined process calls `ioctl` with any listed command in the low 32 bits
- **THEN** seccomp blocks the call, including when the high 32 bits are nonzero

### Requirement: A confined pane can open only its own terminal

The Landlock policy MUST add no rule for `/dev/pts`. The helper SHALL grant read-write access and `IOCTL_DEV` only to exactly `ttyname(0)`, `/dev/tty`, and `/dev/ptmx`; nested `openpty()` MUST work through `TIOCGPTPEER`.

#### Scenario: Pane accesses its terminal

- **WHEN** a confined pane opens its controlling terminal or creates a nested pty
- **THEN** access to the three named terminal paths works and `openpty()` obtains its peer with `TIOCGPTPEER`

#### Scenario: Pane accesses another pty

- **WHEN** a confined pane attempts to open an unrelated path under `/dev/pts`
- **THEN** Landlock grants no access through a directory-wide pty rule

### Requirement: Capabilities are floored per mechanism and reported, never silently best-effort

Each Linux confinement capability SHALL be classified per profile as Required, BestEffort, or NotRequested and reported with its enforcing mechanism. `[sandbox.linux] confine` MUST accept `auto | require | off`; stable channel MUST force `off`. A Required capability with no available mechanism MUST refuse before spawn. If a Required Landlock right is only partly enforced, the helper MUST exit 126 with `landlock-partial`. Because an aggregate Landlock status cannot name a dropped right, an aggregate partial or not-enforced result while any Landlock right is Required MUST be treated as a partly enforced Required right.

#### Scenario: Required capability has no mechanism

- **WHEN** a profile requires a capability that no available mechanism provides
- **THEN** launch is refused before the payload is spawned

#### Scenario: Required Landlock right is partially applied

- **WHEN** the helper observes that a Required right was enforced only in part
- **THEN** it exits 126 with refusal code `landlock-partial`

#### Scenario: Aggregate Landlock status is partial

- **WHEN** the policy has a Required Landlock right and restriction reports aggregate partial enforcement without naming the dropped right
- **THEN** the helper exits 126 with refusal code `landlock-partial` and the payload is not executed

### Requirement: bwrap availability is proven by running it, never before the first frame

Thegn SHALL prove bwrap availability by one bounded run using the real launch flag shape, performed off the event loop. A Present result SHALL be cached for the process; an Absent result MUST be probed again after 30 seconds. Startup MUST NOT execute bwrap before the first frame.

#### Scenario: Startup displays its first frame

- **WHEN** the application starts with bwrap not yet probed
- **THEN** it renders the first frame before any bwrap execution

#### Scenario: Availability result is cached according to status

- **WHEN** the bounded real-shape probe reports Present or Absent
- **THEN** Present is retained for the process and Absent is retried after 30 seconds

### Requirement: systemd properties are verified from inside the unit; IP address properties are never emitted for the user manager

The helper MUST verify every required systemd property attestation from inside the unit before payload exec. A property with no effect MUST cause exit 126 with refusal code `attest:<name>`. User-manager units MUST NOT emit `IPAddressDeny` or `IPAddressAllow`. systemd hardening MUST remain an interactive-pane backend and MUST NOT qualify an untrusted launch class. Without user namespaces it provides no filesystem boundary, and it does not provide a private `/tmp`.

#### Scenario: systemd silently ignores a property

- **WHEN** the helper finds that an attested property had no effect inside the unit
- **THEN** launch exits 126 with refusal code `attest:<name>` before payload exec

#### Scenario: User-manager unit is composed

- **WHEN** thegn builds systemd properties for a user-manager unit
- **THEN** neither IP address property is emitted

### Requirement: A Landlock-only backend exists for hosts without user namespaces and cannot satisfy sealed

The runtime SHALL provide `Backend::Landlock` in family `Confined`, reporting `HomeView::Denied` and `FsIsolation::AccessControlled`. Since this backend cannot provide a private `/tmp`, it MUST refuse a `sealed` launch and name `private-tmp` as the missing capability. Without user namespaces it provides no filesystem boundary, so it MUST remain an interactive-pane backend and MUST NOT qualify an untrusted launch class.

#### Scenario: User namespaces are unavailable

- **WHEN** bwrap cannot run because user namespaces are unavailable and Landlock is usable
- **THEN** the Landlock backend is available with the specified home and filesystem reports

#### Scenario: Sealed profile requires private temporary storage

- **WHEN** a `sealed` profile is resolved for the Landlock-only backend
- **THEN** launch is refused with `private-tmp` identified as unavailable

### Requirement: Landlock-only egress is port-pinned and never reported as enforced

For Landlock-only launches, `network = "allowlist"` MUST lower to a TCP connect rule for the lease port and report `PortPinned`, never enforced. The launch MUST require Landlock ABI 4 or newer and `[sandbox.egress] accept_port_pin = true`; otherwise it MUST refuse. A `sealed` launch MUST refuse this mode regardless of that setting.

#### Scenario: User accepts port-pinned allowlist

- **WHEN** Landlock ABI is at least 4 and `accept_port_pin = true` for a non-sealed launch
- **THEN** only TCP connect to the lease port is allowed and the report says `PortPinned`

#### Scenario: Port pin is unsupported or not accepted

- **WHEN** ABI is below 4, consent is absent, or the profile is `sealed`
- **THEN** launch is refused and the capability is not reported as enforced

### Requirement: The egress bridge is launched by the helper and is never a child of the payload

The helper SHALL start the static `thegn-egress-bridge` using a double fork after Landlock and before seccomp. The grandchild MUST be reparented to pid 1 or the subreaper. The helper MUST wait at most two seconds for a ready byte and fail closed with exit 126 and refusal code `egress-bridge` if readiness fails.

#### Scenario: Bridge becomes ready

- **WHEN** Landlock is active and the helper starts a launch requiring the bridge
- **THEN** the bridge is double-forked before seccomp and is not a child of the payload

#### Scenario: Bridge does not become ready

- **WHEN** no ready byte arrives within two seconds
- **THEN** helper refuses with exit 126 and code `egress-bridge`

### Requirement: Host-executed caches and toolchains are not writable from standard sandboxes

Standard sandboxes MUST expose `.rustup` read-only. Extracted-source and executable stores MUST be read-only with a private upper layer; content-addressed stores MAY remain shared read-write.

#### Scenario: Sandboxed toolchain attempts mutation

- **WHEN** a process in a standard sandbox attempts to modify `.rustup` or a shared extracted-source or executable store
- **THEN** the host-executed cache remains unchanged and writes are directed to the private upper layer where configured

#### Scenario: Content-addressed store is shared

- **WHEN** a confined process uses a content-addressed store
- **THEN** that store remains shared read-write

### Requirement: bwrap panes carry a pids cap when a scope exists

bwrap panes MUST receive `TasksMax=` through their existing systemd scope when one exists. If no scope exists, the launch SHALL report an availability warning that no pids cap was applied.

#### Scenario: Pane has an existing systemd scope

- **WHEN** a bwrap pane launches inside its existing systemd scope
- **THEN** the scope carries the configured `TasksMax=` pids cap

#### Scenario: Pane has no systemd scope

- **WHEN** no existing scope can carry `TasksMax=`
- **THEN** the pane launch reports that the pids cap is unavailable

### Requirement: Sandboxed bwrap launches inherit only allowlisted environment names

Every local bwrap launch SHALL build its child environment with the pure `confine_plan::sandbox_child_env` function from curated host variable names, excluding `DISPLAY`, `WAYLAND_DISPLAY`, `XAUTHORITY`, `DOCKER_HOST`, `DOCKER_CONTEXT`, `CONTAINER_HOST`, and `DBUS_SESSION_BUS_ADDRESS`, then adding configured passthrough and spec environment. The launcher MUST NOT use `--clearenv` to place secret passthrough values in bwrap argv.

#### Scenario: Host environment contains denied names

- **WHEN** a bwrap child environment is built from a host with denied variables set
- **THEN** denied names are absent while curated names and configured passthrough and spec names are present

#### Scenario: Secret passthrough is configured

- **WHEN** a configured passthrough value is secret
- **THEN** it is delivered through the child environment without appearing in bwrap argv

### Requirement: Nested sandboxes follow one rule

`[sandbox.linux] nested_sandbox` SHALL accept `auto | deny | allow`, together with WS11 `agent_nesting`. Repository configuration MUST be limited to `deny`. A repository `agent_nesting = "both"` MUST take effect only when user configuration sets `nested_sandbox = "allow"`.

#### Scenario: Repository denies nested sandboxing

- **WHEN** a repository config sets `nested_sandbox = "deny"`
- **THEN** nested launches are denied regardless of `agent_nesting`

#### Scenario: Repository cannot widen nested sandboxing

- **WHEN** a repository config sets `nested_sandbox` to `auto` or `allow`, or sets `agent_nesting = "both"` while user config does not set `nested_sandbox = "allow"`
- **THEN** the repository value does not widen nesting and the user-config policy applies

#### Scenario: User permits repository agent nesting

- **WHEN** repository config sets `agent_nesting = "both"` and user config sets `nested_sandbox = "allow"`
- **THEN** nested agent launches are permitted

## MODIFIED Requirements

### Requirement: Containment is derived from the executed argv

The containment backend reported for a pane SHALL be derived from the argv that pane executes, not from the configured, persisted, or user-selected backend. A resolver that returns a container backend while composing a bare host shell MUST produce a `host` label. Derivation MUST consider only words in command position, so that an argument that merely contains a runtime's name — a worktree path, a git remote, an image reference — can never promote a host shell into a claimed container. Where a launch is wrapped by a transport that hands off to a runtime (`sudo -n podman`, `kubectl exec … -- podman …`, an ssh remote command), the runtime MUST still be recognised. The argv prefix whose basename is `thegn` followed by `__sandbox-exec` MUST be recognised as the Linux confinement helper. `/usr/bin/sandbox-exec` MUST continue to be recognised as Seatbelt.

#### Scenario: Linux helper argv identifies confinement

- **WHEN** a pane executes a helper argv with basename `thegn` followed by `__sandbox-exec`
- **THEN** containment identifies the Linux helper

#### Scenario: Seatbelt executable keeps its meaning

- **WHEN** a pane executes `/usr/bin/sandbox-exec`
- **THEN** containment identifies Seatbelt

#### Scenario: A requested runtime is not running

- **WHEN** a terminal is created with an explicit `podman-rootless` pick on a host with no podman
  machine running
- **THEN** the pane is labelled `host`
- **AND** the user is warned that the pane is running on the host with no kernel boundary

#### Scenario: A path named after a runtime

- **WHEN** a host shell is launched in a worktree whose path contains a segment named `docker`
- **THEN** the pane is labelled `host`

#### Scenario: Rootless and rootful podman stay distinct

- **WHEN** containment is derived for a rootless podman argv and a rootful (`sudo -n podman`) argv
- **THEN** the two produce different labels, matching their respective backends

#### Scenario: Containment invisible to the argv

- **WHEN** the backend contains through the spawn syscall rather than the argv (the native-Windows
  job-object and AppContainer backends)
- **THEN** the requested backend is reported, because argv inspection can neither confirm nor deny
  it, and this exception is documented at the derivation site

### Requirement: Backend availability diagnostics state observed evidence

Runtime diagnostics SHALL distinguish executable presence from successful availability probing. Failed probes MUST NOT be described as proof that a service is stopped or that a local executable exists on a remote host. Linux user-namespace diagnostics MUST report the observed `UsernsStatus`; `Unknown` MUST be treated as unavailable.

#### Scenario: Linux user namespace probe is unknown

- **WHEN** the Linux user-namespace probe cannot classify the observed host evidence
- **THEN** diagnostics report `UsernsStatus::Unknown` and treat user namespaces as unavailable

#### Scenario: An installed runtime fails its probe

- **WHEN** the executable exists locally but the availability probe fails
- **THEN** the warning reports unavailability and directs diagnosis of runtime health and access
