## MODIFIED Requirements

### Requirement: Backends are described by one profile table

Every runtime `Backend` SHALL have a `BackendProfile` (label, binary, family, rootful) and every per-backend decision (label, probe binary, OCI-ness, argv construction) MUST derive from it, keyed by `BackendFamily` rather than per-variant arms. Backend-specific OCI behavior MUST be data in the profile dialect, and enforcement behavior MUST be data in its manifest. There SHALL be no per-variant match arms outside the profile table. `Backend::parse` MUST use the `config_enum!` alias table; a reserved config kind parses to no runtime backend.

#### Scenario: New OCI runtime

- **WHEN** a backend is added with `family: Oci`
- **THEN** the enter-argv builder and the container-removal loops serve it with no new match arm

#### Scenario: Reserved kind has no runtime

- **WHEN** `Backend::parse("wsl")` is called
- **THEN** it returns `None`

#### Scenario: A dialect quirk is data

- **WHEN** an OCI backend needs a backend-specific behavior such as integer CPU limits or Podman's `keep-id` mapping
- **THEN** the behavior is declared by its `OciDialect` and consumers read that field without adding a per-variant match arm

### Requirement: Sealed profiles hide the host HOME

The `sealed` and `sealed-tunnel` profiles SHALL NOT expose the ambient host
`$HOME` to the sandbox, even read-only: they SHALL present a private `$HOME`
containing only a reviewed read-only allowlist of non-secret single files (each
resolved through symlinks, required to be a regular file under an approved root,
and rejected if the target is a denied credential location or a parent of one),
the worktree, and build caches. `standard` (read-only `$HOME`) and `open`
(writable) are integrity profiles and are unchanged.

The deny list SHALL be enforced at the single launch chokepoint
(`sandbox::enter_argv`, and `ensure` for containers): for a sealed spec every
mount whose host path or destination lies inside the deny list SHALL be dropped
regardless of who added it (`[sandbox] mounts` including the defaults, bound
identities, profile credential mounts, agent provider homes, cache injectors),
and a mount whose host path is or contains a protected path SHALL refuse the
launch. A sealed compose-backed spec SHALL be refused (compose volumes cannot be
verified). A non-sealed local compose spec SHALL be refused before `up` when its
effective config binds a protected host path; an uninspectable config SHALL
launch with a warning and report host-process isolation. Compose-backed OCI
launches SHALL also be refused before Compose inspection or
launch side effects whenever the resolved spec requests restrictions Compose
does not apply: read-only root, no-new-privileges, PID or per-pane resource
limits (CPU, memory, `memory_high`, or `memory_swap`), dropped capabilities,
sealed home,
host or disabled networking,
hostname filters, egress policy, a custom OCI runtime, or a VPN. A Compose
recipe that requests capability additions, port mappings, GPU access, or
`[sandbox] volumes` SHALL also be refused because Compose launch does not apply
those resolved `SandboxSpec` fields. These refusals apply before Compose
inspection or launch side effects. A Compose recipe with none of those
unsupported requests remains launchable as an explicit lower-trust escape
hatch. For a local Compose placement, before `up` thegn SHALL also refuse an
effective service environment that restores a key in the resolved
`SandboxSpec::env_block`; the check SHALL use the same resolved Compose model
that is pinned for launch. If that model cannot be inspected while blocked
keys are configured, launch SHALL be refused. Remote Compose placements remain
unverified and SHALL be reported as host-process isolation. For local Compose,
runtime inspection SHALL attest every container ID returned by the project
listing before the requested isolation class is reported; missing, extra, or
mismatched inspected IDs SHALL downgrade the report to host-process isolation.
A kept OCI container SHALL be reused for a sealed spec only when it carries
`thegn.seal_home=1` and binds exactly the required mounts, and a
non-sealed spec SHALL NOT reuse a sealed container. The devenv `/nix` bind SHALL
be tolerated only when the current spec would itself emit it. Apple containers
carry no label, so their reuse is judged on mounts alone, and a sealed Apple
container whose inspect output lacks a mounts array SHALL NOT be reused. The only exception is the managed per-account credential dir under
thegn's own state; the ambient `~/.claude` / `~/.codex` SHALL NOT be mounted.
Dropped `[sandbox] mounts` entries SHALL be listed by `thegn doctor`.

A sealed launch SHALL be refused, never run weaker and never downgraded to the
host, when the backend/config would leave `$HOME` visible or no sandbox is
produced: no filesystem boundary (host, Windows, WSL), `file_access = "all"`,
an unset or unresolvable `$HOME`, a systemd `$HOME` outside `/home`, `/root` and
`/run/user`, a systemd or OCI mount path containing whitespace, a quote, a
backslash or `:`, and a pane anchored at `$HOME`. With `[sandbox] enabled =
false` (the user's explicit choice) the profile is not enforced and `thegn
doctor` SHALL say so. The read-write automatic caches remain an integrity (not
confidentiality) exposure.

Before provider sync or projection effects, launch admission SHALL validate the
fully composed systemd mount plan, including paths contributed after initial
candidate resolution. A path systemd cannot encode safely (including `%`
specifiers, whitespace, quotes, backslashes, or `:`) SHALL refuse the candidate
before those data effects.

When `on_error = "fail"`, a VPN plan that the resolved backend or mode cannot
attach SHALL be refused before provider sync or remote worktree transfer.

#### Scenario: Credentials are unreadable in a sealed bwrap sandbox

- **WHEN** a sealed bwrap sandbox runs with canary files under `~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.config/gh` and thegn state
- **THEN** none are readable or copyable into the worktree, the host Git
  configuration remains hidden, and the worktree is usable with repo-local Git
  configuration

#### Scenario: Standard panes hide credentials and sibling repositories

- **WHEN** a standard pane runs with canary files under `~/.ssh`, `~/.aws`,
  `~/.config/gh`, `~/.gnupg`, `~/.keychain`, other thegn profile directories,
  and a sibling repository, plus readable canaries in the active thegn and
  Claude profiles
- **THEN** those paths are invisible while the active profiles stay readable,
  writes outside the worktree fail, and writes inside the worktree succeed

#### Scenario: A backend that cannot hide HOME is refused

- **WHEN** a sealed profile resolves to the host process, a Windows backend, `file_access = "all"`, or a mount covering `$HOME`
- **THEN** the launch fails closed and `thegn doctor` reports `home` as not hidden

#### Scenario: Mounts added after resolution are filtered

- **WHEN** a sealed spec gains a bound identity's ssh key, `GH_CONFIG_DIR`, `GNUPGHOME` or an ambient agent home after resolution
- **THEN** none of those paths appear in the launch argv

#### Scenario: Deny rules satisfy the sealed home requirement

- **WHEN** a sealed backend enforces HOME isolation with deny rules and reports `HomeView::Denied`
- **THEN** the backend satisfies the sealed-home requirement because host HOME contents are denied even though names remain visible

This B23 qualification means enforced denial of host HOME contents satisfies the HOME condition even when host HOME names remain visible. All other sealed-launch refusal conditions above remain in force.

#### Scenario: Managed account home is exposed through the thegn state exception

- **WHEN** a sealed launch selects a managed account with a credential home under thegn's own state
- **THEN** only that managed account home may use the existing sealed-profile state exception
- **AND** the ambient host agent home remains hidden

#### Scenario: Unmanaged account home cannot expose ambient credentials

- **WHEN** a sealed launch selects an unmanaged account whose credentials reside in an ambient host agent home
- **THEN** the ambient home is not mounted into the sealed sandbox
- **AND** the launch does not claim that those credentials were made available

## ADDED Requirements

### Requirement: Every backend declares an enforcement manifest

Every backend SHALL declare every column of the fixed `EnforcementManifest` schema. The manifest SHALL describe backend-level enforcement and support; host-dependent probe results SHALL be represented as overlays and SHALL NOT be manifest columns. The isolation floor, sandbox matrix, `Capabilities`, `egress_for`, and doctor output SHALL derive backend claims from the manifest.

#### Scenario: Matrix derives from the manifest

- **WHEN** the isolation floor, sandbox matrix, `Capabilities`, `egress_for`, or doctor reports a backend
- **THEN** each backend claim is derived from that backend's enforcement manifest

#### Scenario: Host-dependent state is an overlay

- **WHEN** a host probe reports state such as a `ConfineReport`
- **THEN** that state is overlaid for the host's effective truth and is not added as an enforcement manifest column
