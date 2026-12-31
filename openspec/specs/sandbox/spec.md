# Sandbox

## Purpose

Each worktree's interactive process can run inside an isolation backend so that
untrusted or experimental work is contained, while the worktree itself stays on
the host so host-side git reads keep working. Backend selection degrades
gracefully across the available container/sandbox runtimes.

## Requirements

### Requirement: OCI sandbox names distinguish exact worktree and profile identities

Generated OCI sandbox names SHALL use a bounded readable prefix and a
versioned digest over the exact worktree path bytes. Profile-specific names
SHALL include a worktree locator token and digest the length-delimited profile
and worktree identities together. Default and named-profile container names,
including their legacy agent and VPN companion suffixes, SHALL fit the strict
63-character Apple container name limit. The default VPN hostname SHALL also
fit 63 characters. Names are locators; ownership and reuse checks remain
responsible for authenticating a runtime object before it is used or removed.

#### Scenario: Worktree paths have slug aliases

- **WHEN** two worktree paths differ only by separators, punctuation, case, or
  Unicode byte representation
- **THEN** their generated sandbox names differ

#### Scenario: Profile and worktree delimiters are ambiguous

- **WHEN** two profile/worktree pairs have the same concatenated display text
- **THEN** their generated sandbox names differ

#### Scenario: Worktree path cannot be displayed as UTF-8

- **WHEN** a caller creates a name from a platform path containing non-UTF-8
  bytes
- **THEN** the exact path bytes contribute to the generated identity digest

#### Scenario: Container name input is empty or overlong

- **WHEN** a worktree has an empty or very long path
- **THEN** the generated OCI name remains non-empty and no longer than 63 characters

#### Scenario: Default and named profile companions fit Apple limits

- **WHEN** thegn generates default-profile or named-profile container names
- **THEN** the main name and agent/VPN companion names remain no longer than 63 characters

#### Scenario: VPN hostname defaults from a long locator

- **WHEN** a VPN hostname defaults from a locator or an explicit provider hostname exceeds 63 bytes
- **THEN** the generated hostname is shortened with a collision-resistant digest and remains no longer than 63 bytes

### Requirement: Sandbox GC quarantines ambiguous legacy locators

Sandbox garbage collection SHALL leave non-v2 names unverified for explicit
migration. A v2 removal candidate SHALL require a valid main-role and
worktree-identity label that proves the owner is no longer active. Missing,
legacy, malformed, or unreadable labels SHALL leave the candidate unverified.

#### Scenario: A legacy name has no authenticated worktree identity

- **WHEN** GC finds an orphan-looking container whose name is not a v2 locator
- **THEN** GC reports it as unverified and does not remove it

#### Scenario: Ownership labels are absent or ambiguous

- **WHEN** a v2 candidate has missing, malformed, unreadable, or non-main ownership labels
- **THEN** GC reports it as unverified and leaves it in place

### Requirement: Sandboxed SSH preserves supported config includes

When preparing SSH configuration for sandboxed Git, thegn SHALL inline
well-formed top-level `Include` arguments, including double-quoted paths with
spaces. It SHALL decline to prepare the generated config when an `Include`
occurs inside a `Host` or `Match` section, because flattening can change the
scope and keeping the directive live can reference a file unavailable in the
sandbox. After inlining each top-level include, it SHALL restore the all-host
scope before processing following top-level directives, because included files
may end inside a `Host` or `Match` section. It SHALL preserve a top-level
include directive whose arguments it cannot safely parse.

#### Scenario: Quoted top-level include is available to sandboxed SSH

- **WHEN** the SSH config has `Include="config.d/team keys.conf"` and that
  include can be read by the host
- **THEN** the included settings remain in the prepared SSH config

#### Scenario: Conditional include is declined instead of changing scope

- **WHEN** `Include=extra` occurs under `Host a`, `extra` contains `Host *`,
  and a `Port` directive follows the include
- **THEN** thegn does not create a generated SSH config and warns that the
  config could not be safely flattened

### Requirement: Atuin history is isolated from pane credentials

A local standard pane MAY write to the host Atuin history directory, but it
MUST NOT read Atuin key, session, or metadata files. The writable directory SHALL follow
Atuin's selected data layout, including `ATUIN_HOME`, `data_dir` in its
configuration, `~/.atuin/data`, and the legacy XDG fallback, and SHALL respect
explicit Atuin data-root environment overrides.
Symlinked data leaves SHALL be followed only when their resolved target stays
inside the host home. A sealed local worktree file-access pane SHALL receive a
private writable Atuin home per worktree with automatic sync disabled and no
host history mounted. Other sealed placements SHALL not receive a host Atuin
store.
Provisioning SHALL copy only Atuin configuration and authentication files and
MUST NOT copy history databases.

#### Scenario: Standard can append without using host Atuin credentials

- **WHEN** an Atuin-enabled standard pane writes history
- **THEN** the selected host history store is writable while the key and session
  files are hidden

#### Scenario: Atuin legacy and current layouts work

- **WHEN** the current `~/.atuin/data` layout exists, or only the legacy XDG
  Atuin directory exists
- **THEN** the existing selected data directory is mounted writable

#### Scenario: Symlinked Atuin data leaf stays in the home

- **WHEN** the selected Atuin data leaf is a symlink to a directory inside the
  host home
- **THEN** the resolved directory is writable at the selected namespace path
  and the report does not create or modify host directories

#### Scenario: Sealed Atuin state is private

- **WHEN** a sealed pane starts Atuin
- **THEN** it writes to a per-worktree private store with automatic sync disabled
  and cannot read the host's history or credentials

#### Scenario: Provisioning omits history databases

- **WHEN** Atuin authentication is provisioned
- **THEN** authentication files may be copied but history databases are absent
  from the staged payload

### Requirement: Escape hatches are owner-controlled and visible

Sandbox weakening settings SHALL be controlled by trusted owner configuration
or an explicit owner launch choice. Repo overlays SHALL NOT disable the
sandbox, choose a host backend, lower the isolation floor, select the open
profile, add environment passthrough, or apply mounts without trust approval.
Pane process environment overlays SHALL NOT carry `THEGN_SANDBOX_*` controls
into nested thegn processes. `thegn doctor` and `thegn doctor --json` SHALL
list active configured escape hatches, and the active tab bar SHALL mark an
observed host launch as `(host!)` while leaving never-launched panes unknown.

#### Scenario: Repo overlay requests escape hatches

- **WHEN** a repo overlay requests disabled containment, a host backend, a
  weaker floor/profile, extra mounts, or environment passthrough
- **THEN** the request is denied or held behind trust approval and does not
  weaken the trusted sandbox configuration

#### Scenario: Pane environment carries sandbox controls

- **WHEN** a pane launch environment includes a `THEGN_SANDBOX_*` variable
- **THEN** the PTY spawn boundary removes it before starting the child process

#### Scenario: Owner escape hatch is active

- **WHEN** the owner configuration enables an escape hatch
- **THEN** doctor identifies the active hatch as a warning, and an observed
  host launch is shown as `(host!)` in the active tab bar

### Requirement: Graceful backend selection

The default backend chain SHALL be `podman-rootless` -> `podman-rootful` ->
`docker` -> `apple` -> `bwrap` -> `jobobject`, with no host fallback, and
selection MUST fall back to the next backend when a runtime is unavailable.
An `auto` selection MUST reach the host only when the configured chain names
`host`/`none` and the floor in force is `off` (sandboxing is disabled,
`backend = "none"`, the run-on-host pin is set, or `isolation_floor = "off"`).
When sandboxing is enabled and no floor is configured, the default floor SHALL
be `shared-kernel` and a miss MUST refuse the launch. `failover = "auto"` MUST
NOT authorize host execution. Every fallback MUST be reported truthfully: the
containment reported for a launch MUST describe what that launch actually
entered, never what was requested.

`on_missing = "fail"` SHALL apply only after the explicit backend and every
chain candidate have been tried. When only the host remains, including through a
`host`/`none` chain entry, the affected launch or command MUST be refused with a
message naming the policy. The process MUST NOT exit because of the refusal.

#### Scenario: Missing policy refuses the launch, not the process

- **WHEN** no runtime is available and `on_missing = "fail"`
- **THEN** that launch or command is refused, even if `backend_chain` names
  `host` and `isolation_floor = "off"`
- **AND** thegn keeps running, and `doctor` completes and reports the
  stage-worker row as `sandbox-refused` with the reason

#### Scenario: Later candidate satisfies the missing policy

- **WHEN** the explicit backend is unavailable, a later `backend_chain` entry is
  available, and `on_missing = "fail"`
- **THEN** the miss is warned and the launch uses the later backend

#### Scenario: Preferred runtime missing

- **WHEN** podman is not installed but docker is
- **THEN** the worktree process launches under docker

#### Scenario: Standalone terminal retries a runtime that stopped after selection

- **WHEN** an automatic standalone terminal selection chooses an OCI runtime
  daemon or namespace backend that becomes unavailable before launch
- **THEN** launch preparation invalidates that backend's cached availability,
  retries the configured backend chain once, and applies the same home and
  isolation-floor admission to the retry
- **AND** an explicit backend choice is not retried, and a second unavailable
  candidate halts launch
- **AND** OCI preflight checks the daemon target in the resolved sandbox spec,
  while bwrap preflight checks every namespace required by the selected network
- **AND** an indeterminate preflight error halts launch without automatic
  fallback

#### Scenario: No runtime available

- **WHEN** no runtime is available, `backend_chain` names `host`,
  `isolation_floor = "off"`, and `on_missing` is not `fail`
- **THEN** the process runs with backend `none` on the host and the worktree is
  still usable

#### Scenario: Default floor refuses the host

- **WHEN** no runtime is available and the default configuration has no
  explicit floor
- **THEN** the launch is refused under the default `shared-kernel` floor, with
  the opt-outs named: `isolation_floor = "off"`, `enabled = false`,
  `backend = "none"`, or run on host

#### Scenario: Unreadable worktree environment selection halts its launch

- **WHEN** a worktree launch that resolves its execution environment cannot
  read the worktree pin or sandbox profile pin from the state database
- **THEN** the launch halts with a typed message naming the read error and the
  pin-clear recovery command, on every channel and for local worktrees too,
  rather than resolving the default environment
- **AND** explicit command splits that launch directly with `spawn_argv_env_in`
  do not use this environment-resolution halt

#### Scenario: Doctor gives a macOS-valid floor remedy

- **WHEN** `thegn doctor` reports a missed `shared-kernel` floor on macOS
- **THEN** its advice names Apple `container`, podman with `podman machine`,
  or Docker Desktop as a supported local remedy
- **AND** the advice does not recommend Linux-only `bwrap`

#### Scenario: Terminal backend miss uses the sandbox halt route

- **WHEN** a standalone terminal requests a sandbox backend but no configured
  backend is usable, and its floor refuses a host process
- **THEN** launch preparation returns a typed `SandboxHalt` naming the requested
  backend and the available install/start fixes
- **AND** the terminal pane does not receive a host launch spec

#### Scenario: Clean host with no backend names the fix and offers run on host

- **WHEN** a local launch halts because no backend is ready on the host (for
  example a fresh Mac without Apple `container`, podman or docker), under any
  `failover` mode
- **THEN** the halt names the backends thegn can use and the install/start
  command for each (on macOS `brew install podman && podman machine init &&
podman machine start`, or Apple `container`), the modal offers `[h] run on
host` with the caveat that the pane runs with no sandbox, the choice pins
  that worktree or path-less terminal group for the current session, and nothing
  is persisted
- **AND** `thegn doctor` reports the same missing-backend fix on its
  containment row

#### Scenario: Doctor names absent local tools

- **WHEN** `thegn doctor` runs with sandbox runtimes, SSH, or Nix unavailable
- **THEN** its core dependencies section names each absent local tool — podman,
  docker, bwrap, systemd-run, ssh, nix, and git — and gives an install hint
  without exposing a spawn error or panicking

#### Scenario: Required missing launch executable halts with an install hint

- **WHEN** a launch requires a local sandbox runtime, SSH client, or Git for
  remote worktree sync and that executable is missing
- **THEN** the launch returns a typed sandbox halt naming the missing executable
  and an install hint, without exposing a raw spawn error or silently starting
  an unintended host shell

#### Scenario: SSH env host without a container runtime names backend none

- **WHEN** an `[env.<name>] placement = "ssh"` launch halts because no
  container runtime was found on the remote host
- **THEN** the halt names `[env.<name>.sandbox] backend = "none"` with the
  caveat that the pane runs with no sandbox, the modal offers `[h] run on host`,
  and that choice runs the pane bare on the ssh host (never as a local shell)
  for the current session only, with nothing persisted
- **AND** `thegn doctor` lists each such ssh env with bounded probes for
  reachability, `mosh-server`, `dtach` and a container runtime

#### Scenario: Explicit unreachable backend is reported as host unreachable

- **WHEN** a remote placement's explicit backend probe is unreachable and the
  configured backend chain contains no suitable backend
- **THEN** the sandbox halt reports the remote host as unreachable rather than
  claiming that no runtime is installed

#### Scenario: Doctor freshly probes SSH hosts after an earlier persistence failure

- **WHEN** `thegn doctor` reports the remote sandbox runtime for an ssh
  `[host.*]` whose persistence probe failed earlier in the same run
- **THEN** the first backend in its sandbox chain is still freshly probed, not
  synthesized from the persistence result
- **AND** when that fresh probe returns `Unreachable`, later backends in the
  chain are not probed and are reported as
  `unreachable (not probed: earlier backend probe was unreachable)` in text and
  `"unreachable (not probed)"` in JSON, distinct from an observed `unreachable`

#### Scenario: Doctor names the failed hop behind a jump host

- **WHEN** `thegn doctor` finds an SSH target with a `jump_host` unreachable
- **THEN** it probes the jump host on its own with a bounded ssh call and
  reports either that the jump host is not reachable, or that the jump host is
  reachable and the target behind it is not
- **AND** the target's `ssh_persistence` JSON row carries the answer as
  `jump_host_reachable`, which is absent when the jump host was not probed

#### Scenario: Doctor bounds ControlMaster and systemd slice checks

- **WHEN** `thegn doctor` checks SSH ControlMaster status or the live
  `thegn.slice` properties
- **THEN** each check is bounded and best-effort, a timed-out ControlMaster
  check reports its status as unknown, and unavailable or incomplete slice
  properties are reported as unreadable without claiming that no user manager
  exists or comparing partial values for drift

#### Scenario: SSH env without a usable persistence transport warns before refusing a pane

- **WHEN** `thegn doctor` probes a reachable SSH env without `dtach`, and the
  env is not configured to use an available `mosh-server`
- **THEN** doctor warns that the SSH pane will be refused and names
  `brew install dtach`, `apt install dtach` with `dtach` on the non-interactive
  SSH PATH as fixes; when mosh is already configured, it also mentions the
  local mosh client and remote `mosh-server`, and gives generic `dtach` and
  PATH guidance

#### Scenario: SSH pane refuses when neither persistence tool is available

- **WHEN** an SSH pane cannot use `dtach` and cannot start `mosh-server`
- **THEN** the launch prints an actionable warning and exits before running
  the remote command

#### Scenario: SSH pane persistence is scoped to its connection target

- **WHEN** two SSH placements launch the same backend command through different
  connection settings, such as different ports, jump hosts, identities, or SSH
  config files
- **THEN** each placement uses a distinct dtach session so reattaching one
  target cannot attach to the other target's pane

#### Scenario: Remote parity recognizes SSH environments

- **WHEN** the remote parity harness preflights an `[env.<name>]` with
  `placement = "ssh"`
- **THEN** `thegn doctor --json` includes a `remote_live` row with provider
  `ssh`, and the harness runs its remote commands through that environment's
  configured SSH target without treating it as a provider-ledger sandbox

#### Scenario: Remote live readiness reports unknown bindings when worktrees cannot be read

- **WHEN** a provider env has a nonempty sandbox ledger and `thegn doctor`
  cannot read the worktree table
- **THEN** its `remote_live` row has `unbound: []` and
  `unbound_error: "could not read worktrees"`
- **AND** the text report classifies unbound sandboxes as unknown with the
  reason `could not read worktrees`

### Requirement: Sandbox truth recognizes wrapped runtimes

Containment observation SHALL follow pass-through command wrappers and skip
values consumed by their options, including `sudo -u/-g/-C`, `nice -n`, and
`env -u/-C`, so a wrapped runtime is reported as the runtime actually invoked.

#### Scenario: Wrapper option value precedes the runtime

- **WHEN** a launch argv contains `sudo -u root podman`, `nice -n 5 bwrap`, or
  `env -u HOME docker`
- **THEN** containment observation reports podman, bwrap, or docker

### Requirement: Runtime exposure warnings resolve host paths

`config validate` and `thegn env show` SHALL resolve mount host paths,
`$XDG_RUNTIME_DIR` and home through symlinks, with lexical normalization when
paths cannot be fully resolved, before checking whether a mount exposes the
runtime directory or makes `~/.claude-profiles` writable.

#### Scenario: A mount reaches the runtime directory through a symlink

- **WHEN** a configured mount source is a symlink to an ancestor of
  `$XDG_RUNTIME_DIR`
- **THEN** `config validate` and `thegn env show` warn that the mount exposes
  the runtime directory

### Requirement: User namespace status does not report cache contention

Concurrent bwrap user namespace status requests SHALL wait for the memo lock or
share a single probe, rather than return a transient `Unknown` status because
another request holds the cache.

#### Scenario: A status request arrives during a cache update

- **WHEN** another thread holds the user namespace status cache lock
- **THEN** the request waits and returns the cached or newly probed status

### Requirement: Remote parity self-test tolerates host load

The local remote-parity self-test SHALL allow up to five minutes for daemon
startup and up to 30 seconds, shared across both sessions, for initial attach
repaints. If an attach subprocess exits before repainting, the driver SHALL
retry it within that shared readiness budget and report its last error if the
budget expires. The driver SHALL wait for a bounded quiet period after command
completion markers before comparing captured output. For P08, after sending
Ctrl-\\ the driver SHALL wait until both shell prompts repaint before sending
the completion markers, so each compared region includes the completed
foreground command's prompt repaint.

#### Scenario: Daemon becomes ready after a slow start

- **WHEN** the local daemon answers its first session-list request within five
  minutes
- **THEN** the self-test continues without failing on the previous 60-second
  startup deadline

#### Scenario: A signal returns both shells to their prompts

- **WHEN** P08 sends Ctrl-\\ to the foreground sleep command
- **THEN** the parity driver waits until both shells repaint their prompts
  before delimiting and comparing the captured output

### Requirement: TUI parity probe reports skipped runs consistently

The remote TUI parity probe SHALL retain JSON status `SKIP` when no known shell
prompt appears before its deadline or when the prompt appears but the ready
command does not run. By default, `SKIP` SHALL exit successfully. With
`--require-prompt`, every `SKIP` SHALL exit nonzero. The JSON status SHALL
remain `SKIP` in both modes. `PASS` SHALL exit successfully and `FAIL` SHALL
exit nonzero.

#### Scenario: A no-prompt run is optional by default

- **WHEN** the probe times out before a known shell prompt appears
- **THEN** its JSON status is `SKIP` and its exit code is zero

#### Scenario: Strict mode rejects every skipped run

- **WHEN** `--require-prompt` is enabled and the probe reports `SKIP`, either
  because no prompt appeared or because the ready command did not run
- **THEN** its JSON status remains `SKIP` and its exit code is nonzero

#### Scenario: Chain without host refuses

- **WHEN** no backend is runnable and the configured `backend_chain` does not name `host`
- **THEN** the launch halts with an actionable error and no host shell is opened

#### Scenario: Failover auto does not authorize the host

- **WHEN** a selected env is undefined, or a provider/ssh/k8s env fails to come
  up, and `failover = "auto"`
- **THEN** the launch halts rather than degrading to a host shell

#### Scenario: Malformed repo overlay halt respects the failover mode

- **WHEN** a malformed repo overlay drops a non-local env selection under
  `failover = "halt"` or `failover = "ask"`
- **THEN** the halt modal shows the repo overlay repair before any runtime
  marker check, does not offer the run-on-host choice under `halt` even when
  the overlay path contains a runtime marker, and offers it under `ask`

#### Scenario: Provider token halt remedy ignores the token source name

- **WHEN** a provider env halts because its configured `api_key_env` source
  cannot be resolved and that source contains words such as `balance`,
  `mosh-server`, or `its selection was dropped`
- **THEN** the halt is classified as an auth halt whose remedy names the
  provider token and never advises topping up the account, defining the env,
  or installing `mosh-server`
- **AND** the `mosh-server` install hint appears only on a remote halt whose
  reason reports a missing remote `mosh-server`

#### Scenario: Fallback is reported, not hidden

- **WHEN** an explicit floor has `on_floor_miss = "degrade"` (or the floor is
  `off`) and a terminal tab's backend pick cannot be honoured
- **THEN** the launch is labelled `host`, is flagged as degraded, and carries a warning naming the
  backend that was unavailable

### Requirement: Host pane CPU scope checks are bounded and reused

When a local host pane needs a systemd CPU scope, the systemd user-manager
usability check SHALL have a finite deadline and SHALL be reused briefly only
for the user-manager environment that was checked. A failed scoped pane open
SHALL invalidate the manager key used to compose that launch so a later open
can probe again. A normal shell exit status SHALL NOT invalidate the result.
Concurrent probes for one manager SHALL NOT republish a result from before an
invalidation. Cold and expired control-API probes SHALL run outside async
request workers, including raw session opens and forks.
When the scope check is unavailable or fails, the pane SHALL keep the existing
plain-shell fallback behavior.

#### Scenario: A stopped user manager does not stall a host pane open

- **WHEN** a host pane needs a CPU scope and the user manager is stopped or
  unresponsive
- **THEN** the scope check finishes within its deadline and the pane uses the
  existing fallback

#### Scenario: A recent check is reused only for the same manager

- **WHEN** another host pane opens before the scope-check result expires with
  the same runtime directory and bus address
- **THEN** it reuses that result without launching another probe
- **AND** a changed runtime directory or bus address requires a new probe

#### Scenario: A failed scoped pane open clears its cached check

- **WHEN** a pane launch using a cached systemd scope fails
- **THEN** the cached result for the current user manager is discarded
- **AND** the next host pane open probes that manager again

### Requirement: Provider panes need no remote preinstall

Sprites SHALL use the host's bundled static `thegn-musl` resident bridge,
upload it to a digest-addressed path through a staged file, verify its SHA-256
before publishing it, and verify it again before every launch. Vercel SHALL
run its bridge through the host-side `vercel-exec` and provider exec API,
without installing a resident executable in the sandbox.

#### Scenario: A fresh Sprites sandbox gets a verified bridge on demand

- **WHEN** a Sprites pane opens in a fresh sandbox and the host has the bundled
  static bridge
- **THEN** the bridge is uploaded and verified without any manual remote
  install, and it does not run when its digest does not match

#### Scenario: A fresh Vercel sandbox needs no resident executable

- **WHEN** a pane opens in a fresh Vercel sandbox
- **THEN** `vercel-exec` uses the provider API without preinstalling or retaining
  a bridge executable in the sandbox

### Requirement: Autonomous workers use one credential-free boundary

Issue, merge, PR, CI, and review handoffs SHALL use the shared autonomous
worker profile by default: credential-free environment, sealed HOME, no
network, exact task-worktree filesystem scope plus immutable tooling, and a
minimum `shared-kernel` isolation floor with fail-closed admission. Host HOME,
credential files, Git global/system config, agent/keychain/control sockets,
cloud/container credential paths, proxy tokens, unrelated repositories, and
runtime state SHALL not be inherited. Prompt fields and checked-out content
SHALL be treated as hostile data and SHALL not change the profile.

#### Scenario: Autonomous worker has no ambient host channels

- **WHEN** an autonomous handoff is admitted with default policy
- **THEN** the worker sees only its task worktree and immutable tooling, cannot
  reach host HOME, credential/config directories, control sockets, or network,
  and Git uses isolated config with credential helpers disabled

#### Scenario: Missing isolation holds the handoff

- **WHEN** the required autonomous profile or minimum isolation floor cannot be
  established on Unix, Windows, local, SSH, provider, or degraded paths
- **THEN** the handoff is held as infrastructure and no host fallback runs

#### Scenario: Opt-out is explicit

- **WHEN** a trusted operator explicitly disables the worker sandbox or floor
- **THEN** the run is marked as a degraded credential-free host path and the
  opt-out cannot be supplied by checked-out repository content

### Requirement: Forge credentials stay on the host unless the git policy grants them

Sandbox and provider-provisioning environments SHALL withhold forge token
variables (`GH_TOKEN`, `GITHUB_TOKEN`, `GH_ENTERPRISE_TOKEN`,
`GITHUB_ENTERPRISE_TOKEN`, `GITLAB_TOKEN`, `GITLAB_ACCESS_TOKEN`,
`OAUTH_TOKEN`, `CI_JOB_TOKEN` and `GL_TOKEN`) whenever the git policy does not
grant a host token, even when a trusted `[sandbox] env_passthrough` explicitly
lists them. Only `mode = "full"` with `credential = "repo-token"` or
`"user-token"` SHALL forward them.

#### Scenario: Explicit passthrough still withholds glab token names

- **WHEN** a trusted `[sandbox] env_passthrough` explicitly lists
  `GITLAB_ACCESS_TOKEN`, `OAUTH_TOKEN` or `CI_JOB_TOKEN` and `[sandbox.git]`
  keeps the default `credential = "none"`
- **THEN** sandbox and provider-provisioning environments receive none of them,
  and only `mode = "full"` with `credential = "repo-token"` or `"user-token"`
  forwards them

### Requirement: Portable sandbox intents use a pinned, path-free wire

A portable sandbox launch intent SHALL use wire version 1 until a separately
specified version is introduced. A version-1 decoder MUST reject other wire
versions and unknown fields. Mounts SHALL be named by role and configured name,
not by host path; the intent MUST NOT carry host paths, credentials, or
executable paths. A receiving target MAY raise the carried isolation floor but
MUST NOT lower it.

#### Scenario: Unsupported intent version is refused

- **WHEN** a target decodes a portable intent with a version other than 1
- **THEN** decoding fails before the intent can be resolved or launched

#### Scenario: Role-based mounts cross targets

- **WHEN** a portable intent describes its worktree and user mounts
- **THEN** the wire contains mount roles and configured user-mount names without host paths

#### Scenario: Receiving target keeps the floor

- **WHEN** a portable intent reaches a target with a stricter local isolation floor
- **THEN** resolution uses the stricter of the carried and local floors

### Requirement: Worktree stays on the host and is bind-mounted

A sandboxed worktree SHALL remain on the host filesystem and MUST be bind-mounted into the container at its real host path, so host-side git reads and the compositor continue to operate on the same files.

#### Scenario: Host git reads remain coherent

- **WHEN** a worktree process runs inside a container backend
- **THEN** the worktree is bind-mounted at its real path and git status/diff read
  from the host see the same working tree the sandboxed process edits

### Requirement: Explicit mount remaps survive a covering source bind

Mount resolution SHALL retain an explicit `host:dest` mount whose source lies
under an already-bound host path when that existing mount exposes the source at
a different guest path, so the requested destination is still bound. An
explicit path-preserving mount whose guest path matches the covering mount's
host projection SHALL remain deduplicated. A remap destination inside an
existing read-only bind SHALL be retained only when the destination mountpoint
already exists in that bind's host tree, because bwrap cannot create it there.

#### Scenario: Explicit read-only remap beneath an already bound source

- **WHEN** `mounts` contains `~/data:/data:ro` and the standard read-only
  `$HOME` bind already exposes `~/data` only at `$HOME/data`
- **THEN** the effective mount plan retains the remap and binds `~/data` at
  `/data` in the guest

#### Scenario: Path-preserving entry under a covering bind is deduplicated

- **WHEN** `mounts` contains a read-only mount for a path already bound at the
  same guest path by a covering parent mount
- **THEN** the effective mount plan omits the duplicate entry

#### Scenario: Remap destination missing from a read-only bind is omitted

- **WHEN** `mounts` contains `~/data:~/alias:ro` and `~/alias` does not exist
  in the host `$HOME` tree bound read-only in the guest
- **THEN** the effective mount plan omits the remap rather than emitting a
  destination bwrap cannot create

### Requirement: Sandbox environment names are safe to render

Before constructing either sandbox entry mode, thegn SHALL validate every name
in `SandboxSpec.env_overrides` and `SandboxSpec.env_block` as
`[A-Za-z_][A-Za-z0-9_]*`, and SHALL reject override values containing NUL.
Invalid environment input SHALL produce a typed refusal whose diagnostics do
not include the offending name or value. Valid override values SHALL retain
their bytes, including empty strings, quotes, spaces, and newlines. Entry
scripts SHALL unset blocked names before applying overrides and run the init
script after both operations.

#### Scenario: Invalid environment input is refused without disclosure

- **WHEN** either environment name set contains a name outside the allowed
  syntax, or an override value contains NUL
- **THEN** guarded sandbox entry returns a typed refusal without echoing the
  offending name or value

#### Scenario: Valid overrides retain their value and initialization order

- **WHEN** a blocked inherited name also has a valid override containing shell
  quotes, an empty value, or newlines
- **THEN** the blocked inherited value is removed, the override is applied
  byte-for-byte, and the init script observes the override

### Requirement: Live directly managed OCI containers require a verified worktree owner

Before reusing or replacing a running non-Apple OCI sandbox container that
thegn manages directly, thegn SHALL verify that its `thegn.worktree` label
matches the versioned digest of the requested sandbox's encoded worktree path.
A foreign, missing, or unreadable owner SHALL cause launch refusal while
leaving the live container untouched. Legacy containers without an owner label
require explicit migration. Compose-managed containers remain outside this
guarantee because Compose has a separate lifecycle path. Apple's runtime has no
verified owner label or complete live-policy interface, so a running Apple
container MUST NOT be reused or removed automatically. thegn SHALL refuse the
launch and leave the container and workspace data untouched. A fresh Apple
container remains usable after the create path verifies its mounts.

The `thegn.policy` reuse label SHALL cover every static input that changes
container isolation, including the host home root used to derive sealed-home
masking. Secret per-launch environment values and the container locator SHALL
remain outside the fingerprint.

#### Scenario: A colliding name points to another worktree

- **WHEN** a running container has matching mounts and policy but its owner
  label names a different worktree
- **THEN** the launch is refused before reuse and the running container remains
  untouched

#### Scenario: A directly managed legacy container has no owner label

- **WHEN** a running, directly managed non-Apple container has no readable
  worktree owner label
- **THEN** the launch is refused and the container is retained for explicit
  migration

#### Scenario: Sealed home root changes

- **WHEN** a retained OCI container was created with a different sealed host
  home root than the current launch
- **THEN** the policy fingerprint differs and the container is recreated

### Requirement: Fallback subprocess readers distinguish read errors from EOF

The fallback subprocess reader SHALL report a non-interrupted read error as
terminal completion for that stream without reporting EOF. During reader grace,
the fallback supervisor SHALL stop counting a failed stream toward the grace
wait; completion of other piped streams continues to determine the wait.

#### Scenario: A fallback pipe reader fails

- **WHEN** a fallback reader encounters a non-interrupted read error
- **THEN** that stream stops contributing to the reader-grace wait and its
  capture does not report EOF

### Requirement: Fallback supervisor drains backed-up output completely

The fallback supervisor SHALL drain reader output in bounded batches without
sleeping between batches while a full batch was handled, still checking cancel,
timeout and quiesce deadlines between batches, and SHALL keep draining while it
waits for the process tree to settle after termination. Each batch SHALL be
fully processed even when one or more `HeadOrFail` chunks overflow; overflow
reporting SHALL NOT prevent the supervisor from checking its deadlines after
the batch. After supervision, the final drain SHALL consume all available
messages in each bounded batch, including messages after an overflow. When no
process can still hold a pipe, the final drain SHALL continue through finite
backlog and EOF even if its wait budget expires. When survivors may hold a
pipe, the budget SHALL bound waiting for further output and continuous output;
at cutoff, the final drain SHALL still process one complete bounded batch.
Waiting for an empty channel SHALL be bounded by `reader_grace` when survivors
may hold the pipe and by the larger of `reader_grace` and `kill_settle` when
nothing remains alive. Captured bytes SHALL obey each stream's configured
retention cap, while `total` SHALL count all drained bytes, including bytes
discarded after that cap is reached.

#### Scenario: A quiesce-zero command writes far more than one batch and exits

- **WHEN** a fallback-supervised command with `quiesce_after_leader` of zero and
  `reader_grace` of zero writes hundreds of KiB and exits with no survivors
- **THEN** the capture holds every byte written, reports EOF, and a `HeadOrFail`
  overflow anywhere in that output ends the run with `OutputLimit`

### Requirement: Fallback subprocess stdin writers have bounded shutdown

The fallback subprocess supervisor SHALL stop and join its stdin feeder before
returning, even when a descendant survives and retains the stdin pipe. Shutdown
SHALL cancel a pending synchronous pipe write, preserve the number of bytes
accepted and the terminal feed status observed before cancellation, and release
the caller's input before return. Deliberate detach SHALL leave descendants
running while closing only the supervisor's stdin writer.

#### Scenario: A detached descendant retains stdin without reading

- **WHEN** the leader exits and a surviving descendant retains stdin without
  reading it
- **THEN** the supervisor returns within the bounded shutdown interval, the
  feeder has stopped and released its input, and the descendant remains alive

### Requirement: Projection transports have bounded process ownership

SSHFS mount and unmount commands and remote sync transports SHALL run through
the shared bounded subprocess runner, with a finite deadline, concurrently
drained bounded diagnostics, and process-tree termination on timeout or
cancellation. Transport diagnostics SHALL neutralize terminal control and
format characters before reaching errors or logs. Projection transport commands
SHALL refuse to start on platforms where the runner cannot terminate the whole
process tree. An SSH projection destination SHALL be a `[user@]host` name whose user and
host components do not begin with `-` and contain no whitespace, control
characters, path or operand separators; a colon or brackets are allowed only in
a valid IPv6 literal (bare or bracketed). A destination that does not match
this grammar SHALL be refused before any manifest or mountpoint side effect.

### Requirement: Staged sync pulls preserve displaced working copies

When a staged initial sync pull replaces its mountpoint, thegn SHALL remove the
displaced directory only when it is empty. A displaced nonempty directory SHALL
remain on disk for recovery and SHALL be identified in a warning.

#### Scenario: A concurrent writer leaves data in the displaced copy

- **WHEN** a staged initial pull promotes its completed tree and the displaced
  mountpoint contains files written during the pull
- **THEN** the new tree is published, the nonempty displaced copy remains on
  disk, and the warning identifies its path for recovery

#### Scenario: A descendant holds a projection pipe open

- **WHEN** an SSHFS or rsync command exits while a descendant retains a captured pipe
- **THEN** the projection operation returns within its configured deadline and does not
  wait indefinitely for EOF

#### Scenario: The platform cannot terminate a projection process tree

- **WHEN** a projection transport is requested on a platform without whole-tree
  termination support
- **THEN** the command is refused before spawn and reports that bounded process-tree
  termination is unavailable

### Requirement: Sync projection refuses unsafe re-pulls

A `sync` projection SHALL stage its initial pull before replacing the empty
local working copy. It SHALL refuse to pull into a working copy that already
exists, including a claimed working copy, because it has no durable baseline to
distinguish unchanged cached files from local edits and cannot exclude writes
from an already-open pane during a transfer. The refusal SHALL list a bounded,
terminal-safe subset of the local paths found and SHALL leave the local and
remote trees untouched. Before pushing on refresh or close, it SHALL refuse a
working copy that is missing, a symlink, or not owned by the current user.

#### Scenario: A cached file was deleted remotely

- **WHEN** a file remains in the local cache after it was deleted remotely and
  the projection is mounted again
- **THEN** the mount reports the cached path and neither pushes the cache nor
  pulls into the working copy

#### Scenario: A local edit might be skipped by rsync

- **WHEN** a local edit is present in an existing working copy, including one
  that `rsync --update` could skip because the remote mtime is newer
- **THEN** the mount reports the edited path without pushing or pulling

#### Scenario: A pane writes while a re-pull would run

- **WHEN** a pane can still write to an existing working copy
- **THEN** the mount refuses before starting a transfer, so the write cannot be
  overwritten by a re-pull

### Requirement: Interrupted remote worktree staging is attempt-owned

An interrupted SSH worktree transfer SHALL retain an incomplete marker bound to
the remote authority, destination, and source generation. A retry MAY rebuild
staging only when that exact marker matches, and MUST leave the destination and
synced-state record untouched until the transfer completes.

#### Scenario: Retry resumes the same staging attempt

- **WHEN** an SSH transfer stops after writing part of a new remote staging tree
- **AND** the retry targets the same authority, destination, and source generation
- **THEN** the partial staging tree is rebuilt and promoted only after success
- **AND** the incomplete marker remains available until synced state is recorded

#### Scenario: Retry does not own a different attempt

- **WHEN** a retry targets another authority, destination, or source generation
- **THEN** the incomplete staging tree and marker are retained for reconciliation

### Requirement: Remote worktree promotion and cleanup reject symlinked ownership paths

SSH remote worktree promotion and attempt-marker cleanup SHALL reject a
symlinked worktree root, staging directory, Git metadata entry, or ownership
marker. Cleanup SHALL read and remove only regular ownership files whose
contents match the current attempt identity. Cleanup SHALL validate every
present owner before removing any of them, require the incomplete marker to
match the current attempt, and remove that marker only after owner cleanup
succeeds. Refresh SHALL validate a synced-state record as a regular non-symlink
file before fetching or changing the checkout.
Cleanup SHALL require both owner markers for a new staging attempt while
allowing them to be absent for a reused destination.

#### Scenario: Promotion parent changes to a symlink

- **WHEN** the remote worktree root or staging path is a symlink at promotion
- **THEN** promotion fails and keeps the staged tree for reconciliation

#### Scenario: Attempt marker is a symlink

- **WHEN** an attempt marker or owner file is a symlink during cleanup
- **THEN** cleanup leaves it and its target untouched

#### Scenario: A later owner belongs to another attempt

- **WHEN** cleanup finds a valid incomplete marker and an owner for another attempt
- **THEN** cleanup fails without removing the incomplete marker or any owner

#### Scenario: A synced-state record is a dangling symlink

- **WHEN** refresh finds a dangling synced-state record
- **THEN** refresh fails before fetching and preserves the checkout and record

### Requirement: Sandboxing is per-worktree

Isolation SHALL be configurable per worktree and MUST NOT be a single global setting for the whole session.

#### Scenario: Mixed backends across worktrees

- **WHEN** two worktrees are open with different sandbox settings
- **THEN** each worktree's interactive process uses its own configured backend
  independently

#### Scenario: Configured zone membership cannot be read

- **WHEN** at least one `[zone.*]` policy is configured and launch cannot read
  the worktree's zone membership from the state database
- **THEN** pane launch and uncontained queue-agent dispatch are held with a
  zone-membership diagnostic rather than running without the zone policy
- **AND** when no `[zone.*]` policy is configured, membership need not be read
  and this guard does not block launch

### Requirement: Forge tokens are withheld from sandboxes by default

Sandbox environment passthrough, local launches, remote sandboxes, and
provider provisioning SHALL withhold host forge token variables (`GH_TOKEN`,
`GITHUB_TOKEN`, `GH_ENTERPRISE_TOKEN`, `GITHUB_ENTERPRISE_TOKEN`,
`GITLAB_TOKEN`, `GITLAB_ACCESS_TOKEN`, `GL_TOKEN`, and glab's `OAUTH_TOKEN`
alias) unless the sandbox git policy is `mode = "full"` with an explicit
`credential = "repo-token"` or `"user-token"` grant. Other environment
variables SHALL remain unaffected.

#### Scenario: GitLab token aliases are withheld by default

- **WHEN** a sandbox has the default `credential = "none"` and its
  `env_passthrough` lists `GITLAB_TOKEN`, `GITLAB_ACCESS_TOKEN`, or
  `OAUTH_TOKEN` while those variables are exported on the host
- **THEN** none of those variables is forwarded into local launches, remote
  sandboxes, or provider provisioning

#### Scenario: Full mode with token credential admits forge tokens

- **WHEN** `[sandbox.git]` sets `mode = "full"` with `credential = "repo-token"`
  or `"user-token"`
- **THEN** the listed forge token variables are admitted for local and remote
  sandbox environment passthrough

### Requirement: Shared .git/config is mounted read-only inside the sandbox

A sandboxed worktree process SHALL see the shared `<git-common>/config` mounted read-only while objects, refs, index, and the per-worktree `worktrees/<name>/config` stay writable, so commits work but no sandboxed process can pollute the shared config.

Host-side automatic fetch SHALL treat the worktree configuration as untrusted
input. It MUST NOT execute `core.sshCommand` from a writable repository or
worktree config; SSH identity commands may come from user-owned global Git
configuration (including `includeIf`) or another explicitly approved source.
The fetch MUST force non-interactive OpenSSH options ahead of user options and
finish within a finite deadline. An unsupported Git SSH variant SHALL be
reported as a failed automatic fetch without executing its repository-configured
command.

Remote worktree sync SHALL count every archive entry, including directories,
before streaming untracked files. Its local pre-stream scan MUST stop when the
entry limit is exceeded and MUST interpret Git's NUL-delimited path output as
raw OS path bytes where supported.

#### Scenario: In-sandbox commit works

- **WHEN** a sandboxed process commits
- **THEN** the writes to objects/refs/index succeed

#### Scenario: In-sandbox shared-config write is refused

- **WHEN** a sandboxed process runs `git config`/`git remote add` against the
  shared config
- **THEN** the write fails by design

#### Scenario: Automatic fetch rejects a worktree SSH command

- **WHEN** a sandboxed process writes a command to the worktree's Git config
  and a host-side automatic fetch runs
- **THEN** the fetch uses only an approved user-owned SSH command and the
  worktree-configured executable is not started

#### Scenario: Remote sync refuses a directory-heavy untracked tree before streaming

- **WHEN** an untracked nested repository exceeds the archive-entry limit
- **THEN** the local scan stops at the first exceeded entry and refuses the
  sync before starting the tar stream

### Requirement: Host-executed agent config stays read-only in sandboxes

For local agent placements, listed executable-config entries in the agent's
config home SHALL be pinned read-only after writable config-home mounts are
composed. Missing entries SHALL be created once during launch admission: files
use valid empty format contents and mode `0600`, and directories use mode
`0700`. A symlinked entry or an entry that cannot be created SHALL be reported
and omitted from the pin plan; under the default `standard` accident guard the
launch proceeds. Remote placements SHALL NOT create local placeholders.

#### Scenario: Missing host executable config is prepared and pinned

- **WHEN** a local agent placement admits a launch with a missing listed
  executable-config entry
- **THEN** thegn creates it once with valid empty contents and pins it read-only
  after the writable config-home mount, and reports the creation

#### Scenario: Symlinked executable config is unpinnable

- **WHEN** a listed executable-config entry is a symlink
- **THEN** thegn reports it and does not pin it

#### Scenario: Failed placeholder write preserves a concurrently installed config

- **WHEN** placeholder contents fail to write or sync while a user config is
  installed at the destination
- **THEN** the incomplete placeholder is never published, the installed config
  remains untouched, and a later launch can retry creation if the destination
  is absent

#### Scenario: Shell snapshot directories are never writable

- **WHEN** a sandbox is composed for a Claude (`shell-snapshots`) or Codex
  (`shell_snapshots`) config home, whether inherited, thegn-managed, or lowered
  for systemd
- **THEN** the snapshot directory is not part of the writable runtime-state
  carve, exactly one read-only mount covers it after any writable config-home
  parent, and systemd emits `ReadOnlyPaths=` for it, while other runtime-state
  entries such as `sessions` or `todos` stay writable

### Requirement: Host CPU ceilings use bounded systemd quotas

Linux automatic aggregate CPU ceilings SHALL count online processors first,
then `/proc/cpuinfo`, and use the sysfs `possible` hotplug mask only when those
sources are unavailable or invalid. CPU values SHALL preserve systemd's
hundredth-percent quota precision and SHALL omit values outside the parser's
supported range. Scope usability probes SHALL have a deadline and expiring
verdicts; control-plane launch requests SHALL use only a fresh cached verdict
and SHALL return promptly while a probe is cold or in flight.

#### Scenario: `online` is invalid and `possible` includes hotplug slots

- **WHEN** Linux `online` is unreadable or invalid, `cpuinfo` lists four
  processors, and `possible` lists 64 slots
- **THEN** the aggregate automatic ceiling is based on the four processors

#### Scenario: Fractional CPU limits fit systemd's supported precision

- **WHEN** a pane or aggregate CPU limit is configured as `0.004` cores
- **THEN** the emitted systemd quota is `0.4%`
- **AND** inputs outside systemd's supported range are omitted

#### Scenario: A control request arrives while the scope probe is cold

- **WHEN** a control-plane launch request arrives before or during the bounded
  user-manager probe
- **THEN** it uses a fresh cached verdict if available, otherwise it returns
  promptly using the soft or uncapped fallback
- **AND** later blocking callers can refresh the verdict after the cache expires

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
and path checks SHALL normalize `.` and `..` components even in missing path
tails. The deny list includes `~/.gitconfig` and `~/.config/git/config`, because
Git configuration can load credential helpers or other host configuration. A
mount whose host path is or contains a protected path SHALL refuse the launch.
A sealed compose-backed spec SHALL be refused (compose volumes cannot be
verified). A non-sealed local compose spec SHALL be refused before `up` when its
effective config binds a protected host path. An uninspectable config SHALL
refuse hardened or sealed launch; open launch SHALL report lower trust.
Compose-backed OCI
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
hatch. Open launches SHALL be reported at lower trust even when Compose
inspection succeeds. For a local Compose placement, before `up` thegn SHALL
also refuse an effective service environment that restores a key in the
resolved `SandboxSpec::env_block`; the check SHALL use the same resolved
Compose model that is pinned for launch. Hardened or sealed launch SHALL be
refused when inspection is unavailable, the daemon endpoint cannot be resolved
and held constant, a remote Compose source prevents project-directory
verification, a project `.env` can be reloaded, or an effective model contains
late-bound environment inputs. A local Docker CLI targeting a remote daemon
through `oci_host`, `DOCKER_HOST`, or a Docker context SHALL be refused before
`up` for hardened or sealed policy. Remote Compose placements SHALL be refused
for hardened or sealed policy; an open placement may run only with an explicit
lower-trust report. Compose inspection and launch SHALL use the same resolved
engine endpoint, source and override files, project directory, and profile
set. The enabled profiles from `COMPOSE_PROFILES` SHALL be captured once,
comma-separated, trimmed, deduplicated, and passed explicitly to inspection
and launch. The inspected JSON model SHALL be written to a private
invocation-owned snapshot and used for launch so interpolation values resolved
during inspection cannot drift before startup. For local Compose, runtime
inspection SHALL attest every listed container ID and confirm it is running
before the requested isolation class is reported. Missing, extra, mismatched,
or stopped inspected IDs SHALL refuse hardened and sealed launches; open
launches SHALL report host-process isolation. The policy label SHALL be checked
on those same inspected IDs before a project is reused or its requested
isolation is reported. Runtime policy attestation SHALL
compare root, temporary and runtime mounts, networking, capabilities,
privilege, resource limits, environment, UID, ports, and required mounts with
the resolved sandbox policy. Missing or unsupported inspect fields SHALL be
treated as unverified; hardened or sealed Compose launches SHALL refuse
unverified or weaker runtime state. A stale or weaker running project SHALL be
safely recreated and re-attested before pane entry, or refused when recreation
cannot be verified.
Docker Compose, rootless Podman Compose, and rootful Podman Compose SHALL use
separate capability rows for runtime inspection and hardening support. Backend
mode alone does not identify the selected Compose implementation, including a
Podman external provider. Container listing, inspection, policy verification,
and service identity claims SHALL remain unsupported until the selected
implementation's command and output contracts are verified. Requested
hardening that Compose cannot enforce SHALL be refused before launch, while
open launches SHALL report host-process isolation. Unrecognized engine/provider
combinations SHALL remain unsupported for inspection and isolation claims.
OCI preflight and Compose startup refusals SHALL retain distinct timeout,
output-limit, spawn, supervision, wait, and read failure classes; captured output
exceeding its bound SHALL be reported as an output-limit refusal. A nonzero
Compose exit SHALL retain its exit status alongside any stderr capture failure.
Shared subprocess results SHALL distinguish actual stdout/stderr read errors
from captures that ended without EOF because reader grace elapsed or a helper
was deliberately detached. Cancellation SHALL remain a distinct process failure
class through sandbox adapters. User-facing refusal diagnostics SHALL preserve
the process failure class while redacting supported secret shapes and remaining
within a bounded rendered length.
Compose config inspection diagnostics SHALL retain the process failure cause; an
inspection that cannot verify configured blocked environment keys SHALL refuse
before `up`, while an availability failure without blocked keys MAY launch with
an unverified report.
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
`/run/user`, a systemd or OCI mount path (an OCI `[sandbox] volumes`
destination included) containing whitespace, a quote, a backslash or `:`, and
a pane anchored at `$HOME`. With `[sandbox] enabled =
false` (the user's explicit choice) the profile is not enforced and `thegn
doctor` SHALL say so. The read-write automatic caches remain an integrity (not
confidentiality) exposure.

Before provider sync or projection effects, launch admission SHALL validate the
fully composed systemd mount plan, including paths contributed after initial
candidate resolution. A path systemd cannot encode safely (including `%`
specifiers, whitespace, quotes, backslashes, or `:`) SHALL refuse the candidate
before those data effects.

Before provider sync, projection acquisition, or VPN attachment, the exact
candidate SHALL also pass the shared sandbox entry-policy gates, including OCI
control-socket exposure and static Compose policy checks.

When `on_error = "fail"`, a VPN plan that the resolved backend or mode cannot
attach SHALL be refused before provider sync or remote worktree transfer.

#### Scenario: Credentials are unreadable in a sealed bwrap sandbox

- **WHEN** a sealed bwrap sandbox runs with canary files under `~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.config/gh` and thegn state
- **THEN** none are readable or copyable into the worktree, the host Git
  configuration remains hidden, and the worktree is usable with repo-local Git
  configuration

#### Scenario: Host Git configuration mounts are dropped in sealed profiles

- **WHEN** a sealed pane resolves the default `~/.gitconfig:ro` mount or a
  configured `~/.config/git/config` mount
- **THEN** neither host Git configuration file is mounted, including when its
  destination contains a missing path followed by `..` and a protected path

#### Scenario: Standard panes hide credentials and sibling repositories

- **WHEN** a standard pane runs with canary files under `~/.ssh`, `~/.aws`,
  `~/.config/gh`, `~/.gnupg`, `~/.keychain`, other thegn profile directories,
  and a sibling repository, plus readable canaries in the active thegn and
  Claude profiles
- **THEN** those paths are invisible while the active profiles stay readable,
  writes outside the worktree fail, and writes inside the worktree succeed
- **AND** a systemd read-only remap that the unit does not emit SHALL NOT
  exempt its destination from credential masking; an effective bind reached
  through a linked home SHALL remain visible

#### Scenario: A backend that cannot hide HOME is refused

- **WHEN** a sealed profile resolves to the host process, a Windows backend, `file_access = "all"`, or a mount covering `$HOME`
- **THEN** the launch fails closed and `thegn doctor` reports `home` as not hidden

#### Scenario: Mounts added after resolution are filtered

- **WHEN** a sealed spec gains a bound identity's ssh key, `GH_CONFIG_DIR`, `GNUPGHOME` or an ambient agent home after resolution
- **THEN** none of those paths appear in the launch argv

#### Scenario: Standard bwrap agent can use the user's SSH config

- **WHEN** a standard local bwrap agent has a readable `~/.ssh/config` and
  `~/.ssh/known_hosts`, including a configured public identity or certificate
- **THEN** the sandbox mounts a complete user-owned snapshot at `~/.ssh` with
  `0600` client files accepted by OpenSSH, leaves private keys out, and retains
  SSH-agent forwarding when `SSH_AUTH_SOCK` is admitted and live

#### Scenario: Standard bwrap agent forwards only the admitted SSH socket

- **WHEN** a standard local bwrap agent has a live admitted `SSH_AUTH_SOCK`
  under `/tmp` or `/run/user`
- **THEN** bwrap binds that socket at its configured path without exposing the
  containing temporary or runtime directory

### Requirement: Per-worktree tunnel via a sidecar leaves the host untouched

A worktree MAY attach to its own overlay network through a per-worktree sidecar container whose network namespace the worktree joins (`--network container:<sidecar>`); thegn MUST NOT embed a tunnel datapath, and the host's networking (including any host `tailscaled`) MUST remain unchanged.

#### Scenario: Worktree egress is the tunnel

- **WHEN** a VPN is enabled for a worktree
- **THEN** the sidecar holds NET_ADMIN/TUN, the worktree's only egress is the
  tunnel, and the host network is untouched

#### Scenario: Sidecar planning refuses colon-delimited config paths

- **WHEN** a WireGuard or OpenVPN sidecar config path contains `:`
- **THEN** planning refuses the path before constructing a colon-delimited
  bind mount argument
- **AND** an absolute path or explicit relative path beginning with `.` is
  accepted as a bind mount source
- **AND** a bare relative name such as `wg0.conf` is refused because the
  runtime would read it as a named volume

#### Scenario: Sidecar state migrates from a legacy relative XDG root

- **WHEN** `XDG_STATE_HOME` is empty or relative and an absolute `HOME` is set
- **THEN** sidecar records and staged secrets resolve under
  `$HOME/.local/state/thegn`
- **AND** existing state under the previous relative root is promoted once,
  preserving runtime identity, pending ingress teardown ports, and staged
  secret paths

#### Scenario: Sidecar torn down with the worktree

- **WHEN** the worktree closes
- **THEN** a configured custom teardown hook runs best-effort with its template
  variables expanded before removal, or the ephemeral node de-registers
- **AND** teardown targets the recorded runtime and immutable sidecar identity
- **AND** the `-tgvpn` sidecar is removed

### Requirement: Background close reports unreadable environment selections

When a background close cannot read a worktree's environment selection, it
SHALL send the warning through the shared close warning path before performing
path-only sandbox cleanup.

#### Scenario: An unreadable selection warns before path-only cleanup

- **WHEN** a background close cannot read the worktree's environment selection
- **THEN** the warning is delivered through the shared close warning path
- **AND** cleanup proceeds by worktree path only
- **AND** local Compose projects started under named profiles are torn down by their recorded project names

### Requirement: SealedTunnel profile has no direct host egress

The `SealedTunnel` profile SHALL apply the same lockdown as `sealed` but route egress through the tunnel, MUST degrade to `network=none` when no VPN is configured, and plain `sealed` MUST refuse a VPN.

#### Scenario: No VPN degrades to offline

- **WHEN** `SealedTunnel` is selected without a VPN configured
- **THEN** the worktree runs with `network=none`

#### Scenario: Plain sealed refuses a VPN

- **WHEN** a VPN is configured under plain `sealed`
- **THEN** it is refused

### Requirement: Tunnel failure never falls through to a less-isolated backend

When a tunnel fails to come up, the `on_error` policy SHALL govern the outcome and the `fail` setting MUST abort rather than launch the worktree with weaker isolation.

#### Scenario: on_error=fail aborts

- **WHEN** the tunnel fails to become ready and `on_error=fail`
- **THEN** the worktree does not launch with direct host egress

#### Scenario: Readiness deadline reports the last probe execution error

- **WHEN** readiness probes fail to execute and the readiness deadline expires
- **THEN** the launch error includes the last probe execution cause after retries
- **AND** the configured tunnel failure policy governs whether launch aborts, warns, or forces offline networking

### Requirement: Never implicitly evaluate repository environments on the host

Thegn SHALL NOT evaluate a repository `.envrc` or devShell on the host during
startup, materialization, launch, or daemon preparation. It SHALL NOT run
`direnv allow`, start a host warm thread, write `.direnv`, or implicitly mount a
Nix daemon because a repository has a flake. An already-existing, valid
`inject_devshell` cache MAY be read; a cold cache MUST be a no-op until the user
or the selected target explicitly performs environment setup. `[sandbox]
warm_direnv` defaults to `off`; legacy values remain parseable but are inert and
produce a bounded deprecation diagnostic.

#### Scenario: Existing cache can provide the toolchain

- **WHEN** a worktree pane is spawned in a repo with a previously-created valid cache
- **THEN** the pane's PATH includes the devShell tool directories

#### Scenario: Invalid cached environment entries are dropped independently

- **WHEN** a usable cached devShell environment contains an entry with a NUL
  byte alongside valid environment entries
- **THEN** the invalid entry is dropped, valid entries are preserved, and the
  pane launches with the cached environment

#### Scenario: Cold repository environment is not evaluated by the host

- **WHEN** a worktree pane is spawned in a repo with a cold devShell or `.envrc`
- **THEN** no host `nix` or `direnv` process is invoked, no cache is written, and
  the pane gets its ordinary environment until target-side setup is explicit

### Requirement: Cached devShell reads do not block the event loop

Reading an already-existing devShell cache MUST NOT block pane spawn or start a
background evaluator. A cold pane remains uncached and target-side setup is
responsible for any later environment work.

#### Scenario: Cold cache does not start a host evaluator

- **WHEN** the devShell cache is cold at pane spawn
- **THEN** the pane spawns immediately and no host resolver proceeds in the background

### Requirement: Scoped Nix daemon access for local developer panes

`[sandbox] nix_daemon` SHALL mount the compatible host Nix daemon socket and set `NIX_REMOTE=daemon` when enabled. When the setting is omitted, thegn SHALL enable it only for a standalone local interactive terminal pane after a native local `bwrap` or `systemd` backend is resolved, on NixOS, when a compatible host daemon socket exists, the effective network mode is NAT, no network allow/block/audit or VPN policy is configured, and the profile is not sealed. Automatic enablement MUST NOT apply to agent or unattended execution, SSH worktrees, provider placements, or OCI backends (local or remotely addressed). An explicit `false` MUST opt out; an explicit `true` MUST preserve the existing explicit-enable behavior. If the host has no compatible daemon socket, thegn MUST leave the integration off (and warn for an explicit request) rather than half-wiring Nix.

The daemon socket grants sandbox processes authority to ask the host daemon to build arbitrary derivations and access paths in the host Nix store. It is a trust grant, not a sandbox security boundary.

Automatic package caches, including `~/.cache/nix`, SHALL remain read-only in
standard sandboxes because the host may later execute cached content.

#### Scenario: Nix cache is cold inside a sandbox

- **WHEN** a sandboxed command such as `nix develop` needs to populate
  `~/.cache/nix`
- **THEN** the cache write is refused and the user-facing sandbox help explains
  that target-side Nix setup may need to run outside the sandbox

#### Scenario: Omitted setting on a local NixOS developer pane

- **WHEN** `nix_daemon` is omitted, a standalone local interactive terminal resolves to native local `bwrap` or `systemd`, the host is NixOS with a compatible daemon socket, the effective network mode is NAT with no allow/block/audit or VPN policy, and the profile is not sealed
- **THEN** the sandbox mounts the socket and sets `NIX_REMOTE=daemon`

#### Scenario: Omitted setting outside the local developer path

- **WHEN** `nix_daemon` is omitted and execution is agent or unattended, sealed, SSH, provider-backed, uses an OCI backend, or has network mode `none` or configured network/VPN policy
- **THEN** thegn does not automatically mount the host daemon socket

#### Scenario: Explicit opt-out

- **WHEN** `nix_daemon` is explicitly false
- **THEN** the sandbox does not mount the host daemon socket, including on NixOS

#### Scenario: Explicit enable with a host daemon

- **WHEN** `nix_daemon` is explicitly true and the host daemon socket is compatible
- **THEN** the sandbox mounts the socket and sets `NIX_REMOTE=daemon`

#### Scenario: No compatible host daemon

- **WHEN** the setting is omitted or explicitly true but no compatible host daemon socket exists
- **THEN** the integration stays off; an explicit request emits a bounded warning

### Requirement: A commodity VPS can serve as a managed sandbox provider

thegn SHALL support commodity-VPS vendors (Hetzner Cloud first) as managed
sandbox providers: an `[env.<name>.provider]` with a VPS kind SHALL create the
instance via the vendor's REST API (cloud-init user-data, the managed ssh key,
and thegn identity labels), wait until it is reachable over ssh, and run the
standard provisioning pipeline over an ssh exec/files transport that satisfies
the provider `files` capability. Panes and control-plane git/fs reads MUST
attach through a `thegn vps-ssh --provider-env <env> <name> --` self-bridge
(the default control/interactive prefix when no `exec_command` is configured)
— no vendor CLI is required. Name-only bridge invocations remain valid only
when exactly one configured VPS/Fly environment can own that name. Endpoint,
managed SSH custody, and the host-key pin MUST use the selected environment's
provider authority, account, and controller identity. Secrets MUST NOT appear
on any command line (host or remote); provisioning env rides the ssh
transport's stdin. Strict config admission SHALL validate a configured
`api_base` for Hetzner and DigitalOcean: it MUST use `https` unless its host
is loopback (`localhost`, `127.0.0.0/8`, or `[::1]`); an empty endpoint
selects the provider default and SHALL be accepted.

#### Scenario: A VPS env configures a remote plain-HTTP endpoint

- **WHEN** a Hetzner or DigitalOcean env sets `api_base = "http://api.example.com/v1"`
- **THEN** strict validation rejects the config before provider dispatch
- **AND** a loopback `http://127.0.0.1:8080` or `https://api.example.com/v1`
  endpoint, or an empty endpoint, is accepted

#### Scenario: Provisioning a VPS env yields an interactive pane

- **WHEN** a worktree resolves to a VPS provider env with its API token set and
  is provisioned
- **THEN** an instance is created via the vendor API with the managed key and
  thegn labels, the provisioning pipeline runs over ssh, and the pane
  attaches through the `vps-ssh` self-bridge

#### Scenario: The self-bridge is the default exec prefix

- **WHEN** a VPS provider env has no `exec_command` configured
- **THEN** the placement's control and interactive prefixes are the
  `thegn vps-ssh --provider-env <env> <resolved-id> --` self-bridge, and chrome
  git/fs reads and the persisted worktree location route through it

#### Scenario: Name-only bridge invocation is unambiguous

- **WHEN** `vps-ssh` is invoked without `--provider-env` and exactly one
  configured VPS/Fly environment can own the instance name
- **THEN** the bridge resolves that environment's scoped endpoint, account
  custody, and host-key pin

#### Scenario: Name-only bridge invocation is ambiguous

- **WHEN** multiple configured VPS/Fly environments can own the instance name
- **THEN** the bridge refuses before selecting an endpoint, SSH key, or pin

#### Scenario: A stale instance IP resolves within its configured scope

- **WHEN** the attach bridge finds no usable ledger record for an instance
- **THEN** it resolves the IP through the selected vendor account without
  reading or writing the shared name-only IP cache

### Requirement: Provider exec resolves the worktree's configured environment

`vercel-exec` SHALL resolve a sandbox to the Vercel environment selected by
the worktree that owns its ledger record. The environment name, rather than a
token fingerprint, SHALL select the provider configuration so projects that
share a team and token remain distinct. `sprite-exec` SHALL use that worktree
environment to disambiguate multiple environments matching the sandbox's
ledger account. If ownership cannot be resolved, the bridge SHALL refuse and
name `thegn env set <name> --worktree <path>` as the fix.

#### Scenario: Two Vercel projects share a token

- **WHEN** two Vercel environments use the same team and API token but have
  different project IDs, and each sandbox is ledger-bound to its worktree
- **THEN** each `vercel-exec` call uses the environment selected by its owning
  worktree

#### Scenario: Vercel sandbox owner is unknown

- **WHEN** multiple Vercel environments are configured and the sandbox's
  ledger owner cannot be mapped to a selected environment
- **THEN** `vercel-exec` refuses and tells the user to bind the worktree with
  `thegn env set <name> --worktree <path>`

#### Scenario: Sprites environments share an account

- **WHEN** multiple Sprites environments match a sandbox's ledger account
  and the owning worktree has a selected Sprites environment
- **THEN** `sprite-exec` uses that environment; when the worktree selection
  cannot disambiguate the matching environments, it refuses and names the
  worktree binding command

#### Scenario: Doctor does not call a same-provider binding unbound

- **WHEN** the remote readiness report lists a provider sandbox ledger across
  multiple environments of the same provider
- **THEN** a sandbox bound to a worktree in any of those environments is not
  reported as unbound in another environment's row

### Requirement: Vercel directory pulls preserve complete UTF-8 listings

Vercel directory listings SHALL encode entry-name bytes losslessly before
passing through the JSON log stream. Pulls MUST decode and validate those
bytes as UTF-8, preserve valid replacement characters, and fail when a name
contains invalid UTF-8. Listings MUST include complete framing so retained
stdout tails cannot be mistaken for a complete directory. Listings MUST fail
when an existing regular file's size cannot be obtained, while skipping a
file that vanished concurrently.

#### Scenario: A listed name contains invalid UTF-8

- **WHEN** a Vercel directory contains an entry whose name bytes are not valid
  UTF-8
- **THEN** the directory pull fails with an invalid UTF-8 listing error

#### Scenario: A listing exceeds the retained output

- **WHEN** a Vercel directory listing is truncated before its opening frame
- **THEN** the directory pull fails as an incomplete listing instead of
  silently omitting entries

#### Scenario: An existing listed file cannot be sized

- **WHEN** a Vercel directory contains an existing regular file whose size
  cannot be read
- **THEN** the directory pull fails instead of silently omitting the entry

#### Scenario: A listed file vanishes during the listing

- **WHEN** a regular file disappears between the type check and its size read
- **THEN** the directory pull skips that file and returns the other entries

### Requirement: VPS instances are leak-safe by construction

thegn SHALL write an intent record to the local instance ledger **before**
the create API call and finalize it (instance id, IP) after; every destroy
SHALL retry transient vendor errors and clear the record. VPS create HTTP 408
and 429 responses SHALL retain the reserved `creating` intent. VPS destroy SHALL
retry transient DELETE transport failures, including a request that fails after
sending, within a bounded attempt budget, and SHALL retire the ledger record
only after a complete provider inventory proves the instance absent. A
provider-list reaper SHALL treat labels as candidate locators only. It SHALL
destroy a resource only when a readable local ledger record exists and its
provider kind and immutable object id match the listed resource.
Missing or unreadable records, and legacy instances carrying only `tg-host`,
SHALL be quarantined regardless of age. The reaper drops ledger records with
no live instance only after a complete provider inventory, and enforces the
env's `max_lifetime_secs` ceiling. Ledger cleanup SHALL remove an absent
instance's record only under the registry lock and only if the record still
matches the cleanup snapshot; pool cache cleanup SHALL follow successful
record retirement. Creates MUST be refused beyond the env's
`max_instances` cap (default 5).
After a successful VPS create POST, thegn SHALL record the vendor instance id
on the `creating` intent, SHALL retry transient readiness-poll failures within
the readiness budget, and on a terminal readiness failure SHALL destroy the
instance, keeping the ledger record only if that destroy fails.
When an ensure finds a listed VPS whose ledger record is still `creating` for
the same provider kind and account, thegn SHALL finish that create: it SHALL
require this controller's label and any recorded vendor instance id to match the
listed instance, wait for readiness, and publish the `ready` record and SSH
custody only while the reservation is unchanged. A failed resume SHALL return
an error and keep the ledger record.
VPS and Fly registry transactions SHALL identify scoped rows by provider kind,
canonical API authority, account fingerprint, controller id, and validated
resource name (the canonical Fly app name for Fly). Scoped rows SHALL use
contained paths and exact-key compare updates/removals under the shared registry
lock. Capacity checks SHALL include
all controllers in the same provider authority and account, plus unreadable or
ambiguous rows that may belong to that scope. Legacy name-keyed rows remain
available to Sprites and Vercel and may be migrated only after the caller's
fresh identity proof binds the full destination scope and immutable provider
resource id to the locked legacy snapshot. Authorities SHALL be canonicalized
and credential-bearing authority inputs refused. Migration SHALL durably sync
the scoped directory and its parent before retiring the legacy row, including
when retrying an already published destination. Strict scoped reads SHALL take
the shared registry lock so they cannot observe an in-progress migration.
VPS create reservations, readiness publication, cached address lookup and
updates, owner checks, rollback, and confirmed retirement SHALL use that same
exact scoped key. A legacy VPS row without matching account, immutable vendor
id, and live controller-label proof SHALL remain unresolved and SHALL NOT
authorize name-only cleanup. Until the reaper uses scoped keys, resources
represented only by scoped rows SHALL be quarantined from its legacy
name-keyed destructive decisions.
Fly
create, resolve, owner checks, and confirmed destroy SHALL use the exact scoped
key. An ambiguous legacy Fly row SHALL remain intact and block reuse, and a
scoped creating intent SHALL not enter the legacy name-only reaper's destructive
candidate set.
VPS and Sprites registry intent guards SHALL remove records through the
registry lock only while the record still exactly matches the reserved intent.
New guarded intents SHALL carry a unique identity so same-second replacements
remain distinguishable, while older rows without one remain readable.
Definite create-rejection cleanup SHALL retain the reservation identity and
whether the reservation inherited prior ownership through the provider request.
It SHALL remove only the matching fresh `creating` record under the ledger lock
and SHALL preserve inherited ownership evidence. VPS SSH-key and definite
provider-rejection cleanup SHALL use the same exact-record check.
Replacing an existing Sprites record owned by the same controller and account
SHALL exclude that record from the capacity count.
SSH-backed remote file writes SHALL decode and chmod a same-directory
owner-only temporary file with a bounded name before atomically renaming it to
the exact destination. A directory at the destination SHALL cause the write to
fail without placing the staged file inside it. Remote file operations —
reads (bounded and unbounded), writes, listings, and deletes — SHALL pass
nonempty relative paths to the remote shell as literal `./`-prefixed operands
so that dash-leading, parenthesized, or `!` names are never parsed as command
options or `find` expression tokens; absolute paths SHALL remain absolute.
Remote directory listings SHALL use NUL-delimited entries so names containing
newlines remain intact. A failed remote read SHALL report the remote stderr
diagnostic with the exit status (or the exit status alone when stderr is
empty).

#### Scenario: Missing ledger state cannot authorize deletion

- **WHEN** a provider instance has this controller's label but no readable
  ledger record, regardless of its age
- **THEN** a reaper pass quarantines it for reconciliation and does not delete
  it

#### Scenario: Ensure finishes an interrupted VPS create

- **WHEN** an ensure lists a VPS carrying this controller's label whose ledger
  record is still `creating`, and one readiness poll answers 502
- **THEN** the poll is retried, and the ledger record becomes `ready` with the
  instance id and address before the ensure returns

#### Scenario: Explicit destroy refuses a foreign ledger record

- **WHEN** an explicit VPS destroy targets a name whose readable ledger record
  belongs to another provider kind or provider account
- **THEN** the destroy is refused before any vendor deletion, and the ledger
  record and its managed SSH custody are preserved

#### Scenario: Legacy host labels are quarantined

- **WHEN** a provider instance has the legacy `tg-host` label but no controller
  id, including when a matching local ledger row exists
- **THEN** the reaper retains it for manual reconciliation and does not delete
  it

#### Scenario: Another host's instances are never reaped

- **WHEN** two thegn hosts share one vendor account
- **THEN** the reaper only considers instances whose host label matches its own

#### Scenario: A replacement ledger record survives stale cleanup

- **WHEN** a create publishes a replacement ledger record after cleanup takes
  its snapshot of an absent instance
- **THEN** cleanup preserves the replacement record and its host-key pin
- **AND** it does not remove the replacement's pool row

#### Scenario: The instance cap refuses runaway creates

- **WHEN** the ledger already holds `max_instances` managed instances
- **THEN** a further create fails with an actionable error instead of minting
  another billing instance

#### Scenario: An ambiguous create cannot be retried as a duplicate

- **WHEN** a VPS or Fly name already has a ledger record, including a
  `creating` record left by a lost provider response
- **THEN** a new create with that name is refused until reconciliation or
  destruction settles the existing record

#### Scenario: A VPS create that never becomes ready is destroyed

- **WHEN** a VPS create POST succeeds but the instance never reports running
- **THEN** the create fails, the instance is destroyed, and the ledger record
  is removed unless the destroy itself failed

#### Scenario: A Sprites 409 after an ambiguous attempt

- **WHEN** a Sprites create gets a 5xx or transport error and a later POST in
  the same create answers 409
- **THEN** the sprite is inspected, and the intent is committed `ready` only if
  its `created_at` is at or after this create's first POST (minus a small skew)
- **AND** otherwise the intent is kept as a non-proving `ambiguous` record that
  `env reap` lists and `env adopt` upgrades
- **AND** a 409 with no earlier ambiguity still forgets the intent and refuses

#### Scenario: A VPS create timeout or rate limit retains its intent

- **WHEN** a VPS create POST answers HTTP 408 or 429
- **THEN** the reserved `creating` ledger record is retained for reconciliation
  rather than removed as a definite rejection

#### Scenario: An ambiguous Vercel create keeps its intent until absence is confirmed

- **WHEN** a Vercel create POST fails ambiguously and the cleanup GET answers 404
- **THEN** no DELETE is issued and the `creating` intent is kept
- **AND** the reaper deletes the sandbox if it later appears, or drops the
  record once a stale-intent pass confirms absence

#### Scenario: A Vercel create conflict on our own sandbox adopts it

- **WHEN** a Vercel create answers HTTP 409
- **AND** the sandbox carries this controller's tag
- **AND** the ledger still holds this call's `creating` intent
- **THEN** the egress policy is applied, the record becomes `ready` and the
  handle is returned

#### Scenario: An untagged or foreign Vercel create conflict is refused

- **WHEN** a Vercel create answers HTTP 409 for a sandbox without this
  controller's tag
- **THEN** the create is refused with the intent kept and nothing is deleted

#### Scenario: A transient DELETE transport failure is retried before retirement

- **WHEN** a VPS destroy DELETE fails with a transient transport error,
  including a connection dropped after the request was sent
- **THEN** destroy retries within the bounded attempt budget
- **AND** it retires the ledger record only after a complete provider inventory
  proves the instance absent

#### Scenario: Fly lifecycle operations isolate identical names by scope

- **WHEN** Fly rows share an app name but differ by provider authority, account,
  or controller id
- **THEN** reservation, ready publication, IP resolution, owner checks,
  start/stop admission, and confirmed retirement address only the exact scope
- **AND** an ambiguous legacy Fly row remains intact and blocks a new create
- **AND** a scoped in-flight create is not a destructive candidate for the
  legacy name-only Fly reaper
- **AND** Fly start and stop act only for a scoped `ready` row whose owner,
  controller/account metadata, and persisted Machine ID match the live Machine
- **AND** Fly IPv4 addresses are accepted only as IPv4 literals and remote
  Machine IDs only as nonempty path-safe single segments, from remote
  responses, the IP cache, or the ledger

#### Scenario: A stale intent guard preserves a replacement record

- **WHEN** another create replaces the same-name intent before an armed guard
  is dropped
- **THEN** the guard removes the record only if it still equals the intent it
  reserved, under the registry lock

#### Scenario: Rejected create cleanup preserves a newer Sprites reservation

- **WHEN** one Sprites create receives a definite rejection after another
  reservation replaced its intent
- **THEN** cleanup removes only the rejected create's matching fresh record and
  leaves the replacement reservation intact
- **AND** a rejected retry leaves ownership evidence inherited from an earlier
  attempt intact

#### Scenario: Re-reserving an owned Sprites name at the cap

- **WHEN** a controller with two recorded Sprites at `max_instances = 2`
  re-reserves one of those names
- **THEN** the reservation succeeds without counting the same record twice

#### Scenario: SSH file writes and listings preserve existing data and names

- **WHEN** an SSH file write is interrupted before its temporary file is
  complete, or a listed filename contains a newline
- **THEN** the destination remains intact until a complete chmodded file is
  renamed into place, and the listing returns the filename as one entry

#### Scenario: SSH file writes reject directory destinations

- **WHEN** the SSH write destination is a directory
- **THEN** the write fails and leaves the directory without a staged file

#### Scenario: Remote file operations treat relative names literally

- **WHEN** an SSH file operation targets a relative name starting with `-`,
  `(`, or `!`, including a file named `-` read with or without a size bound
- **THEN** it reads, lists, writes, or deletes that literal entry and never
  interprets the name as a command option or `find` expression

#### Scenario: Failed SSH reads include the remote reason

- **WHEN** an SSH read fails remotely with a diagnostic on stderr
- **THEN** the returned error includes both the exit status and the remote
  diagnostic, and a failed bounded read reports the same reason

#### Scenario: Scoped VPS capacity is shared across controllers

- **WHEN** multiple controllers reserve scoped VPS rows for one provider
  authority and account
- **THEN** every controller counts the other controllers' rows toward the same
  `max_instances` ceiling while same-name rows in other identities remain
  distinct

### Requirement: Vercel capacity refusals identify their holders

When a Vercel `max_instances` cap is full, the refusal SHALL list each known
holding sandbox by name, worktree, recorded state, and age, and SHALL give the
command `thegn env down --worktree <path>` to free a slot. Stopped or parked
sandboxes SHALL continue to count toward the cap until their ledger records are
removed. A worktree that is unavailable from local or remote inventory SHALL be
identified as unknown rather than guessed.

#### Scenario: A full Vercel cap names its holders

- **WHEN** the managed sandbox ledger already holds `max_instances` records
- **THEN** a further create is refused with the holder details and exact
  worktree-scoped teardown command

#### Scenario: Parked Vercel sandboxes retain their slots

- **WHEN** a managed Vercel sandbox is stopped or parked
- **THEN** it continues to count toward `max_instances` until destroyed

### Requirement: Ambiguous Vercel creates retain their intent

When a Vercel create may have taken effect, failed-create cleanup SHALL remove
the `creating` ledger record only after it deleted a listed sandbox and
finished its snapshot cleanup. A sandbox that cleanup finds absent SHALL keep
the record for the reaper's stale-`creating` sweep. A definite create rejection
SHALL remove the record at once.

#### Scenario: A timed-out create is not visible to cleanup

- **WHEN** a Vercel create POST times out or answers HTTP 5xx and the cleanup
  lookup answers 404
- **THEN** the `creating` ledger record is retained for reconciliation

#### Scenario: A refused create leaves no record

- **WHEN** a Vercel create POST answers HTTP 400
- **THEN** the `creating` ledger record is removed and no DELETE is sent

### Requirement: VPS envs have no checkpoint semantics; speed comes from baked images

Because a stopped VPS still bills, thegn SHALL NOT expose
checkpoint/suspend semantics for VPS providers: the provider's `checkpoints`
capability is absent, the provisioning plan's checkpoint step is skipped, and
warm-pool spares (which record no checkpoint) MUST be destroyed — never
recycled in place — when stale or surplus. `thegn env image-bake` SHALL
build the speed substitute: a throwaway instance runs the repo-independent
provisioning prefix (Nix, direnv; docker via first-boot cloud-init), is
snapshotted and destroyed, and the printed `template = "snapshot:<id>"` makes
later provisions boot from the baked image. While a Hetzner image is creating,
its response MAY omit `created_from`; a reported source that differs from the
bake instance SHALL be refused at any status, and a successful bake SHALL
require the available image to report a matching source.

#### Scenario: Stale VPS pool spares destroy instead of recycling

- **WHEN** a VPS warm-pool spare ages past the idle ceiling
- **THEN** the lifecycle destroys it (no restore-in-place path exists)

#### Scenario: image-bake never leaks its throwaway instance

- **WHEN** `thegn env image-bake` finishes — successfully or not
- **THEN** the bake instance is destroyed, and on success the snapshot template
  line is printed for the env config

#### Scenario: image-bake refuses an unverified shutdown

- **WHEN** the provider's shutdown poll is malformed, unknown, transitional, or
  still reports the source running
- **THEN** the bake does not start snapshot creation until a poll explicitly
  reports the source stopped

#### Scenario: image-bake stops polling when the snapshot budget expires during the delay

- **WHEN** the remaining snapshot budget expires while the poll is sleeping
- **THEN** image-bake returns the budget-expired error without sending another
  provider poll request

### Requirement: DigitalOcean is a commodity-VPS provider kind

thegn SHALL support DigitalOcean as a `VpsKind` sharing the entire VPS core
(instance ledger, label/tag-scoped reaper, `thegn vps-ssh` self-bridge, image
bake). An `[env.<name>.provider]` with `provider = "digitalocean"` SHALL create
a droplet via the DigitalOcean REST API tagged as thegn-managed, register
the managed ssh key idempotently, wait until reachable over ssh, and run the
standard provisioning pipeline over the ssh exec/files transport. No vendor CLI
is required.

#### Scenario: A DigitalOcean env provisions over the shared VPS core

- **WHEN** a worktree resolves to a `provider = "digitalocean"` env with its API
  token set and is provisioned
- **THEN** a droplet is created via the DO API with the managed key and
  thegn tags, the pipeline runs over ssh, and the pane attaches through the
  `vps-ssh` self-bridge

#### Scenario: DigitalOcean reuses the VPS leak-safety machinery

- **WHEN** a DigitalOcean droplet is created
- **THEN** an intent record is ledgered before the create call and the
  label/tag-scoped reaper enforces `max_lifetime_secs` only for a readable
  ledger record whose provider kind, account and immutable object id match;
  unledgered managed droplets are quarantined for reconciliation, and the
  name-only reapers quarantine droplets whose scoped ledger state they cannot
  verify

### Requirement: Fly.io is a CLI-free managed sandbox provider

thegn SHALL support Fly.io as a first-class `Provider::Fly` (not a
`VpsKind`): an `[env.<name>.provider]` with `provider = "fly"` SHALL create an
app-per-sandbox Machine via the Fly Machines REST API, allocate a dedicated
IPv4 via the Fly GraphQL API, and make the machine reachable over the managed
ssh keypair (public IPv4 + guest sshd) so the provisioning pipeline runs over
the ssh exec/files transport that satisfies the provider `files` capability. No
Fly CLI (`flyctl`) is required; secrets MUST NOT appear on any command line.
A 409 or 422 from app creation SHALL require a confirming app GET before
provisioning proceeds. A confirmed 404 permits local intent and custody
retirement; an inconclusive GET SHALL preserve both records for reconciliation
and stop before IPv4 allocation. Strict config admission SHALL validate
configured `api_base` and `graphql_url` for Fly: each MUST use `https` unless
its host is loopback (`localhost`, `127.0.0.0/8`, or `[::1]`); an empty
endpoint selects the provider default and SHALL be accepted.

#### Scenario: A Fly env configures a remote plain-HTTP endpoint

- **WHEN** a Fly env sets `api_base` or `graphql_url` to `http://api.example.com/v1`
- **THEN** strict validation rejects the config before provider dispatch
- **AND** a loopback `http://127.0.0.1:8080` or `https://api.example.com/v1`
  endpoint, or an empty endpoint, is accepted

#### Scenario: Provisioning a Fly env yields an interactive pane over ssh

- **WHEN** a worktree resolves to a `provider = "fly"` env with its API token
  set and is provisioned
- **THEN** an app + Machine is created via the Machines API with a dedicated
  IPv4, the pipeline runs over ssh to the guest sshd, and the pane attaches
  through the self-bridge — with no `flyctl` invocation

#### Scenario: Failed Fly IPv4 lookup does not allocate another address

- **WHEN** the Fly GraphQL IPv4 lookup fails or returns a malformed address
  list
- **THEN** provisioning reports the lookup failure without allocating an IPv4;
  allocation is allowed only after a well-formed address list confirms no
  dedicated IPv4 exists

#### Scenario: A baked image boots a machine ready

- **WHEN** a Fly env sets `template = "image:<ref>"` for a published sandbox
  image
- **THEN** the created Machine boots from that image (toolchain + sshd already
  present) instead of building the toolchain on the cold start

#### Scenario: An inconclusive app conflict confirmation preserves ownership

- **WHEN** Fly app creation returns 409 or 422 and the confirming app GET fails
  without confirming absence or presence
- **THEN** provisioning stops before IPv4 allocation and keeps the intent and
  managed SSH custody records for reconciliation

#### Scenario: A failed create deletes an app that never gained a Machine

- **WHEN** IPv4 allocation or Machine creation fails after the Fly app exists
  and a successful Machine inventory lookup returns an empty list
- **THEN** rollback, or a later destroy of the still-pending row, may delete
  the app only when its scoped reservation records that this create successfully
  created the app, and then retires the intent and custody records
- **AND** any Machine entry, including one in a deletion transition, requires
  the controller and account metadata proof before the app is deleted
- **AND** an existing empty app that failed the initial ownership check is
  preserved
- **AND** a failed Machine inventory lookup does not authorize app deletion

#### Scenario: Destroy finishes when the recorded Fly app is already gone

- **WHEN** a Fly destroy finds a `ready` or `destroying` row, or a `creating`
  row that records a successful app create, and the app GET answers 404
- **THEN** destroy skips the Machine ownership proof and the DELETE, succeeds,
  and retires the scoped row and custody records
- **AND** any other app GET failure refuses the destroy and keeps the row
- **AND** a `creating` row that has not recorded its app create is kept, because
  that create may still be in flight

### Requirement: Fly envs are scale-to-zero, not destroy-on-idle

thegn SHALL treat Fly as scale-to-zero because a stopped Fly Machine is
near-free (unlike a billing stopped VPS): an idle Fly sandbox is **stopped**
(not destroyed), and start/stop MUST poll the Machine's real state so a
still-transitioning machine is never treated as ready. The env's
`max_lifetime_secs` remains the hard destroy ceiling. A dedicated Fly reaper
(Fly is not a `VpsKind`) MAY inspect legacy name-keyed `provider = "fly"`
records, but SHALL NOT destroy or retire a legacy-only row through scoped
lifecycle operations. Legacy reconciliation requires an explicit migration
or legacy cleanup path with fresh provider evidence. The name-only reaper
SHALL NOT treat scoped Fly rows as candidates or remove in-flight scoped
reservations. Scoped-row lifetime and stale-intent reconciliation require
exact-key provider identity checks and remain assigned to the scoped Fly
reaper lane.

#### Scenario: An idle Fly sandbox stops instead of being destroyed

- **WHEN** a Fly sandbox goes idle under its lifetime ceiling
- **THEN** its Machine is stopped (near-free), not destroyed, and a later attach
  starts it again after confirming it reached the running state

#### Scenario: Reopening a worktree wakes its parked Fly Machine

- **WHEN** a worktree is reopened and its Fly Machine is `stopped`, or still
  `stopping` from an idle park
- **THEN** thegn itself issues the start (after the stop settles) and waits for
  `started` and a reachable sshd before using the sandbox, without relying on
  Fly Proxy autostart
- **AND** a refused or timed-out start is reported as an error, and a Machine
  that is already `started` or `starting`, including one another starter moved
  on while the stop settled, is sent no start request
- **AND** a pane attach does this even with `auto_provision = false`, without
  creating a missing Machine, while a control read never wakes one

#### Scenario: Background provisioning leaves a parked Fly Machine stopped

- **WHEN** the eager pass reaches an unfocused worktree whose Fly Machine is
  `stopped` or `stopping`, or whose state cannot be read
- **THEN** it reads that state from the Machines API without an ssh probe,
  provisions nothing and sends no start request

#### Scenario: Transient Fly startup status failures retry within the deadline

- **WHEN** a newly-created Fly Machine's status request returns a transient
  failure while its startup budget remains
- **THEN** startup retries within the original deadline, including time spent
  waiting for a control-plane permit, and succeeds if a later status reports
  `started`; a non-transient status failure is returned immediately

#### Scenario: The legacy Fly reaper enforces the spend ceiling

- **WHEN** a `provider = "fly"` ledger record exceeds `max_lifetime_secs`
- **THEN** the Fly reaper destroys the app/Machine (a running machine bills) and
  clears the record

#### Scenario: A crashed legacy Fly create cannot leak

- **WHEN** a Fly `creating` ledger record is older than the stale-creating grace
  age (the create crashed before finalize)
- **THEN** the Fly reaper best-effort destroys the app and drops the record
- **AND** when the create response ID was not persisted, the reaper verifies a
  sole managed Machine with the expected sandbox name, controller metadata,
  and provider creation time before cleanup; missing or ambiguous evidence is
  quarantined without lifecycle calls

### Requirement: Provider secrets resolve through a layered store

thegn SHALL resolve every provider token through the credential broker's
single chokepoint, which accepts a typed `SecretRef`: `keyring:<account>` (OS
keyring), `env:VAR`, `file:PATH` (a `0600` file), and a bare string treated as
`env:` for back-compat on `api_key_env`-family fields. The broker's backends
are a `SecretStore` provider seam with per-backend probes in `thegn doctor`,
and each resolution emits a value-free audit event naming the consumer. A
writer path SHALL persist a collected token — preferring the OS keyring and
falling back to a `0600` file under the config dir — and return the ref to
store in config. Resolution MUST degrade gracefully (keyring → file → env) so
a host with no Secret Service never wedges a launch, and secrets MUST NOT be
echoed or written into config in plaintext.

#### Scenario: A stored token launches a provider env without an exported var

- **WHEN** a token is stored via the writer path and its `SecretRef` is written
  into `[env.<name>.provider]`
- **THEN** a later provision resolves the token through the broker chokepoint
  and launches the env without the user exporting an environment variable

#### Scenario: Missing keyring falls back without wedging

- **WHEN** the broker is asked for a `keyring:` ref on a host with no Secret
  Service
- **THEN** it degrades to the file/env layers (or returns none actionably)
  rather than blocking or crashing the launch

#### Scenario: Existing bare/env configs keep working

- **WHEN** an existing config names a token as a bare env-var (e.g.
  `api_key_env = "FLY_API_TOKEN"`)
- **THEN** the broker treats it as `env:` and the env launches unchanged

#### Scenario: Provider resolution is audited

- **WHEN** a provider env resolves its token during provisioning with tracing
  enabled
- **THEN** an audit event records the ref name, backend, and provider consumer
  tag, and contains no token bytes

### Requirement: Environments are authored without hand-editing TOML

thegn SHALL provide a write path that creates, edits, and removes
`[env.<name>]` / `[env.<name>.provider]` definitions with comments and
formatting preserved, plus a generic `config set <dotted.key> <value>`. Env
definitions SHALL be written only to global config; a repo `.thegn.toml` may
only _select_ an env (`env = "…"`), and the write path MUST refuse an env
definition in a repo scope (the trust-clamp model). A CLI (`thegn env
create`/`rm`/`test`, `config set`) SHALL back these operations and be usable
headlessly.

#### Scenario: `env create` writes config and stores the secret

- **WHEN** `thegn env create <name> --provider fly --token-file <path>` runs
- **THEN** the env is written to global config, the token is stored via the
  secret writer, and no secret is printed

#### Scenario: `env create` refuses an empty token reference

- **WHEN** `thegn env create <name> --provider fly --token-env ""` (or
  `--token-file` with an empty or whitespace-only value) runs
- **THEN** it fails naming the flag and writes no `api_key_env = "env:"` /
  `"file:"` reference

#### Scenario: A failed config write does not orphan a stored token

- **WHEN** `thegn env create <name> --token <value>` stores a token but the
  config write then fails, including while rewriting an env whose prior token
  reference points to `env:` or another backend
- **THEN** only the secret account owned by that create attempt is forgotten;
  existing or concurrently committed credentials remain intact, and an
  unreadable or invalid config fails before any token is stored

#### Scenario: SSH env creation stores a parsed target and connection options

- **WHEN** `thegn env create builder --provider ssh --ssh-host user@builder:60022
--jump-host user@mac --transport ssh` runs
- **THEN** `[env.builder.ssh]` stores `host = "user@builder"`, `port = 60022`,
  `jump_host = "user@mac"`, and `transport = "ssh"`
- **AND** `--port` overrides a port embedded in `--ssh-host`

#### Scenario: SSH seeding surfaces a bounded remote-home diagnostic

- **WHEN** resolving `$HOME` over SSH is attempted while seeding a local
  worktree
- **THEN** the probe is bounded by a finite 60-second deadline and a 16 KiB
  stdout cap, and a failure error includes the bounded, sanitized SSH stderr
  tail
- **AND** a `$HOME` answer must be strictly decoded UTF-8 forming an absolute
  path with no control characters except at most one final newline; invalid,
  relative, control-bearing, or over-cap answers are refused without rewriting
  the pathname

#### Scenario: `env create` refuses a name `env set` would refuse

- **WHEN** `thegn env create <name>` runs with an empty name, a name starting
  with `-`, or one containing `..`, `/`, `\` or a control character
- **THEN** it validates the raw name and then the trimmed name, refusing before
  storing any token or writing config; surrounding whitespace is trimmed, as
  `env set` trims it
- **AND** a padded name that trims to an existing env name is refused, while an
  exact spelling may still update that env

#### Scenario: A repo file cannot define an env

- **WHEN** the write path is asked to define `[env.<name>]` in a repo
  `.thegn.toml`
- **THEN** it refuses, allowing only the `env = "…"` selection key

#### Scenario: `env test` verifies a token cheaply

- **WHEN** `thegn env test <name>` runs against a configured env
- **THEN** it builds the provider and performs a cheap `list()` call, reporting
  success or an actionable failure without provisioning anything

### Requirement: Environments are creatable and manageable from the TUI

thegn SHALL surface environment setup in the compositor: an "Add
environment" wizard (reached from the palette) that branches its fields by kind
(`local`/`ssh`/`fly`/`digitalocean`/`hetzner`/`daytona`), accepts a pasted
token, validates it off-loop, and on submit writes the env + stores the secret;
and a System-tab `Environments` panel section listing every configured `[env.*]`
with a token-status glyph and row actions to bind the env to the current
worktree, test it, remove it, and open the wizard. Off-loop validation MUST feed
back over the refresh channel and pulse the waker (no idle polling). On submit
the wizard SHALL write only the fields the selected kind shows, dropping
values entered under another kind.

#### Scenario: Creating an env from the wizard binds it to a worktree

- **WHEN** the user opens the Add-environment wizard, picks a cloud kind, pastes
  a token, and submits with bind-to-current-worktree
- **THEN** the env is written with only the fields the selected kind shows
  (hidden fields from another kind are not written), the token stored, and the
  current worktree is bound to that env

#### Scenario: The wizard writes the env off the event loop

- **WHEN** the user submits the Add-environment wizard
- **THEN** the status line reads "creating environment …" at once, the config
  write and secret store run on a blocking worker, and the worker posts the
  created/failed status back over the refresh channel and pulses the waker

#### Scenario: The Environments panel row actions manage a live env

- **WHEN** the user selects an env row in the System ▸ Environments section
- **THEN** `enter` binds it to the current worktree, `t` tests it off-loop
  (status reported via a toast), and `n` opens the wizard
- **AND** `x` removes the global `[env.<name>]` table from config.toml and
  forgets its stored token only when the reference recorded in that removed
  table names a credential thegn created for this env (a generated
  `thegn-env-create-*` account or the legacy account named after the env) and
  no surviving config field still references the same logical account,
  including its keyring/file aliases
- **AND** a missing global table fails without forgetting anything, and tokens
  read from variables, user files or literals, foreign accounts, and shared
  credentials are preserved
- **AND** if secret removal fails or times out, a toast says the secret may
  remain and shows a retry command; backend details are available in System ▸
  Logs.
- **AND** a reference counts as surviving when the global config file alone or
  the global file merged with the active profile still names it, and when the
  surviving config (including the profile overlay) cannot be read or parsed
  the stored token is kept and reported as unverified without a deletion
  command

#### Scenario: `thegn env rm` applies the same credential-preservation rules

- **WHEN** `thegn env rm <name>` removes the global `[env.<name>]` table
- **THEN** it forgets only the token the removed table's reference names under
  the same ownership and surviving-reference rules as the TUI, never the
  account named after the env by default
- **AND** it fails when no global table exists, and fails with the retry
  command when the stored token may remain, or with an unverified-cleanup
  message when surviving config could not be read

#### Scenario: Panel token status reflects the secret store

- **WHEN** the Environments section renders a configured env
- **THEN** its glyph shows whether a token resolves (present) or is missing,
  computed off-loop during hydration

### Requirement: A host is provisioned once via a resumable state machine and reused by every sandbox on it

thegn SHALL model each container-capable machine as a host that walks a
provisioning state machine (connect → probe runtime → ensure base image by
digest → seed warm volumes → Ready), persisting only durable checkpoints so an
interrupted provision resumes from the last completed step rather than
restarting. A worktree sandbox targeting a `Ready` host MUST spawn without
re-running any host-level step, and a second `ensure_ready` on a Ready host
with a fresh probe MUST perform zero transfers and zero installs.

#### Scenario: First sandbox on a host pays host setup once

- **WHEN** a worktree materializes onto a host that has never been provisioned
- **THEN** the host walks connect/probe/image/volume steps with per-step
  progress shown in the worktree's loading splash, then the sandbox spawns

#### Scenario: Second worktree on the same host is a fast path

- **WHEN** a second worktree materializes onto a host already `Ready`
- **THEN** no host-level work runs (no transfer, no install) and the sandbox
  spawns directly with the digest-pinned image and warm volumes

#### Scenario: Interrupted provisioning resumes, not restarts

- **WHEN** the provisioning process is killed mid-step and `ensure_ready` runs
  again
- **THEN** provisioning resumes from the last durable checkpoint (a partial
  image transfer continues from its recorded byte offset)

#### Scenario: A stalled cat transfer retains its partial

- **WHEN** the SSH cat transfer stops making byte progress and its stall
  deadline expires, including after stdin has closed
- **THEN** the transfer returns a transient error, reaps its child, and keeps
  the remote partial so the next provisioning attempt resumes at its byte
  offset

#### Scenario: A stalled rsync transfer retains its partial

- **WHEN** rsync stops increasing its parsed progress2 byte count, including
  when an exited child has a descendant retaining stdout
- **THEN** the transfer returns a transient error within the stall deadline,
  reaps rsync, and drains stderr independently while keeping `--partial --inplace`
  resume behavior

#### Scenario: A runtime outside the login PATH is found on a remote host

- **WHEN** a remote host has its container runtime in a common Homebrew, Podman
  installer or Nix directory that its non-interactive login shell leaves off PATH
- **THEN** the probe, headroom and later provisioning commands search that
  directory after the host's own PATH and find the runtime, while commands on
  the local machine keep the local PATH unchanged
- **AND** an rsync transfer starts the remote rsync server through the same
  lookup, so a reported rsync can also be launched

### Requirement: Concurrent provisioning of one host is single-flight

thegn SHALL serialize provisioning per host: when N worktrees (or the CLI)
request a host that is mid-provision, later callers MUST await the same
in-flight run — each still receiving live step progress — rather than starting
a duplicate install or transfer. The active host heartbeat MUST be refreshed
while interactive consent is pending and whenever runtime-install progress is
reported, and while a runtime-install command remains in flight, so other
processes continue to recognize the active driver. A non-terminal driver exit
MUST clear its heartbeat.

#### Scenario: Two tabs await one provision

- **WHEN** two worktree tabs materialize onto the same unprovisioned host
  concurrently
- **THEN** exactly one provisioning run executes and both tabs' splashes show
  its progress until both sandboxes spawn

#### Scenario: Consent and installation keep the host drive alive

- **WHEN** interactive consent is pending or a runtime install reports
  progress while its package-manager command is still running
- **THEN** the host heartbeat remains fresh until the drive reaches a terminal
  state or exits

### Requirement: Installing a container runtime on a host requires explicit consent

thegn MUST NOT install software on a host without a per-host grant: a probe
finding no runtime SHALL proceed to installation only via config
(`install_runtime = "auto"`), an interactive confirmation, or an explicit CLI
flag; background provisioning (eager, warm pool) MUST never prompt and never
install. A declined or `"never"`-configured host fails with an actionable
message instead of installing.

#### Scenario: Interactive materialize asks before installing

- **WHEN** a focused worktree targets a host without podman/docker,
  `install_runtime = "ask"`, and thegn can install a runtime there (the host is
  not macOS and has a supported package manager)
- **THEN** a confirmation modal names the host and the runtime before any
  install runs, and declining fails provisioning with the decline recorded

#### Scenario: A Mac without a runtime gets the Mac commands

- **WHEN** a probe reports macOS and no container runtime, and
  `install_runtime` is `"auto"` or `"ask"`
- **THEN** thegn asks for no consent and installs nothing, and provisioning
  fails with a message that gives the commands
  `brew install podman && podman machine init && podman machine start`

#### Scenario: A consent ask lapses with its provisioning attempt

- **WHEN** the provisioning attempt that asked for install consent finishes
  (the ask timed out or the attempt aborted) before the user answers
- **THEN** a still-queued confirmation modal is never raised, an already-open
  one closes with a "lapsed" status line, and no grant or decline is reported

#### Scenario: A consent answer arrives after the parked flight expires

- **WHEN** the user answers a consent modal after its parked provisioning
  flight has expired
- **THEN** the answer is rejected and the status reports that the ask lapsed

#### Scenario: Background paths defer instead of installing

- **WHEN** eager pre-provisioning or warm-pool reconcile encounters a host
  needing runtime installation, and thegn can install a runtime there (the host
  is not macOS and has a supported package manager)
- **THEN** no prompt appears and nothing installs; the work is deferred to a
  focused materialize

#### Scenario: Hosts panel grants honor a never policy

- **WHEN** a user presses `c` for a host whose `install_runtime` is `never`,
  or confirms `host-grant` from its action menu
- **THEN** the panel reports that the config cannot be overridden, opens no
  confirmation for the direct key, resolves no pending consent ask, and writes
  no persisted grant

### Requirement: Host heal backoff belongs only to currently configured hosts

The host heal scheduler SHALL discard attempt and in-flight state for host IDs
that disappear from the current host snapshot. A host removed and later
re-added with the same ID SHALL start with a fresh backoff schedule.

#### Scenario: Removed host is re-added

- **WHEN** a failed host is removed from configuration and later re-added with
  the same ID
- **THEN** its old retry escalation and in-flight marker are forgotten

### Requirement: Orphan session cleanup follows each daemon endpoint

Quit-time orphan cleanup SHALL retain each batch's daemon configuration and
give independent endpoints a chance to complete within one shared quit-time
deadline. A stalled endpoint MUST NOT prevent later batches from being
attempted.

#### Scenario: Reload changes the daemon socket while kills are pending

- **WHEN** orphan kills for an old daemon endpoint are pending as a config
  reload queues kills for a new endpoint
- **THEN** quit cleanup attempts both endpoint batches concurrently within its
  overall bound and reports only kills that completed

### Requirement: Base images are delivered by the best available route and verified by digest before boot

thegn SHALL resolve the multi-arch base image to the target host's
per-architecture digest, skip delivery entirely when that digest is already in
the host's inventory, and otherwise deliver it by the best available strategy —
defaulting to a resumable registry-less transfer over the existing SSH channel,
with registry pull, skopeo copy, remote build, and provider-template lowering
as alternates. The delivered image digest MUST be verified before any sandbox
boots from it; a mismatch refuses to boot.

#### Scenario: Digest already present is a no-op

- **WHEN** `ensure_ready` runs against a host whose inventory already contains
  the per-arch image digest
- **THEN** no bytes are transferred and the image step completes immediately

#### Scenario: Registry unreachable falls back to transfer

- **WHEN** the preferred registry pull fails but the SSH transfer route is
  available
- **THEN** delivery falls back to the registry-less transfer with a status
  note, not a provisioning failure

#### Scenario: Digest mismatch refuses to boot

- **WHEN** a delivered image's digest does not match the resolved per-arch
  digest
- **THEN** the host fails with a "digest mismatch — refusing to boot" error and
  no sandbox starts from the image

### Requirement: Hosts are declared globally and referenced by envs

thegn SHALL read host definitions only from global configuration
(`[host.<name>]`); repo overlays MUST NOT be able to define hosts. An
`[env.<name>]` MAY reference a host by name so multiple envs share one host's
provisioning; an ssh env without a host reference SHALL keep today's behavior
via an implicit anonymous host whose install consent is `never`.

#### Scenario: Two envs share one host's setup

- **WHEN** two envs both set `host = "gpu-box"` and worktrees on each
  materialize
- **THEN** host provisioning runs once and both envs' sandboxes spawn from the
  same image and warm volumes

#### Scenario: Inline-ssh env keeps working without a host section

- **WHEN** an env has `[env.<name>.ssh]` connection details and no `host` key
- **THEN** sandboxes spawn as before, with no runtime installation ever
  attempted on that machine

### Requirement: Named SSH envs inherit missing connection knobs from the worktree target

For a named `[env.<name>]` with an SSH or mosh placement and a blank
`ssh.host`, the worktree's existing remote target SHALL supply the host, port
and agent-forwarding settings, and SHALL also supply its `ssh_config`,
`jump_host`, `identity` and `extra_args` wherever the env leaves them unset
(an empty `extra_args` list counts as unset). Each populated env connection
field SHALL take precedence over its corresponding target field. Without an
existing remote target, the env SHALL fall back to the global
`[sandbox.remote]` host, port and agent forwarding.

#### Scenario: Blank-host SSH env inherits the target's connection knobs

- **WHEN** a named SSH env leaves `ssh.host` blank over a worktree remote
  target that sets `ssh_config`, `jump_host`, `identity` and `extra_args`
- **THEN** the resolved placement keeps the target's host, port and
  `forward_agent` plus all four connection knobs, and an env-set knob such as
  `identity` overrides only its corresponding target field

### Requirement: Panes behind a jump host use ssh

An interactive pane on an SSH placement whose resolved `jump_host` is set SHALL
use plain ssh whatever `transport` is configured, because a jump host cannot
carry mosh's UDP session. `thegn doctor` SHALL report the effective transport
and note each target where this replaces mosh.

#### Scenario: Default transport with a jump host

- **WHEN** an SSH env or named SSH host sets `jump_host` and leaves `transport`
  at its default
- **THEN** the pane argv is `ssh -J <jump_host> ... -t <host>`, not mosh
- **AND** `thegn doctor` reports transport `ssh` with a note naming `jump_host`

#### Scenario: Explicit mosh with a jump host

- **WHEN** an `[env.<name>.ssh]` or `[host.<name>.ssh]` table sets both
  `transport = "mosh"` and a non-blank `jump_host`
- **THEN** `thegn config validate` warns that the transport is ignored, without
  rejecting the config

### Requirement: SSH remote scripts are opaque to the login shell

SSH control-plane commands, remote worktree commands, SSH build jobs, remote
home probes, seeding, and interactive SSH or mosh launch scripts SHALL use a
fixed, login-shell-safe wrapper that carries the actual script as encoded data
and runs it with `/bin/sh`. User data embedded in a POSIX shell script MUST NOT
be parsed by the remote login shell on these command surfaces. Native SSH
bridge startup and SSH-backed resident bridge argv are outside this requirement.
The wrapper SHALL leave the SSH stdin stream available to commands that read
input. SSH placement control commands SHALL extend PATH with the same shared
directories as the runtime probe before running the command.

#### Scenario: Container control finds the runtime the probe found

- **WHEN** a remote host has podman only in a shared PATH directory such as
  `/opt/homebrew/bin`, which its non-interactive SSH PATH lacks
- **THEN** the runtime probe reports podman present and the following inspect
  and run commands execute that same podman

#### Scenario: Hostile git metadata stays an argument on a fish host

- **WHEN** an SSH worktree command contains a commit subject or file name with
  shell metacharacters and backslashes
- **THEN** the remote login shell passes only the fixed wrapper to the script
  interpreter, and the value reaches the command as literal data

### Requirement: Checkpoint restore refuses to discard unpulled work

`thegn env restore` SHALL pull the sandbox's commits before it sends the
restore request. When the pull fails, cannot bring the sandbox's work home, or
cannot prove the sandbox clean or present, the command SHALL fail without
sending the restore request. With `--force` it SHALL warn and restore.

#### Scenario: A failed pull stops the restore

- **WHEN** `thegn env restore <id>` runs and the pull from a listed sandbox fails
- **THEN** the command returns an error and no restore request is sent

#### Scenario: Force accepts the loss

- **WHEN** the same command runs with `--force`
- **THEN** it warns that unpulled work is lost and restores the checkpoint

### Requirement: SSH worktree commits can be pulled back and cleaned up

For an SSH env whose worktree is recorded at a remote path, `thegn env pull`
SHALL fetch the remote branch and fast-forward the local lane branch only when
the remote head is a descendant and the local checkout is clean. A divergent
or locally dirty checkout SHALL be retained in a scratch ref and reported
without moving the lane branch. `thegn env down` SHALL use the same pull gates,
retain the remote directory when the pull cannot safely advance the local
branch, and otherwise remove the remote directory and clear its recorded
location so a later `env up` can seed it again. SSH pull results, including
staging failures, SHALL be appended to the Git audit JSONL file as `pull`
events; eligible lane push attempts SHALL also be appended as `push-lane`
events with their result, including failures, following the existing Git audit
contract.

#### Scenario: Pull commits from an SSH worktree

- **WHEN** an SSH worktree has a commit absent from its local lane branch and
  that commit descends from the local tip
- **THEN** `thegn env pull` fast-forwards the local lane branch to that commit

#### Scenario: SSH teardown preserves a divergent worktree

- **WHEN** the remote SSH worktree has diverged from the local lane branch
- **THEN** `thegn env down` reports the divergence and keeps the remote
  directory for reconciliation

#### Scenario: SSH teardown removes a pulled worktree

- **WHEN** the remote SSH worktree is up to date or fast-forwards the local
  lane branch
- **THEN** `thegn env down` reports the pull result and whether the remote
  directory was removed, and clears the recorded remote location

#### Scenario: A refused `--stop` leaves the sshfs projection mounted

- **WHEN** `thegn env down --stop` runs on an SSH or local env (with or without
  `data = "sshfs"`)
- **THEN** it refuses before unmounting anything, so the projection stays
  mounted

### Requirement: Host state is inspectable and failures are actionable

thegn SHALL surface each host's state (state-machine position, runtime info,
inventory, last error) in the panel and via `thegn host list|status`, and
every failure MUST carry its step, message, and whether retry can succeed —
mapped to actionable UI text and CLI exit codes (0 ready, 1 fatal, 2
retryable). Retrying a failed host resumes from the failed step.

#### Scenario: Failure names the step and the remedy

- **WHEN** provisioning fails because installation was declined
- **THEN** the error surfaced in the panel/modal names the host, the step, and
  how to grant consent

#### Scenario: Probed host data is terminal-safe

- **WHEN** a host probe or a previously persisted capability record contains
  terminal control characters in its OS or runtime version
- **THEN** those characters are stripped before the values are stored or read
  back, so `thegn host status`, `thegn host list`, the panel, and the Hosts
  modal never print them

#### Scenario: Only safe runtime socket paths are used

- **WHEN** a probe reports a runtime socket path that is relative, contains
  `?` or `#`, or carries whitespace or control characters, including from a
  capability record persisted before this check
- **THEN** the socket is discarded rather than appended to the `ssh://` daemon
  URL, while an absolute URL-safe path such as
  `/run/user/alice@example.com/podman/podman.sock` is retained

#### Scenario: CLI provisions headlessly

- **WHEN** `thegn host provision <name>` runs in a terminal
- **THEN** each step prints progress (including transfer bytes) and the exit
  code distinguishes ready, fatal, and retryable outcomes

#### Scenario: Resetting provisioning cache preserves the host definition

- **WHEN** `thegn host rm-cache <name>` resets a provisioned DB-backed host
- **THEN** its cached state, inventory, and events are cleared while the stored
  host definition remains available for the next probe and provision

#### Scenario: Re-probe progress is visible and recovery restarts backoff

- **WHEN** a failed host is manually re-probed and reports progress, then
  reaches Ready before failing retryably again
- **THEN** the panel shows the active re-probe progress, and the later failure
  waits through the first heal backoff interval

### Requirement: Hosts are addable without editing configuration

thegn SHALL let a user add a host by typing its target (`user@host[:port]`
or a dumbpipe ticket) in the new-worktree wizard's "+ add host…" row or via
`thegn host add`; the definition persists in the state DB, becomes a
selectable env immediately, and is shadowed by a declarative `[host.<name>]`
of the same name.

#### Scenario: Wizard add-host round trip

- **WHEN** the user picks "+ add host…" in the wizard and submits `user@box`
- **THEN** the host is persisted, the wizard re-opens with the new host
  selectable, and provisioning (with the consent flow) starts on selection

#### Scenario: Host add stores SSH routing options

- **WHEN** `thegn host add user@127.0.0.1 --port 60022 --jump-host user@mac
--transport ssh` runs
- **THEN** the saved host stores the separate port, jump host, and SSH pane
  transport
- **AND** its SSH command includes `-J user@mac`

#### Scenario: IPv6 host targets

- **WHEN** the user adds `user@fe80::1` or `user@[2001:db8::7]:2222`
- **THEN** an unbracketed IPv6 literal is the whole host on port 22, and a
  bracketed literal takes the port after `]:`; bracketed spelling is retained
  for the SSH destination and file-transfer operands use brackets before
  appending `:path`

#### Scenario: Unsafe host targets are rejected before persistence or use

- **WHEN** the user adds or binds an SSH target or Iroh description whose
  user, host, or ticket starts with `-`, contains whitespace or control
  characters, or whose Iroh user contains `@`
- **THEN** the add or bind fails before the target is persisted or passed to
  ssh or dumbpipe, including for declarative `[host.*]` and previously
  persisted definitions

#### Scenario: Iroh ticket references resolve and validate at bind time

- **WHEN** the user supplies `dumbpipe:env:VAR` or `dumbpipe:file:PATH`
  (including a `file:` path containing spaces) or a declarative Iroh host uses
  such a secret reference
- **THEN** the reference is expanded at binding time and the resolved ticket
  is validated like a literal ticket, and the path spelling is never passed to
  dumbpipe

#### Scenario: Iroh target errors never leak the ticket

- **WHEN** add-host parsing or host binding rejects an Iroh user or ticket
- **THEN** the reported error names the failing component and does not include
  the ticket value or resolved ticket

#### Scenario: Empty dumbpipe ticket is rejected before persistence

- **WHEN** the user adds `dumbpipe:` or `dumbpipe:   `
- **THEN** the add operation fails with a ticket error and persists no host

#### Scenario: Add-host input rejects extra words

- **WHEN** the user submits add-host input with words beyond `user@host[:port]`
  or `dumbpipe:<ticket> <user>` in the wizard or Hosts panel
- **THEN** the UI reports an input error and does not persist a host

#### Scenario: Config shadows a DB-added host

- **WHEN** a `[host.<name>]` exists in config.toml with the same name as a
  DB-added host
- **THEN** the config definition wins and `thegn host add`/`rm` refuse to
  override it

#### Scenario: Dumbpipe failure keeps its diagnostic safe to report

- **WHEN** provisioning with an Iroh ticket fails before dumbpipe opens its
  local listener
- **THEN** the reported error preserves dumbpipe's stderr explanation, omits
  the resolved ticket, and contains no terminal control characters

#### Scenario: Missing dumbpipe explains how to install it

- **WHEN** the `dumbpipe` binary is not on PATH
- **THEN** the provisioning error and `thegn doctor` row name `dumbpipe` and
  include an install hint

### Requirement: Repo toolchains materialize automatically on hosts

thegn SHALL detect a repo's stack (nix flake/devenv/shell.nix, tool-version
pins, or plain language manifests including package.json, pyproject,
deno.json, build.sbt) and materialize a working toolchain inside the host
sandbox — the repo's own devshell when it has one, an explicitly pinned mise
setup when it declares versions, else a synthesized nix devshell warmed into
the host's shared /nix volume — with `[toolchain]` config controlling the
mode and per-language package sets.

Admission, cache identity, lease, publication, readiness, and retention
requirements for synthesized devshells are superseded by the
`Synthesized toolchains use admitted immutable generations` requirement in the
active `make-synth-toolchain-transactional` change.

#### Scenario: A python repo without nix gets a devshell

- **WHEN** a worktree of a repo with only `pyproject.toml` opens on a Ready
  host
- **THEN** a synthesized devshell (python + uv by default) is warmed and the
  pane opens inside it; a second worktree on the same host reuses the warm
  volume without rebuilding

#### Scenario: Explicit pins win over synthesis

- **WHEN** the repo carries `.tool-versions`/mise pins
- **THEN** the mise tier provisions those exact versions instead of the
  synthesized devshell

### Requirement: The personal layer applies to host-backed sandboxes

thegn SHALL apply the user's `[sandbox.home]` personal layer (dotfiles,
setup commands, agent CLIs + their logins, atuin) to host-backed sandboxes by
default, over the host's generic exec channel, honoring the existing shell
strategy knobs; personal-layer failures MUST be best-effort (warned, never
blocking the pane). Personal source files SHALL be opened beneath the
permitted host HOME or Nix store root, preserving symlink aliases only when
their resolved target remains beneath one of those roots. A selected file
whose identity changes or cannot be verified at open time SHALL fail that
personal-layer read.
When setup is enabled, a configured setup script that exists on the host MUST
be read as host-backed setup content; unreadable or non-UTF-8 host scripts
MUST be reported as a failed best-effort setup step. A missing host path, or
a path that cannot exist on the host because an intermediate component is a
file, remains an in-sandbox `sh <path>` command. Clean strategy MUST omit
setup-script resolution entirely. A resolution failure MUST NOT skip other
host provisioning steps or record the success marker.
The host provisioning generation marker MUST be published only after every
required step and file-delivery attestation succeeds. Marker inspection and
publication MUST use stable home-directory and file descriptors, refuse
symlinks and unexpected file types without following them, and write through
the exclusively created owner-only temporary file descriptor inside a private
temporary directory. Publication
MUST use an atomic replacement and sync both the file and HOME directory. If
publication is interrupted after rename or HOME sync fails, a later probe of
the matching generation MUST sync HOME before accepting it; if that sync
fails, the probe MUST request a retry. An existing marker that is not a
regular non-symlink file MUST be refused. A matching generation marker MUST
also have owner-only permissions to be accepted.

#### Scenario: A visible marker from an interrupted rename is recovered

- **WHEN** publication is interrupted after the marker rename but before HOME
  is synced
- **THEN** the next same-generation probe syncs HOME before returning `HAVE`
- **AND** a failed HOME sync leaves the generation eligible for reprovisioning

#### Scenario: A substituted marker entry is refused

- **WHEN** another writer substitutes a symlink at the marker entry during
  publication
- **THEN** publication refuses the changed entry without following it

When the host control channel cannot connect or its initial probe fails, the
provisioning pipeline MUST skip personal-layer work and warn with the concrete
connect or probe cause.

#### Scenario: Exec-channel failures retain their cause

- **WHEN** the control-channel connect fails, or connect succeeds and the probe
  fails
- **THEN** the probe is skipped after a connect failure, and the warning names
  the failing cause in either case

Dotfile uploads SHALL read only regular files whose resolved targets are
confined beneath the canonical host home or `/nix/store`. Missing entries are
skipped; resolution, confinement, and read failures SHALL be warned without
including file contents and remain best-effort. Reads SHALL use a verified
regular-file handle anchored beneath the allowed root so replacing a dotfile
entry after validation cannot redirect bytes into the provider upload.

#### Scenario: Agent logins ride into a host sandbox

- **WHEN** a worktree provisions on a host with agents configured
- **THEN** the agents' host config/credential files are present in the
  container home and the shell uses the user's dotfiles per strategy

#### Scenario: Remote agent settings do not advertise an unusable thegn MCP

- **WHEN** a Sprites or Vercel environment syncs agent settings during
  provisioning
- **THEN** thegn removes only its marked MCP entries for agents other than pi
  because the in-environment agent has no scoped control endpoint; the host
  remains responsible for dispatch and reporting, and user-owned MCP entries
  are preserved

#### Scenario: Remote pi settings use the fenced in-environment resolver

- **WHEN** a Sprites or Vercel environment provisions pi 1.8.0 or later
- **THEN** its thegn-managed MCP entries run through the in-sandbox resolver
  instead of a host path, while user-owned entries are preserved
- **AND** the resolver runs `thegn` from `PATH`, else falls back to
  `/var/tmp/thegn-bridge` only when the bridge root and digest directory are
  owned by the agent's user, private (no group or world permissions), and not
  symlinks, and the binary is owned by the agent's user, regular, executable,
  not a symlink, and not group- or world-writable

#### Scenario: A remote placement never receives a host provider home path

- **WHEN** an agent launches on a non-local placement (a Sprite, a provider
  VM, an ssh host) and the active bundle or account selection names a
  provider credential home (`CODEX_HOME`, `CLAUDE_CONFIG_DIR`, …)
- **THEN** that host path and the mounts carved for it are not exported into
  the target; native provider exec uses the selected remote account path when
  one exists, otherwise the agent uses the target's default home, where an
  uploaded login lands

#### Scenario: Host parity without Nix skips Nix-dependent personal-layer steps

- **WHEN** a host-backed sandbox uses the host-parity shell strategy with
  `allow_nix = false`
- **THEN** its plan omits closure transfer, profile installation, substitution,
  and home-manager activation steps that require Nix

### Requirement: Host-parity home closure pushes are bounded and best-effort

When host-parity provisioning pushes the host home closure to a configured
binary cache, thegn SHALL run the host's `nix copy` under a 75-second process
supervision deadline. A timeout, missing Nix executable, or copy failure SHALL
produce a warning without exposing the cache URL or raw subprocess diagnostics,
and provisioning SHALL continue so the sandbox can use its other substituters.

#### Scenario: Hosted-cache push exceeds its deadline

- **WHEN** the host-side Nix copy does not finish within 75 seconds
- **THEN** the process is terminated, the warning reports the timeout without
  revealing cache credentials, and sandbox provisioning continues

### Requirement: Sprites checkpoint and restore outlast the control timeout

Sprites checkpoint create and restore requests SHALL have their own deadline of
10 minutes, not the 30-second control timeout, and SHALL fail when the progress
stream is silent for 2 minutes. When a restore request may have reached the
provider but no result arrived, `thegn env restore` SHALL still re-verify a
declared network policy and SHALL fail, reporting the sandbox's state as unknown.

#### Scenario: A slow restore completes

- **WHEN** the completion event arrives 40 seconds after the restore request
- **THEN** the restore succeeds

#### Scenario: A restore stops reporting

- **WHEN** the restore stream is silent past the idle limit
- **THEN** the network policy is re-verified and the restore is reported failed
  with an unknown state

### Requirement: Sprite checkpoints are captured and spares recycle in place

thegn SHALL persist the checkpoint id created at the end of sprite
provisioning (base snapshot + pool spare rows) and SHALL recycle stale or
delete-released spares by restoring them to their checkpoint in place instead
of destroying and rebuilding, guarded by lockfile freshness, falling back to
destroy on any restore failure.

Pool reconciliation SHALL acquire the per-spare lease and re-read a candidate
before recycling or destroying it. It SHALL act only while the ledger row still
matches the observed ready generation. An undated or future-dated `claiming`
row, or one last updated longer ago than the claim grace window, SHALL be
quarantined when its spare lease is free.

#### Scenario: A stale spare recycles in seconds

- **WHEN** the pool maintainer finds a ready spare past its idle TTL with a
  fresh checkpoint
- **THEN** the spare is restored to its checkpoint and returned to `ready`
  without a from-scratch rebuild

#### Scenario: A concurrent claim wins over stale reconciliation

- **WHEN** a worktree tries to claim the candidate after reconciliation's last
  ledger read while reconciliation holds that spare's lease
- **THEN** the claim leaves the row `ready` while the lease is held, so
  reconciliation completes or skips its provider action before any later claim

#### Scenario: An undated claim is not retried forever

- **WHEN** reconciliation finds a `claiming` row with an unusable timestamp and
  no process holds that spare's lease
- **THEN** the row is quarantined for operator review

#### Scenario: An interrupted dated claim is not left claiming forever

- **WHEN** reconciliation finds a `claiming` row last updated longer ago than
  the claim grace window and no process holds that spare's lease
- **THEN** the row is quarantined for operator review

#### Scenario: Lock-stale spares do not displace usable pool spares

- **WHEN** reconciliation targets one ready spare and finds two: an older
  spare built against the current `flake.lock` and a newer spare built against
  an older lockfile
- **THEN** reconciliation ranks lock-current spares ahead of lock-stale
  spares, destroys the stale spare as surplus, and keeps the usable spare
  ready; it replenishes only if the remaining pool is below target

When a lock-stale spare is within the target pool, it is destroyed and
replenished rather than restored from a stale checkpoint.

### Requirement: A repo `.thegn.*` overlay is a clamped request, not an override

The effective sandbox for a worktree SHALL be resolved by clamping the repo-root
`.thegn.{toml,yaml,yml,json}` `[sandbox]` overlay against the trusted base
(global config plus the active profile overlay). The repo layer, being the
least-trusted authorship layer, MAY only _request within_ the trusted bound: a
constraint field may tighten but never weaken; a configured trusted ceiling
that the clamp cannot compare is retained and the repo request is denied. A
grant is normalized to a value that the sandbox backend can enforce. A field
the repo may not set is dropped. Every sandbox overlay key, including environment passthrough,
egress, nested Git policy and placement selectors, MUST have an explicit
repo-layer classification; adding a key without a classification MUST fail
the classification audit. Trusted owner configuration such as
`[workspace.<slug>]` remains trusted and may grant policy (for example, extra
workspace mounts); it is not controlled by the repository's `.thegn.*` file.
The repository's top-level `env` selector MAY name a globally configured
environment only when its resulting sandbox does not weaken the clamped base;
otherwise the selector is denied and the configured default is used.
For resource limits, a `cpu`, `memory`, `cpu_total` or `memory_total` of `0`
disables the cap, so a selected environment carrying `0` under a nonzero
trusted cap weakens the base. An unset or `auto` trusted `cpu_total` is a
host-derived ceiling of at least one core, so a repo `cpu_total` above one core
cannot be compared with it and is denied. A positive trusted `cpu_total` below
millicore precision (such as `0.0005`) is a real ceiling, not a disabled cap;
an unprovable comparison retains it and denies the repo request, and a grant
outside the cap builder's representable range is denied. A selected
environment whose `network_allow` is empty under a non-empty trusted list
allows every host and therefore weakens the base. A repo `network_allow` entry
is granted only when a trusted pattern covers it as a pattern: an exact `=host`
ceiling covers only that exact entry, never the bare `host` that also reaches
its subdomains.
Byte-size limits accept the `k/m/g/t` suffixes
and their `kb/mb/gb/tb` spellings; a `%` size cannot be compared with an
absolute trusted ceiling and is denied with a reason saying so. For
`memory_high`, `%` is relative to the pane's `memory` limit, but repo clamp
comparison still requires an absolute size. Trusted `memory_total` accepts a
systemd byte size, a bare byte count, or a percentage from greater than `0%`
through `100%` of installed memory; `0%` disables the aggregate cap.
Every denial MUST be surfaced (a log line, plus a deduped
notification and status on the launch path) and MUST NOT halt the worktree —
resolution continues with the clamped sandbox. The named-env `[env.<name>]
sandbox` overlay is globally defined (trusted) and applies unclamped on top of
the clamped repo base.

#### Scenario: A repo cannot disable the sandbox or choose a backend

- **WHEN** a repo overlay sets `enabled = false` or `backend = "host"`
- **THEN** the request is denied, the effective sandbox keeps the trusted values,
  and a denial is surfaced

#### Scenario: A repo may tighten a constraint

- **WHEN** the trusted network mode is `nat` and a repo overlay sets
  `network = "none"`
- **THEN** the effective network mode becomes `none` (a strict tightening)

#### Scenario: A repo cannot widen egress beyond the trusted ceiling

- **WHEN** the trusted `network_allow` is `["*.github.com"]` and a repo overlay
  requests `["api.github.com", "evil.com"]`
- **THEN** the effective allow-list is `["api.github.com"]` and the uncovered
  entry is denied

#### Scenario: A repo cannot widen an exact host ceiling to its subdomains

- **WHEN** the trusted `network_allow` is `["=pages.example"]` and a repo
  overlay requests `["pages.example"]`
- **THEN** the entry is denied, because the bare name also reaches every
  subdomain of `pages.example`

#### Scenario: A repo cannot lift the default aggregate CPU cap

- **WHEN** the trusted `cpu_total` is unset or `auto` and a repo overlay
  requests `cpu_total = "64"`
- **THEN** the request is denied and the host-derived aggregate cap stays in
  force, while a request for `1` core or less is granted

#### Scenario: A repo-selected environment cannot empty the trusted allow-list

- **WHEN** the trusted `network_allow` is `["crates.io"]` and the repo's `env`
  selector names an environment that sets `network_allow = []`
- **THEN** the selector is denied and the configured default environment is used

#### Scenario: An empty repo allow-list denies all egress

- **WHEN** a repo overlay sets `network_allow = []`
- **THEN** the effective policy denies all egress (a universal DNS block)

#### Scenario: An uncomparable trusted resource ceiling is retained

- **WHEN** the trusted CPU ceiling is `2e0` or a positive sub-millicore value
  such as `0.0005` and the repo requests `8`, or the trusted memory ceiling is
  `4gb` and the repo requests `8g`
- **THEN** the trusted value remains effective and each repo request is denied

#### Scenario: A granted resource limit reaches systemd

- **WHEN** the trusted limits are CPU `2` and memory `4g`, and the repo requests
  CPU `500m` and memory `32b`
- **THEN** the granted limits are normalized to `0.5` cores and `32` bytes,
  and the systemd backend emits `CPUQuota=50%` and `MemoryMax=32`

#### Scenario: A granted aggregate limit stays parseable downstream

- **WHEN** the trusted limits are `cpu_total = "4"` and `memory_total = "8g"`,
  and the repo requests `cpu_total = "500m"` and `memory_total = "1024b"`
- **THEN** the resolved config carries `0.5` cores and `1024` bytes, and the
  aggregate limit parsers resolve them to a real quota (`50%` and `1024`)
  rather than dropping an unreadable spelling

### Requirement: The sandbox shell override is a literal program behind a containing boundary

A configured `[sandbox] shell` or `[env.<name>.sandbox] shell` SHALL be treated
as a literal shell program name or absolute path, never as shell syntax or a
snippet. Whenever the override is honored, the launcher SHALL shell-quote it as
a single program token in the login-shell command (`exec <quoted> -l`) so
metacharacters, quotes, spaces, and operators cannot become syntax or extra
arguments. The override SHALL be honored only when the effective launch
confinement boundary genuinely contains the pane: a containing local backend, a
selected devcontainer provider session, or a managed placement that owns its
own isolation (including a provider pane such as Sprites with `exec = "cli"`
and a Kubernetes pod) even when that placement's nested sandbox backend is
`none`. Host-process launches — including the bare host fallback, local
`backend = "none"`, a Windows Job Object or AppContainer launch, and an
uncontained SSH spec — MUST ignore the override and use the normal login-shell
or in-sandbox probe chain without it, so a repository overlay cannot inject
shell operators into a host command interpreter.

#### Scenario: A host-process launch ignores a hostile shell override

- **WHEN** a repository `.thegn.toml` sets `[sandbox] shell = "x&whoami&rem"`
  and the launch settles on a bare host fallback, Windows Job Object, or an
  uncontained SSH spec
- **THEN** the composed argv contains neither the override nor its shell
  operators and runs the normal login shell instead

#### Scenario: A managed placement preserves its shell preference

- **WHEN** a Sprites env with `exec = "cli"`, a Kubernetes pod with no nested
  backend, or a selected devcontainer session sets `shell = "/bin/bash"`
- **THEN** the composed command honors `exec /bin/bash -l` as one quoted
  program token

### Requirement: Zone egress ceilings preserve only fully covered member rules

When a zone ceiling narrows a member's non-empty `network_allow`, thegn SHALL
keep a member rule only when a parsed zone rule covers the member rule's full
host and port range. If every member rule is removed, the resulting policy
SHALL deny all egress with a universal block rather than treating the empty
allow list as unrestricted. This applies on launch paths that apply the zone
clamp and use a backend that supports its deny-all policy; provider provisioning
through `thegn env provision` currently skips the zone clamp.

#### Scenario: A zone filters out every member rule

- **WHEN** the member allows `example.com` and the zone ceiling allows only
  `=example.com`
- **THEN** the member rule is removed because it also allows subdomains, and the
  effective policy has a universal block instead of an unrestricted allow list

### Requirement: Additive repo requests are trust-on-first-use gated

The system SHALL gate additive sandbox requests from a repo overlay (extra
mounts, volumes, `init_script`, `prepare`, `image`, `ports`, `gpu`,
`nix_daemon`) and repo-authored lifecycle hooks (`[hooks]` entries, gated per
event as `hooks.<event>` categories): such a request MUST NOT be applied
unless a matching approval has been recorded. An unapproved additive request
is surfaced as pending, not applied, and the worktree still opens — an
unapproved hook in particular MUST NOT run and MUST NOT block the lifecycle
operation it is attached to. Each unapproved sandbox request (mounts, volumes,
`image`, `ports`, `gpu`) also records a denial in the clamp trace, so
`thegn config explain --repo <path>` shows it. Ports, image and GPU use the
`Gated` classification; volumes use `AccumulateGated`. Approval is matched by
the request's canonical form, so a later edit that changes the requested set
re-prompts. Approved repo ports accumulate onto trusted ports; they MUST NOT
replace the trusted list.

#### Scenario: An unapproved mount is not applied

- **WHEN** a repo overlay requests `mounts = ["/etc:/host-etc:ro"]` with no
  recorded approval
- **THEN** the mount is not bound and the request is surfaced as pending

#### Scenario: An unapproved volume appears in the clamp trace

- **WHEN** a repo overlay requests `volumes = { "/host/cache" = "/cache" }`
  with no recorded approval
- **THEN** the volume is not bound, the request is pending, and the clamp
  trace records a denial for `sandbox.volumes`

#### Scenario: An approved request applies on the next launch

- **WHEN** the same requested set has been approved
- **THEN** the request is applied at the next worktree launch

#### Scenario: An approved repo port preserves trusted ports

- **WHEN** trusted ports are `9000:9000` and `9100:9100`, and the repo requests
  and receives approval for `3000:3000`
- **THEN** all three ports are effective

#### Scenario: An unapproved repo hook neither runs nor blocks

- **WHEN** a repo `.thegn.toml` declares `[hooks] pre_destroy` entries with no
  recorded approval and the user deletes the worktree
- **THEN** the hooks do not run, the removal proceeds, and the request is
  surfaced as pending

### Requirement: A key's resolution is explainable

The system SHALL provide `thegn config explain <key>` reporting the effective
value, the trust layer that set it, and — for `sandbox.*` keys with a repo path
— the clamp trace (which requests were denied or are pending, and why).
When a repository root is supplied, the explanation SHALL include the effective
`[workspace.<slug>]` value and its `Workspace` trace entry, so CLI and MCP
explanations report the same repository-specific value.
The project/worktree Info popup and command palette SHALL expose the same
read-only explanation for a supplied key in the active or explicitly selected
repository. The display SHALL preserve the CLI's redaction for the effective
value and every contributing layer, and SHALL show reload or clamp status plus a
clear result for invalid or unavailable keys. The lookup MUST run off the UI
event loop, and a result MUST be discarded if its request or selected repository
is no longer current. Untrusted repository overlay text and repository paths
shown in the text trace SHALL be rendered single-line with terminal controls
and line breaks neutralized. JSON explanations SHALL escape terminal-sensitive
scalar characters while preserving formatting and the decoded values. They
SHALL retain the existing `cascade_value` field and expose the redacted resolver
trace as `trace` entries with `layer` and `value` fields.

#### Scenario: Explain shows why egress was clamped

- **WHEN** `thegn config explain sandbox.network --repo <path>` is run against
  a repo whose overlay requested `network = "host"`
- **THEN** the output shows the effective value, its origin layer, and the denial
  reason for the repo request

#### Scenario: Repo overlay text cannot forge clamp trace lines

- **WHEN** the repo overlay requests a mount containing a newline, escape
  sequence or bidi format character
- **THEN** the text explanation contains no raw terminal-sensitive character
  and no separate line begins with the forged text

#### Scenario: JSON explanation stays terminal-safe and value-preserving

- **WHEN** `thegn config explain sandbox.mounts --repo <path> --json` renders
  an untrusted pending mount
- **THEN** the JSON document contains no raw terminal-sensitive scalar and
  parsing it recovers the original pending request string

#### Scenario: Explain a key from project Info

- **WHEN** the user opens Info for a project or worktree, presses `c`, and enters
  a setting key
- **THEN** the popup shows its effective value, contributing layers, and
  applicable reload or clamp status

#### Scenario: Explain a key from the command palette

- **WHEN** the user selects Explain configuration key from the palette and
  enters a setting key
- **THEN** the explanation uses the active worktree or the explicitly selected
  project/worktree as its repository context

#### Scenario: A stale explanation is discarded

- **WHEN** a repository-aware explanation finishes after the selected repository
  changes
- **THEN** the old result does not replace the current popup

#### Scenario: A secret stays masked in every layer

- **WHEN** an explained setting or one of its parent keys is sensitive
- **THEN** the effective value and every displayed layer mask the secret

### Requirement: Backends are described by one profile table

Every runtime `Backend` SHALL have a `BackendProfile` (label, binary, family, rootful) and every per-backend decision (label, probe binary, OCI-ness, argv construction) MUST derive from it, keyed by `BackendFamily` rather than per-variant arms. `Backend::parse` MUST use the `config_enum!` alias table; a reserved config kind parses to no runtime backend.

#### Scenario: New OCI runtime

- **WHEN** a backend is added with `family: Oci`
- **THEN** the enter-argv builder and the container-removal loops serve it with no new match arm

#### Scenario: Reserved kind has no runtime

- **WHEN** `Backend::parse("wsl")` is called
- **THEN** it returns `None`

### Requirement: OCI pull deadlines stop the runtime process tree

When an OCI image prefetch exceeds its deadline, thegn SHALL signal the pull's
process group and wait for the direct child to exit before returning failure.
For rootful Podman invoked through sudo, thegn SHALL signal the sudo front end
and wait for it to exit so sudo's monitor can clean up the privileged command.

#### Scenario: A rootful pull exceeds its deadline

- **WHEN** `sudo -n podman pull` exceeds the prefetch deadline
- **THEN** the sudo front end exits after its monitor cleans up the privileged
  pull, before the prefetch returns

### Requirement: OCI pull progress parses runtime layer lines accurately

The pull-progress parser SHALL fold Podman and Docker output into layer counts
without inventing layers that never finish. Podman completion lines that carry
a trailing progress-bar remnant (`Copying blob <id> done   |`) and cached-layer
lines (`Copying blob <id> skipped: already exists`) SHALL mark the layer
complete. A Docker image header `<tag>: Pulling from <repo>` SHALL NOT register
as a layer, even when the tag is a lowercase hex string of six or more
characters, so the following real layer produces accurate done and total
counts.

#### Scenario: Podman completion marker variants finish their layers

- **WHEN** a Podman pull emits `Copying blob <id> done   |` and
  `Copying blob <id> skipped: already exists`
- **THEN** each line marks its layer complete and the completed count matches
  the total layer count

#### Scenario: Docker hex-tag image header is not a layer

- **WHEN** a Docker pull is for an image whose tag is a lowercase hex string
  and emits `<tag>: Pulling from <repo>` before its layer lines
- **THEN** the header registers no layer and the first real completion reports
  one done layer out of one total

### Requirement: Containment is derived from the executed argv

The containment backend reported for a pane SHALL be derived from the argv that pane executes, not
from the configured, persisted, or user-selected backend. A resolver that returns a container
backend while composing a bare host shell MUST produce a `host` label.

Derivation MUST consider only words in command position, so that an argument that merely contains a
runtime's name — a worktree path, a git remote, an image reference — can never promote a host shell
into a claimed container. Where a launch is wrapped by a transport that hands off to a runtime
(`sudo -n podman`, `kubectl exec … -- podman …`, an ssh remote command), the runtime MUST still be
recognised.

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

### Requirement: The containment label is gated against every backend

The mapping from a launch argv back to its backend SHALL be verified against the real argv builder
for every supported backend, over a backend list that is exhaustive by construction, so that adding
a backend or changing how one is spelled fails the build rather than silently reopening a false
containment claim.

#### Scenario: A backend is added

- **WHEN** a new `Backend` variant is introduced without extending the gate
- **THEN** the test suite fails to compile

#### Scenario: A backend's argv changes shape

- **WHEN** a backend's rendered argv no longer maps back to that backend
- **THEN** the round-trip test fails

### Requirement: Recorded intent is distinct from observed containment

A per-worktree or per-terminal sandbox pick SHALL be persisted as a deliberate override so it
survives restarts and can be re-resolved later. That recorded intent MUST NOT be used as the value
displayed as the pane's containment; display MUST come from what the launch actually entered, so a
pick that could not be honoured on one run is neither forgotten nor shown as fact.

#### Scenario: A pick that could not be honoured, across a restart

- **WHEN** a terminal was created with a container pick that degraded to the host, and thegn is
  restarted
- **THEN** the chip reports the containment the pane actually has
- **AND** the original pick is still used when re-resolving, so it takes effect once the runtime is
  running

### Requirement: A dormant runtime is offered, not silently skipped

When a launch would degrade because a runtime is installed but not running, thegn SHALL distinguish
that state from "not installed" and offer the user a choice — start the runtime, continue on the
host, or cancel — rather than degrading silently. Starting MUST run off the event loop with visible
progress, MUST invalidate the runtime probe cache, and MUST re-resolve afterwards. The choice SHALL
be configurable for users who want one answer every time.

#### Scenario: A stopped runtime at launch

- **WHEN** a pane whose sandbox backend was EXPLICITLY picked is launched while that runtime is
  installed but its service is not answering
- **THEN** the user is shown the runtime, the reason, and the command that would start it
- **AND** may start it, continue on the host, or cancel

#### Scenario: Starting from the prompt

- **WHEN** the user chooses to start the dormant runtime
- **THEN** the start command runs off the event loop with progress shown
- **AND** the backend is re-probed rather than answered from the cached "absent" result
- **AND** the command shown in the prompt is the command that runs
- **AND** if no automatic start command is available, the user is told to start it themselves
  and retry

#### Scenario: A spec batch fails while another menu is open

- **WHEN** a materialize spec batch for the active tab returns a sandbox halt or credential-consent
  error while another menu is open
- **THEN** the open menu remains in place, the status line explains the error, and the tab's
  materialize row is marked failed
- **AND** if no menu is open, the corresponding sandbox-halt or credential-consent overlay opens

#### Scenario: A dormant runtime has no start command

- **WHEN** the dormant-runtime prompt has no available automatic start action, or a defensive
  start choice arrives without argv
- **THEN** no start command runs and the status tells the user to start the runtime themselves and
  retry

#### Scenario: Concurrent runtime starts are bounded

- **WHEN** two runtime start commands are already in flight
- **THEN** another start request is refused without spawning an additional command

#### Scenario: Continuing on the host

- **WHEN** the user chooses to continue on the host
- **THEN** the pane launches labelled `host` and flagged as degraded

#### Scenario: The user has already accepted degrading

- **WHEN** a dormant runtime is found but the backend is `auto` or the worktree
  is pinned to the host
- **THEN** no prompt is raised and the launch proceeds, because that policy is a
  standing answer to the same question

### Requirement: Mise declarations activate through an explicit provider policy

For a detected mise/asdf declaration, `[toolchain.mise] inject` SHALL select
`auto`, `shims`, `env`, or `off`. Shims SHALL be available without evaluating
repository configuration; `auto` and `env` SHALL use the resolved environment
only after its current config-set identity is approved, otherwise degrading to
shims. `off` SHALL contribute no activation layer.

#### Scenario: Unapproved auto mode stays safe

- **WHEN** a repository has mise config but its current identity is unapproved
- **THEN** a launch may add mise shims but does not run or consume `mise env`

#### Scenario: Off means no layer

- **WHEN** `inject = "off"`
- **THEN** mise contributes no PATH or environment values

### Requirement: Mise trust is content-bound and owned by Thegn

Host/target `mise env` resolution and explicit `mise install` SHALL require an
approved `mise.env` gated request derived from the canonical detected config
set and `mise.lock` contents. A changed input SHALL invalidate approval and
cache use. Thegn MUST NOT invoke `mise trust`; explicit installation SHALL run
only `mise install` after revalidating the target identity and approval.

#### Scenario: An edit reopens the gate

- **WHEN** an approved `mise.toml` or `mise.lock` changes
- **THEN** environment resolution and installation are refused until the new
  content identity is approved

#### Scenario: Thegn does not widen ambient mise trust

- **WHEN** an operator approves the Thegn request and installs the toolchain
- **THEN** Thegn invokes `mise install` without invoking `mise trust`

### Requirement: Local and remote detection agree

Local detection and the remote detection probe SHALL recognize the same
bounded project configuration, `conf.d`, `MISE_ENV`, `.tool-versions`, and
language-pin surface, and SHALL expose the detected file list for identity and
diagnostics.

#### Scenario: A nested config is detected remotely

- **WHEN** a target worktree contains only `.config/mise/config.toml`
- **THEN** both local and remote detection classify it as mise-managed and
  include that relative path in the identity

#### Scenario: A comma-separated MISE_ENV selects several profiles

- **WHEN** `MISE_ENV` is `ci,staging` and the worktree contains
  `mise.ci.toml` and `mise.staging.toml`
- **THEN** both local and remote detection include both files in the identity,
  so editing either one invalidates an earlier approval

#### Scenario: Environment-specific config variants are trust-bound

- **WHEN** a selected `MISE_ENV` profile has a `.local.toml`, dotfile, or
  nested config variant supported by mise
- **THEN** local and remote detection include each readable variant in the
  identity, so editing any loaded file invalidates an earlier approval

#### Scenario: MISE_ENV selector order is part of the activation identity

- **WHEN** `mise.ci.toml` and `mise.staging.toml` define conflicting values and
  `MISE_ENV` changes from `ci,staging` to `staging,ci`
- **THEN** the activation identity and cache key change to match mise's profile
  precedence, so a cached environment from the earlier order is not reused

#### Scenario: Invalid MISE_ENV selectors cannot be evaluated

- **WHEN** a nonempty `MISE_ENV` selector contains whitespace or characters
  outside the supported profile-name grammar
- **THEN** local and remote trust checks refuse to resolve or install the mise
  environment

### Requirement: Launch activation never waits for mise

Mise detection/resolution and target probes SHALL run off the event loop and
write identity-stamped owner-only cache files. Pane launch SHALL perform no
mise child process or remote call; a cold/mismatched cache SHALL return shims
or reserved safe-base state and schedule an off-loop refresh whose completion
pulses the existing refresh/waker path.

#### Scenario: A cold remote cache cannot delay a pane

- **WHEN** a remote worktree has no cached toolchain facts
- **THEN** launch uses the safe base environment while detection is scheduled
  outside the launch/event loop

### Requirement: Mise composes below trusted user and devshell layers

Activation SHALL order PATH layers as bound bundle, repo devshell, mise, then
curated base. Mise environment variables SHALL fill unset keys only and SHALL
discard credential-like keys such as `*_TOKEN`, `*_KEY`, `*_SECRET`, and
`*_PASSWORD`.

#### Scenario: A bundle value wins

- **WHEN** a bundle and approved mise environment both set `FOO`
- **THEN** the bundle value is retained, while credential-shaped mise values
  are omitted

### Requirement: Mise diagnostics are cache-safe and explanatory

Doctor SHALL report the provider, provisioning tier, injection mode, provider
state, trust state, detected files, shims, and degradation reason using bounded
presence/cached facts. It MUST NOT execute repo-authored resolution merely to
produce diagnostics.

#### Scenario: Pending trust is visible

- **WHEN** an unapproved mise config is selected in auto mode
- **THEN** doctor reports shims/safe fallback and the pending trust reason

#### Scenario: Old missing-tool diagnostics refresh off-loop

- **WHEN** an approved local toolchain has a successful cache record from an
  older missing-tool diagnostic format
- **THEN** launch and status keep using the cached activation while refreshing
  missing-tool diagnostics outside the event loop

#### Scenario: A failed diagnostics refresh keeps the cache and retries later

- **WHEN** the missing-tool query for such a record fails or times out
- **THEN** the record keeps its cached activation and previously known
  missing-tool names, the query is not retried for that config identity for a
  bounded delay, and the next query after the delay that succeeds stamps the
  current diagnostics format

### Requirement: machine0 is an MCP-native managed-sandbox provider

thegn SHALL support machine0 (machine0.io) as a first-class
`Provider::Machine0` whose control plane is machine0's remote **MCP** endpoint
and whose data plane is ssh. An `[env.<name>.provider]` with
`provider = "machine0"` SHALL, using only MCP `tools/call` over HTTP (auth via
an `x-api-key` header — **no `machine0` CLI binary**), create a VM
(`vm_create`), poll it to RUNNING (`vm_get_by_name`), and make it reachable over
thegn's managed ssh keypair (imported via `ssh_key_create`), so the standard
provisioning pipeline runs over the ssh exec/files transport that satisfies the
provider `files` capability. Secrets MUST NOT appear on any command line (the
api key rides the `x-api-key` header; the ssh private key stays host-side).

#### Scenario: Provisioning a machine0 env yields an interactive pane over ssh

- **WHEN** a worktree resolves to a `provider = "machine0"` env with its
  `MACHINE0_API_KEY` set and is provisioned
- **THEN** a VM is created via the MCP `vm_create` tool with thegn's imported
  ssh key, the pipeline runs over ssh to the VM, and the pane attaches over ssh
  (`ExecKind::Ssh`) — with no `machine0` binary invoked

#### Scenario: The MCP client tolerates both HTTP response shapes

- **WHEN** the machine0 MCP endpoint answers a `tools/call` with either an
  `application/json` body or a one-shot `text/event-stream` frame
- **THEN** thegn decodes the JSON-RPC response from either, unwraps the tool
  result (`structuredContent` or the text content block), and surfaces an
  `isError` result or a JSON-RPC error as a failure

#### Scenario: Notifications on the SSE stream are not taken as the response

- **WHEN** a `text/event-stream` answer to a `tools/call` carries
  notifications or server requests alongside the response, in any order
- **THEN** thegn uses the event whose JSON-RPC `id` equals the request id and
  carries a `result` or `error`, and ignores the rest

#### Scenario: An expired MCP session is refreshed

- **WHEN** a stateful MCP endpoint answers HTTP 404 to a `tools/call` that
  carried an `Mcp-Session-Id`
- **THEN** thegn clears the session, re-runs the `initialize` handshake, and
  retries the call once if the tool is idempotent (never a `*_create*` verb);
  a transport failure during `initialize` leaves the handshake to be retried
  on the next call rather than spending it

#### Scenario: Destroy is idempotent

- **WHEN** a machine0 sandbox is destroyed but the VM no longer exists
- **THEN** the destroy resolves the VM by name, treats a not-found as success,
  and never leaks or errors

#### Scenario: A transport 404 is not a destroyed VM

- **WHEN** the machine0 MCP endpoint itself answers a destroy's lookup or
  `vm_destroy` with a non-success HTTP status such as 404 Not Found (an expired
  MCP session or a wrong endpoint path)
- **THEN** the destroy fails and keeps the local attestation, known_hosts pin,
  pending reservation and managed SSH custody, instead of treating the VM as
  already gone

#### Scenario: Restore retains its reservation until custody is published

- **WHEN** machine0 recreates a VM during restore but the managed SSH custody
  ledger cannot be written
- **THEN** restore fails with the pending reservation retained, and a later
  open adopts the live VM and repairs custody without issuing another
  `vm_create`

#### Scenario: A same-named VM thegn did not create is never adopted or destroyed

- **WHEN** a machine0 VM with the sandbox name is listed but this host has
  neither a pending create record nor managed SSH custody for it
- **THEN** ensure-exists, resume and destroy fail without provisioning it and
  without a `vm_destroy` call

#### Scenario: Machine0 create admission survives an ambiguous reply

- **WHEN** a machine0 create request is admitted
- **THEN** thegn durably records an intent scoped to the MCP endpoint and API
  account, with an operation generation and stable request id, before sending
  `vm_create`
- **AND** concurrent processes serialize inventory reconciliation and intent
  publication under the shared create lock
- **AND** a create reply is accepted only when its JSON-RPC id matches the id
  persisted in the intent; a missing or mismatched reply leaves the intent
  ambiguous and counted
- **AND** inventory may authorize adoption only when the scoped intent is
  valid and records a correlated successful create response for that
  generation; a same-name inventory row alone does not establish ownership
- **AND** readiness or point lookup does not release a reservation until a
  complete inventory includes the VM, while an ambiguous create remains
  reserved until a terminal create refusal or confirmed destroy/removal
- **AND** an inventory or pending-store error refuses ordinary create rather
  than treating unknown state as zero
- **AND** corrupt, legacy unscoped, and otherwise unrecognized pending files
  remain counted while ownership is unknown; legacy files require explicit
  reconciliation because scoped retirement cannot remove them

### Requirement: machine0 provisions NixOS VMs from a Nix flake

thegn SHALL support NixOS on machine0: an env MAY set
`template = "nixos-25-11-loaded"` (or any machine0 NixOS image) and a
`provision_flake` ref. After the VM is RUNNING and reachable, thegn SHALL apply
the flake with `nixos-rebuild switch --flake <ref>` over ssh (there is no
provider tool for provisioning). A local flake SHALL use an absolute path, be
resolved to its canonical root, and be uploaded to the VM before rebuilding.
Remote refs SHALL use a supported `github:`, `gitlab:`, or `sourcehut:` source
with a 40- or 64-digit hexadecimal revision; mutable branches, tags, and
unrecognized ref forms SHALL be rejected before deployment. An explicit empty
or whitespace-only output attribute after `#` SHALL be rejected on both local
and remote refs. A failed apply
SHALL fail create loudly and leave the VM for debugging. A cached host-side
provisioning attestation SHALL match the vendor VM ID, canonical MCP provider
authority, controller ID, and immutable flake identity before provisioning is
skipped. Older attestation records without all of these identities SHALL be
treated as unattested and SHALL NOT authorize skipping provisioning. Legacy
markers and fixed upload trees SHALL be treated only as untrusted hints. If a
prior deployment may still be active or its outcome is unknown, thegn SHALL
reconcile that operation before starting another deployment or allowing
attach/resume; it MUST NOT assume a fresh apply is safe merely because the
legacy record is absent or invalid.

#### Scenario: A NixOS env applies its flake on create

- **WHEN** a `provider = "machine0"` env with a NixOS `template` and a
  `provision_flake` is provisioned
- **THEN** after the VM reaches RUNNING, thegn runs `nixos-rebuild switch
--flake <ref>` over ssh and only returns the sandbox handle once the apply
  succeeds

#### Scenario: A NixOS env without a provision flake skips the rebuild

- **WHEN** `provision_flake` is empty or whitespace-only
- **THEN** create performs no `nixos-rebuild` step and returns the running VM

#### Scenario: Mutable or ambiguous flake refs are refused

- **WHEN** a machine0 `provision_flake` uses a relative local path, an unpinned
  remote branch or tag, an unsupported remote URL, or an explicit empty or
  whitespace-only output attribute after `#` on a local or remote ref
- **THEN** provisioning fails before upload or `nixos-rebuild`

### Requirement: machine0 supports snapshots and scale-to-zero

thegn SHALL expose machine0's image snapshots as provider checkpoints
(`caps().checkpoints`): `checkpoint` creates an image (`image_create`),
`list_checkpoints` lists images (`image_list`), and `restore` recreates the VM
from a saved image (`vm_destroy` + `vm_create --image` — machine0 has no
in-place restore). thegn SHALL treat machine0 as **scale-to-zero**: an idle
sandbox is suspended (`vm_suspend`, billed only for storage), not destroyed, and
resumed (`vm_start`) on claim, with `provider_scale_to_zero("machine0")` as the
single source of truth. machine0 is NOT a commodity-VPS kind and NOT a
WSS-native exec provider.

#### Scenario: A checkpoint snapshots the VM and restore recreates it

- **WHEN** `thegn env snapshot` runs against a machine0 sandbox and `env
restore <image>` is later invoked
- **THEN** checkpoint creation first ensures the VM is STOPPED before
  `image_create`, and restore destroys the VM and recreates it from the saved
  image under the same sandbox name, recording the recreated VM's managed SSH
  key custody again before retiring its pending reservation

#### Scenario: Checkpoint refuses when a VM cannot be stopped without its id

- **WHEN** checkpoint creation needs to stop a machine0 VM but `vm_get_by_name`
  has no VM id, including when its id disappears while the VM settles
- **THEN** thegn refuses the checkpoint and does not call `image_create`

#### Scenario: An idle machine0 sandbox suspends instead of being destroyed

- **WHEN** a machine0 sandbox is idle past the warm-pool TTL
- **THEN** it is suspended (`vm_suspend`) and resumed (`vm_start`) on next
  claim, because `provider_scale_to_zero` classifies machine0 as scale-to-zero

### Requirement: machine0 panes and chrome reads reach the VM over ssh

thegn SHALL route a machine0 env's interactive pane AND its chrome git/fs
control reads to the VM through a `machine0-ssh` self-bridge (the role `vps-ssh`
plays for VPS), so `control_command_template` yields a non-empty prefix and the
persisted `GitLoc::Provider` resolves into the VM rather than the host. Provider
kind matching SHALL be case-insensitive, so a spelling such as `MACHINE0`
selects the same `machine0-ssh` prefix. The
bridge SHALL resolve the VM address + ssh user via the provider (`vm_get`),
waking a suspended VM only for an interactive attach (resume-on-open) and never
for a control read (which serves cached state when the VM is parked).
The bridge SHALL reject invalid VM names before reading or changing bridge
state. A failed provider resolve SHALL invalidate an older cached endpoint and
back off subsequent control reads for the negative-cache TTL; a later successful
provider resolve SHALL take precedence over an older in-flight failure.
The bridge SHALL refuse a provider or cached endpoint whose address is not an
IP address or DNS name, or whose ssh user is not a plain login name, before it
reaches the ssh/mosh argv or the endpoint cache.

#### Scenario: Opening a machine0 worktree attaches a shell on the VM

- **WHEN** a worktree bound to a `provider = "machine0"` env opens its pane
- **THEN** `thegn machine0-ssh <id>` resolves the VM's IP + ssh user and execs an
  interactive shell ON THE VM (waking it first if it was parked), not on the host

#### Scenario: An uppercase provider spelling selects the machine0 bridge

- **WHEN** an env sets `provider = "MACHINE0"` with no custom exec command
- **THEN** `control_command_template` returns the `machine0-ssh` bridge prefix

#### Scenario: An idle machine0 VM is explicitly parked

- **WHEN** the warm/idle reconcile decides to suspend an idle machine0 worktree
- **THEN** thegn calls `Provider::suspend` (`vm_suspend`) — because machine0 does
  not self-suspend (`provider_self_suspends` is false) — before dropping the
  bridge, and reopening the worktree resumes it via the pane bridge

#### Scenario: Invalid names and failed control resolves are contained

- **WHEN** `machine0-ssh` receives a name that is invalid for the provider
- **THEN** it refuses before touching cache files
- **WHEN** a provider lookup fails after an earlier endpoint was cached
- **THEN** the endpoint is retired and control reads report the backoff; a newer
  successful lookup remains cached if an older lookup later fails
- **WHEN** the provider (or the endpoint cache) returns an ssh user or address
  that is not plain login-name or host text, such as `-oProxyCommand=…`
- **THEN** the bridge refuses it without echoing it, never caches it, and never
  passes it to ssh or mosh

### Requirement: machine0 interactive panes default to mosh with ssh fallback

thegn SHALL default the machine0 (and provider-over-ssh) interactive pane
transport to **mosh** (`[env.<name>.provider] transport`, default `mosh`),
emitting `mosh --ssh="<ssh opts>" <user>@<ip>` when a local mosh client and the
VM's `mosh-server` are both present, and falling back to plain ssh otherwise.
The control plane MUST remain ssh (mosh cannot pipe non-interactive commands).

#### Scenario: A pane uses mosh when available, ssh otherwise

- **WHEN** a machine0 pane opens with the default `transport = "mosh"`
- **THEN** it attaches over mosh if the VM has `mosh-server` (and the host has
  `mosh`), otherwise it transparently falls back to ssh — never failing the pane

#### Scenario: A non-zero mosh session exit does not replay its command

- **WHEN** the mosh client starts and later exits non-zero, including after a
  startup or UDP diagnostic
- **THEN** the bridge preserves mosh's failure without running the command again
  over ssh or marking mosh unavailable for the VM, because client output cannot
  prove that the remote command never started

#### Scenario: The mosh client cannot be spawned

- **WHEN** the local system cannot spawn the mosh client process
- **THEN** the bridge may mark mosh unavailable for the VM and retry the command
  over ssh because no mosh client could have sent it

### Requirement: SSH-placement mosh panes fall back to ssh when mosh cannot start

thegn SHALL wrap an ssh-placement interactive pane whose transport is mosh in a
local fallback that captures mosh's stderr. When mosh exits non-zero and its
output shows the remote `mosh-server` is missing (`mosh-server: command not
found` and the other shells' wordings) or that no server startup message
arrived, the pane SHALL replay that diagnostic, print one notice line (for a
missing server: how to install mosh, or set `transport = "ssh"`), and continue
as the plain-ssh pane for the same remote command. Any other mosh failure SHALL
keep mosh's exit status. A pane's last-error status SHALL skip sshd login
banners and thegn's fallback notice, showing the last real diagnostic line.

#### Scenario: A host without mosh-server still gets a shell

- **WHEN** a pane opens with `transport = "mosh"` on a host lacking
  `mosh-server`
- **THEN** the pane shows mosh's diagnostic and a one-line install notice, then
  runs the same remote shell over `ssh -t` instead of crash-looping

#### Scenario: Last error skips the login banner

- **WHEN** a remote pane keeps crashing and its output ends with `Last login:`
- **THEN** the status names the last diagnostic line before the banner

### Requirement: Tailnet host discovery is a provider seam

thegn SHALL discover remote-host candidates from the user's mesh VPN through a
`host_discovery` provider seam (object-safe trait, config `kind`
implemented-or-`reserved`, errors classified per `thegn_core::seam`), whose
first implemented kind is `tailnet`: enumerate peer devices from the **local**
tailscale client (`tailscale status --json`), yielding for each candidate its
MagicDNS name, OS, online state, tags, stable node id, and whether Tailscale
SSH is advertised. Parsing MUST be pure `thegn-core` logic (unit-tested);
the subprocess is the I/O seam. Discovery MUST run only on explicit user
action through `thegn host discover` in this cut, outside the compositor —
never as a background scan or polling timer. Candidates MUST NOT be persisted;
the tailnet is the source of truth. A headscale control plane SHALL be served
by the same seam and kind (the local client is control-plane-agnostic);
control-plane differences are reported by the probe, never assumed. A future
TUI picker is additive follow-up scope and is not required here.

#### Scenario: Discovering candidates from a logged-in tailnet

- **WHEN** the user runs `thegn host discover` on a machine whose tailscale
  client is logged in (to Tailscale or a headscale `login_server`)
- **THEN** thegn lists the tailnet's peer devices as host candidates with
  name, OS, online state, tags, and SSH advertisement — prompting for no
  credential and writing nothing to config or the DB

#### Scenario: Missing client degrades cleanly

- **WHEN** `tailscale` is not on PATH (or tailscaled is not running)
- **THEN** discovery fails with a classified error naming what is missing
  (`NotInstalled` / `Transient`), with no panic and no partial candidate list

#### Scenario: Discovery respects its deadline when a helper holds output open

- **WHEN** the local discovery client exits or times out while a descendant
  keeps its output pipe open
- **THEN** discovery returns within the configured client deadline and stops
  retaining output after that deadline

### Requirement: Discovered hosts connect credential-free over Tailscale SSH

Promoting a tailnet candidate SHALL be an explicit user action that produces a
`[host.<name>]`-shaped entry with `reach = "ssh"` and an `SshTarget` of the
MagicDNS FQDN on port 22 carrying **no identity file, password, token, or any
stored secret**: when the target runs Tailscale SSH, authentication and
authorization are delegated to tailscaled and the tailnet's ACLs; a target
running plain sshd over the tailnet rides the identical target through the
user's own ssh agent/config. Promotion MUST write global config only (repo
overlays cannot define hosts), MUST leave `install_runtime` consent at its
default (`ask`), and connect MUST honor ssh host-key verification (never
disabling strict checking). An ACL or sshd refusal SHALL surface as a
classified `Auth` error with no credential prompt and no retry storm.

#### Scenario: Promote and connect without stored credentials

- **WHEN** the user promotes candidate `nuc.tail1234.ts.net` and opens a
  worktree pane on it
- **THEN** the pane's connect argv references the MagicDNS name with no `-i`,
  no password, and no thegn-minted key, and the session succeeds iff the
  tailnet ACLs (or the host's sshd) allow it

#### Scenario: ACL denial is surfaced, not retried

- **WHEN** the tailnet ACLs deny ssh from this device to the promoted host
- **THEN** the failure surfaces as an auth-classified error naming the host,
  and thegn neither prompts for a credential nor loops reconnecting

### Requirement: The tailnet seam probes in thegn doctor

`thegn doctor` SHALL print a `host_discovery`/`tailnet` probe conforming to
the provider-seams probe shape: `Ready` (client present, daemon up, logged in
— notes carry the tailnet/control URL and peer count), `Degraded` (reachable
but nothing advertises Tailscale SSH — plain-sshd fallback named), or
`Unavailable` (binary missing / logged out, with the reason). The probe MUST
report the control URL verbatim (surfacing headscale deployments) and MUST
report Tailscale-SSH availability from peer advertisement, marking it unknown
when the client version does not expose it.

#### Scenario: Doctor on a headscale-backed client

- **WHEN** `thegn doctor` runs where the tailscale client is logged into a
  headscale `login_server`
- **THEN** the `host_discovery`/`tailnet` row is `Ready` with the headscale
  control URL and peer count in its notes — same seam, same kind, no separate
  headscale backend

### Requirement: Host discovery is a capability-catalog row

The discovery verb SHALL exist as one `thegn_core::capability::CATALOG` row
(`host.discover`, read scope) projected to its surfaces (CLI at minimum),
gated by `required_scope(verb)` — never a second policy table — and its list
output SHALL support `--json`.

#### Scenario: The verb is catalog-routed

- **WHEN** the capability catalog is enumerated (`thegn api list`)
- **THEN** `host.discover` appears with its surfaces and required scope, and
  the CLI verb resolves through the same catalog row

### Requirement: Optional compiler caching cannot make a sandboxed build fail

Sandbox composition SHALL resolve one effective compiler-cache policy from an
explicit `[sandbox]` setting: `off` (the default) or fail-soft `auto`.
Inherited dev-shell and `[disk]` cache values MAY provide wrapper/transport
inputs but SHALL NOT enable sandbox cache use. Off SHALL remove inherited
sccache or kache wrapper and endpoint environment, including kache runtime,
cache configuration and remote-cache credentials, the alternate
`KACHE_HOST_CONFIG` selector, and explicit kache credential values from the
resolved sandbox environment; it SHALL add no cache-specific grant.
Auto SHALL verify the wrapper and transport through the effective containment;
when that probe is unreachable or unwritable, launch SHALL remove the wrapper,
compile directly, and expose a degradation diagnostic rather than fail solely
because the optional cache is absent. The fail-soft wrapper a sandbox executes
SHALL be private to that launch identity and bound read-only; its host source
SHALL not be inside any writable sandbox mount. Only its own fallback log
directory SHALL be writable. If effective file access or a conflicting mount
prevents that protection, auto mode SHALL use direct rustc. Private cache
sources SHALL stay distinct for distinct worktree identities, sandbox names and
destinations, even when their display or sanitized names match.

#### Scenario: One sandbox cannot replace another's compiler wrapper

- **WHEN** two sandboxes launch with compiler cache auto and one renames a file over its wrapper path
- **THEN** the attempt fails on the read-only bind, and the other sandbox runs only the host-written wrapper from its own private directory

#### Scenario: Unrestricted access cannot protect the wrapper source

- **WHEN** compiler cache auto is requested with unrestricted file access or a writable mount covering the wrapper source
- **THEN** the launch uses direct rustc without applying the compiler wrapper

#### Scenario: The dev shell injects a disabled wrapper

- **WHEN** the inherited environment contains `RUSTC_WRAPPER=sccache` and effective cache policy is off
- **THEN** the sandboxed process receives neither that wrapper nor cache-specific transport grants

#### Scenario: The configured cache is unreachable

- **WHEN** cache policy is auto/on but the contained wrapper cannot reach its transport
- **THEN** the build runs uncached and doctor/status records the fallback reason

#### Scenario: Host reachability does not prove sandbox reachability

- **WHEN** sccache and its endpoint are usable on the host but not through the effective sandbox grants
- **THEN** auto mode falls back to direct rustc and reports the contained failure separately from the successful host check

#### Scenario: The configured sccache is reachable

- **WHEN** auto mode's contained probe can execute the wrapper and write through its narrowly granted transport/data path
- **THEN** the sandboxed build uses sccache and a repeated smoke build can observe a cache hit

#### Scenario: Kache is not admitted by auto

- **WHEN** an inherited wrapper is `kache` and the implementation cannot prove its private store, runtime socket, and transport fallback
- **THEN** doctor reports kache as unsupported and the sandbox uses direct rustc without forwarding kache state or remote-cache credentials

### Requirement: Doctor explains sandbox build-cache authority

Doctor SHALL report the winning configuration layer, effective mode, wrapper
path, host availability, cache data path, transport endpoint, sandbox grants,
contained reachability/writeability, and whether direct-compiler fallback will
occur without running a full build. An unsupported backend SHALL be reported as
not proven, never as reachable based only on host state. The runtime-fallback
line is read from a sandbox-writable log, so doctor SHALL report it as at most
160 printable ASCII characters, may trim surrounding whitespace, omits a line
that is empty after trimming, and never passes its control characters to the
terminal.

#### Scenario: A sandbox writes terminal escapes into its fallback log

- **WHEN** the newest fallback log line contains escape sequences or other non-printable characters
- **THEN** doctor shows a line of at most 160 printable ASCII characters, trimming surrounding whitespace and omitting a line that is empty after trimming, and the terminal receives no control sequence from it

#### Scenario: Conflicting dev-shell and user settings exist

- **WHEN** inherited wrapper environment conflicts with explicit user config
- **THEN** doctor names both sources and the explicit modeled configuration wins

#### Scenario: The platform cannot run a contained cache probe

- **WHEN** the resolved backend does not support the compiler-cache reachability probe
- **THEN** doctor reports sandbox cache use as not proven and does not convert host availability into a pass

### Requirement: Shared Cargo target paths match their sandbox lane mounts

When `[disk].shared_target_dir` is configured, the worktree's
`CARGO_TARGET_DIR` SHALL name its own `worktree-*` lane beneath the configured
root. Relative paths SHALL resolve from the checkout using filesystem path
semantics, including symlinks followed by `..`. Under a read-only `$HOME`, the
sandbox SHALL mount that same resolved lane read-write, never the broader
configured root; a lane inside the checkout is already writable through the
checkout mount, and an overlapping lane SHALL not be mounted over the checkout.

#### Scenario: Relative shared target follows a symlink before parent components

- **WHEN** `shared_target_dir` is `link/../../shared-target` and `link` points
  from the checkout to `$HOME/cache/a/b`
- **THEN** `CARGO_TARGET_DIR` and the writable sandbox mount destination both
  use the per-worktree lane under `$HOME/cache/shared-target`

#### Scenario: Shared target lane does not cover the checkout

- **WHEN** the checkout is `$HOME/src/repo` and `shared_target_dir` is `..`
- **THEN** the sandbox mounts only the per-worktree lane under `$HOME/src`,
  leaving the checkout mount visible

### Requirement: Named-volume sources are admitted before execution

Thegn SHALL validate every nonempty `SandboxSpec.volumes` source as a named
volume before constructing an OCI entry argv, creating a container, attaching
a VPN, or executing a host-side launch fallback. The source SHALL be at least
two bytes, begin with an ASCII alphanumeric byte, and contain only ASCII
letters, digits, `_`, `-`, or `.`. Invalid input SHALL produce a terminal,
fallible refusal with bounded redacted metadata.

#### Scenario: Path-like source is refused

- **WHEN** a composed sandbox has `/tmp/state`, `C:\\state`, `~/state`, or
  option syntax as a named-volume source
- **THEN** launch returns a typed refusal before argv, OCI ensure, VPN, or host
  fallback effects, and the message does not echo the source

#### Scenario: Valid name remains usable

- **WHEN** a named-volume source is `cache_01`, `ok-volume`, or `v1.cache`
- **THEN** existing sandbox argv and ensure behavior are preserved

#### Scenario: Final overlays are checked

- **WHEN** Ready-host and remote finalization add or rewrite the volume list
- **THEN** admission checks the final spec before VPN attachment or ensure

#### Scenario: Disabled or absent sandbox remains unchanged

- **WHEN** sandbox configuration is disabled or has no named volumes
- **THEN** the existing host/None path and ordinary launch behavior continue

### Requirement: Bind mounts are verified from inside the container

thegn SHALL confirm that a worktree bind actually delivered files before treating
a sandbox as usable, and MUST NOT infer success from the runtime echoing back the
mount arguments it was given. When a bind is refused at create, the runtime's own
diagnosis MUST reach the user; when a bind silently yields an empty directory,
thegn MUST detect it from inside the container, remove the container so a widened
share can take effect, and fail the backend so the chain falls through.

A verification MUST only assert a path thegn has just observed on the host, so a
sandbox that cannot be proven broken behaves exactly as it did without the check.

#### Scenario: A runtime that refuses an unshared bind explains why

- **WHEN** a container create fails because the runtime cannot resolve a bind
  source (on macOS, a worktree outside the VM's shared directories)
- **THEN** the failure names the missing path and the runtime-specific remedy,
  and no further create is attempted with the same mount set

#### Scenario: A runtime that silently mounts an empty directory is caught

- **WHEN** a container starts but the worktree bind produced an empty directory
- **THEN** the launch fails rather than opening a pane on an empty worktree, the
  container is removed, and the message names the missing path and the remedy

#### Scenario: An unprovable spec is left alone

- **WHEN** nothing was mounted, the placement is not local, or the host does not
  have the path that would be asserted
- **THEN** no assertion is made and the preflight probe behaves exactly as it
  does without mount verification

#### Scenario: The remedy names the share that actually failed

- **WHEN** the missing path is on a different volume than the worktree
- **THEN** the remedy names the missing path's share root, not the worktree's

### Requirement: Isolation floors apply to the final execution outcome

Every successful launch preparation SHALL compare the actual final isolation
class with the demanded floor. Host fallback and remote bare execution MUST NOT
bypass fail-closed admission, including after a stronger runtime fails setup.

#### Scenario: No runtime satisfies the launch

- **WHEN** all candidates are unavailable or fail setup and the final host class misses a fail-closed floor
- **THEN** preparation fails before a workload can spawn

#### Scenario: The floor permits degradation

- **WHEN** the final host or remote bare class misses a floor whose policy is degrade
- **THEN** preparation returns the actual class with a floor-specific warning

#### Scenario: A stronger runtime passes ensure but fails exec preflight

- **WHEN** automatic preparation resolves a candidate that meets the configured floor, verifies its runtime state, and then its exec preflight fails
- **THEN** the final host fallback is checked against the floor again, refusing on fail, reporting the missed floor on degrade, and permitting an explicitly disabled floor
- **AND** an explicitly selected runtime retains its preflight error instead of silently falling through to the host

### Requirement: Backend availability diagnostics state observed evidence

Runtime diagnostics SHALL distinguish executable presence from successful
availability probing. Failed probes MUST NOT be described as proof that a
service is stopped or that a local executable exists on a remote host.

#### Scenario: An installed runtime fails its probe

- **WHEN** the executable exists locally but the availability probe fails
- **THEN** the warning reports unavailability and directs diagnosis of runtime health and access

### Requirement: A backend whose runtime was never verified says so

thegn SHALL distinguish backends whose commands have been checked against the
real runtime from those that have not, and MUST report the difference wherever a
backend's availability is shown. A backend with no liveness check is reached by a
PATH probe alone, so its `ready` state means only that a binary exists — thegn
MUST NOT let that stand as a claim the sandbox will work.

An unverified backend SHALL remain selectable when a user names it explicitly,
and MUST NOT appear in the default backend chain. thegn MUST NOT guess a
runtime's verbs in order to clear the mark.

#### Scenario: Doctor marks an unverified backend

- **WHEN** `thegn doctor` reports a backend that has no liveness check and whose
  verbs were never tested against the real runtime
- **THEN** the row carries a caveat saying `ready` means the binary is on PATH
  rather than that panes will work, in addition to any state remedy

#### Scenario: The caveat does not displace the remedy

- **WHEN** an unverified backend is also not installed or not running
- **THEN** both the remedy for that state and the verification caveat are shown

#### Scenario: An unrunnable backend is not also called unverified

- **WHEN** an unverified backend cannot run on this OS at all
- **THEN** only its unsupported state is reported, because that decides the row
  regardless of verification

#### Scenario: Launching under one warns

- **WHEN** a worktree pane launches under an unverified backend
- **THEN** thegn warns that it was selected on PATH presence alone, and the
  launch proceeds

#### Scenario: A verified backend is unaffected

- **WHEN** a backend whose runtime has been verified is reported
- **THEN** no verification caveat appears and no warning is emitted

### Requirement: SSH worktree sync failures retain transport outcomes

Remote OCI worktree synchronization SHALL preserve SSH transport failure
classification through the streaming boundary. Unreachable hosts, rejected
authentication, deadlines, and interrupted transfers SHALL produce distinct
redacted outcomes with retryability derived from the shared transport
classifier. An unreachable host SHALL be surfaced through the environment
warning path as degraded, and the SSH status cache used by `env status` SHALL
record the environment as unreachable until its normal refresh interval expires.

#### Scenario: SSH transfer is unreachable

- **WHEN** the SSH host cannot be reached during a worktree transfer
- **THEN** the warning identifies the environment as degraded and says whether
  the failure is retryable, and `env status` reports the SSH environment as
  unreachable

#### Scenario: SSH authentication is rejected

- **WHEN** SSH rejects authentication during a worktree transfer
- **THEN** the warning reports authentication rejection as a non-retryable
  failure without exposing raw SSH stderr

### Requirement: SSH staging attempts have an isolated durable journal record

Each SSH worktree staging attempt SHALL be persisted as a versioned transfer
record with its owning worktree, remote authority and destination, staging
identity, and typed retry classification. SSH staging records SHALL use a
separate journal identity from provider pull-back records, and reading an
existing provider record SHALL remain compatible with its original format.
Interrupted attempts SHALL retain their staging identity and retryable class;
authentication failures SHALL retain their staging identity and fatal class.

#### Scenario: Interrupted SSH staging resumes the owned identity

- **WHEN** an SSH staging transfer is interrupted
- **THEN** its durable record contains the same staging identity used by the
  remote marker, identifies the owning SSH target, and remains retryable after
  reload without changing provider progress

#### Scenario: Authentication failure remains fatal after reload

- **WHEN** SSH rejects authentication during staging
- **THEN** the durable SSH record retains the owning target and staging
  identity with a fatal retry class, while any provider journal row remains
  readable and unchanged

### Requirement: Host-sourced secrets never ride a command line

thegn SHALL treat an env pair whose value equals the launcher's own environment
as a host-sourced secret and MUST NOT place its value in any argv, local or
remote. Delivery SHALL use the strongest carrier the placement has: inherited
stdin for Unix local OCI and stdin-capable remote OCI placements (ssh and
Kubernetes), a 0600 `EnvironmentFile` for systemd and platforms without that
OCI carrier, and no delivery at all for a placement that has neither. Omission
MUST be reported with the secret keys only; a value MUST NOT appear in a warning,
error or log line,
including runtime stderr.

Before any stdin-delivered env payload is written, thegn SHALL validate every
record as `NAME=value\n` with a shell identifier name and no CR/LF in the value,
and SHALL refuse the launch when the payload exceeds 128 variables or 64 KiB.
The refusal SHALL name no secret value. Captured stderr from the stdin
carrier SHALL remain bounded and SHALL redact every delivered value. Synthetic
pairs whose values are absent from the host environment (for example
`THEGN_SANDBOX`) are not secrets and MAY stay inline.

A private env-file SHALL NOT carry a value containing CR or LF, or a name that
is empty, starts with `#` or `;`, or contains whitespace, a control character
or `=`: such a secret SHALL be omitted with the keys-only warning rather than
split into or forge a record. The systemd `EnvironmentFile` SHALL write every
value double-quoted with `\`, `"`, `$` and backtick backslash-escaped, so
systemd's parser reads each value back byte-for-byte (no quote stripping,
escape processing or whitespace trimming). Both its `EnvironmentFile=` path
and its `ExecStopPost=` cleanup path SHALL be encoded as systemd unit values
(unquoted when plain, otherwise double-quoted with backslash and quote
escapes).

The Linux systemd secret-exec helper SHALL read its payload from the explicitly
assigned descriptor, with a limit of 128 variables and 64 KiB. It SHALL refuse
missing descriptors, malformed records, and oversized payloads before starting
the target command. Secret values SHALL NOT appear in the helper arguments or
diagnostics. The helper SHALL close the descriptor before replacing itself
with the target command, preserving the command's standard input, output, and
error streams.

The producer SHALL pass the payload on an open file descriptor above 2, with
EOF marking completion. The payload SHALL be UTF-8 `NAME=value\n` records, one
per variable, with unique shell-identifier names and a final LF. The producer
SHALL keep the payload descriptor separate from the command's standard input,
output, and error descriptors.

#### Scenario: Systemd env-file preserves a quoted, backslashed secret

- **WHEN** a local systemd pane inherits a host secret `TOKEN='ab\cd'`
- **THEN** the env-file holds `TOKEN="'ab\\cd'"` and the pane sees `'ab\cd'`

#### Scenario: Systemd secret helper refuses invalid descriptor payloads

- **WHEN** the Linux systemd secret-exec helper receives a missing descriptor,
  a malformed payload, or a payload larger than its bound
- **THEN** it exits before the target command runs and emits no secret value in
  its diagnostics

#### Scenario: Systemd secret helper closes its descriptor before exec

- **WHEN** the Linux systemd secret-exec helper accepts a valid secret payload
- **THEN** the target command receives the validated values in its environment,
  inherits standard input, output, and error, and cannot access the secret
  descriptor

#### Scenario: Multi-line secret is omitted, not split

- **WHEN** a host-sourced secret value contains a newline (a PEM block) and
  the launch uses a private on-disk env-file
- **THEN** its key is omitted with a keys-only warning and no line of the
  value becomes an env-file record

#### Scenario: Local launch keeps a passthrough token off argv

- **WHEN** a local OCI or systemd pane inherits a host token through env passthrough
- **THEN** the value does not appear in the launch argv; Unix OCI delivers it
  through stdin as `/dev/stdin`, while systemd and platforms without that carrier
  use a private env-file

#### Scenario: Remote stdin carrier is used when available

- **WHEN** an ssh or Kubernetes OCI container is created with a host-sourced secret
- **THEN** the env-file body is written to the control process's stdin and the
  create argv names only `/dev/stdin`

#### Scenario: A placement without a confidential carrier omits the secret

- **WHEN** a provider placement, or a remote bwrap or systemd placement, receives
  a host-sourced secret
- **THEN** the value is omitted from the launch, argv contains no secret value,
  and the warning names the omitted key but not its value

#### Scenario: A malformed payload is refused without echoing it

- **WHEN** a stdin-delivered env payload contains an invalid name, a CR/LF in a
  value, too many variables, or too many bytes
- **THEN** the launch is refused with an error that names no secret value

#### Scenario: A pane launch plan owns its secret input through spawn completion

- **WHEN** a pane launch plan is dropped before spawning, a pane backend fails
  before starting the child, or a spawned child exits
- **THEN** the launch-scoped secret input is removed; a local or daemon PTY
  backend owns it after accepting the spawn and releases it after child reap,
  independently of the client relay's lifetime
- **AND** a request that is refused before backend acceptance leaves cleanup
  with the caller
- **AND** secret values stay out of argv and diagnostics

### Requirement: Interactive env up opens before background setup finishes

`thegn env up` on a provider env run from a terminal SHALL return once a shell can open and SHALL finish the deferred steps (agent install, agent logins, history sync, snapshot) in a detached `env up --wait`, whose failure is recorded in the deferred journal and shown by `env show`. `--wait` and any non-terminal run SHALL wait for every step; `--shell-ready` SHALL return without starting the background run. `env down` SHALL leave the deferred journal unchanged when provider-construction preflight fails before teardown begins.

#### Scenario: Teardown preflight preserves deferred setup

- **WHEN** `thegn env down` cannot construct the configured provider before
  starting teardown
- **THEN** it reports the preflight error and preserves the deferred journal
  unchanged so deferred setup can still resume

#### Scenario: Bare env up in a terminal

- **WHEN** a user runs `thegn env up` with a terminal attached
- **THEN** the command returns after the foreground steps and a log path for the background run is printed

#### Scenario: Script run

- **WHEN** `thegn env up` runs without a terminal or with `--wait`
- **THEN** it returns only after every step finished

### Requirement: An unreadable provision marker is not proof of a bare sandbox

When a listed provider sandbox's provision marker cannot be read, thegn SHALL
treat the sandbox as unprovisioned if the provider reports that the marker does
not exist, whatever this host recorded. For any other read error thegn SHALL
log the error and use the local provisioned marker: provisioned when it is set,
unprovisioned otherwise. A provider whose file read cannot distinguish a
missing file from another failure SHALL be treated as unprovisioned on any
failed read.

#### Scenario: A healthy sprite's marker read times out

- **WHEN** the marker read of an existing sprite times out and this host holds
  its local provisioned marker
- **THEN** the sprite counts as provisioned and no provisioning screen starts

#### Scenario: A sprite was recreated bare

- **WHEN** the provider reports that the marker file does not exist while this
  host still holds a local provisioned marker
- **THEN** the sprite counts as unprovisioned

### Requirement: Eager provisioning failures release the tab splash owner

When eager worktree provisioning fails, thegn SHALL keep a visible failure on
the tab's splash and make every unfinished step terminal. The failed splash
MUST NOT continue to own the tab, so shell output can retire it and a focused
retry can seed a fresh provisioning splash. Error details shown in the splash
SHALL be sanitized and bounded before publication. Materialize phase failures
and final spec-resolution failures SHALL apply the same display sanitization
and length bound.

#### Scenario: Host connection fails before queued setup steps run

- **WHEN** eager host provisioning fails while runtime, image, or volume steps
  remain pending
- **THEN** the failure remains visible, skipped steps are marked failed, the
  splash no longer owns the tab, and a focused retry can seed new progress

#### Scenario: Hostile phase and spec errors reach the loading splash

- **WHEN** a materialize phase or final spec failure contains control,
  formatting, newline, or very long input
- **THEN** the splash receives a single-line sanitized detail bounded in length

### Requirement: Warm-pool refill hints are safe to paste in the user's shell

When a short-lived process cannot refill a claimed warm-pool spare, its hint
SHALL display the worktree as one bounded terminal-safe line and SHALL give a
path-free `thegn env pool-fill` command to run from that worktree. The hint
MUST NOT interpolate a worktree path into a shell command.

#### Scenario: Worktree names contain shell or terminal syntax

- **WHEN** a worktree path contains quotes, shell metacharacters, line breaks,
  control characters, or terminal formatting characters
- **THEN** the hint displays a bounded sanitized path and retains a path-free
  pool-fill command

### Requirement: Warm-pool claims publish only after setup succeeds

Before publishing a claimed warm-pool spare to a worktree, thegn SHALL require
the requested branch checkout and local parity transfer to succeed. A failed or
nonzero checkout, or a failed parity transfer, SHALL quarantine the spare and
leave the worktree unbound so the caller can provision a fresh sandbox.
Persisted spare names SHALL be validated as DNS-safe provider names up to 63
bytes before claim publication or use as a provider target. Existing names that
meet that rule SHALL remain usable even when they exceed the 50-byte limit used
for newly derived provider IDs. Invalid persisted names SHALL be quarantined or
refused, and unreadable bindings SHALL fail closed without falling back to a
derived name. Newly minted spare names SHALL fit the same 63-byte rule.

#### Scenario: Branch checkout fails during claim

- **WHEN** the provider cannot check out the worktree branch in a claimed spare
- **THEN** the spare is quarantined, the claim is not published, and the caller
  falls back to fresh provisioning

#### Scenario: Sprites exec returns 404 during checkout or parity claim step

- **WHEN** a claimed Sprite's exec WebSocket returns HTTP 404 during branch
  checkout or local parity staging/replay
- **THEN** thegn checks whether the Sprite remains in provider inventory,
  records whether it is missing or its exec route was rejected, and exposes
  that diagnosis in `thegn doctor`; an unavailable inventory check is recorded
  as inconclusive; the claim remains unpublished and the spare is quarantined

#### Scenario: Local parity fails during claim

- **WHEN** local parity cannot be applied to a claimed spare
- **THEN** the spare is quarantined, the claim is not published, and the caller
  falls back to fresh provisioning

### Requirement: Provider panes enter the resolved provider workdir

A managed provider pane SHALL change into the resolved env's explicit provider
`workdir` before shell setup runs. When no explicit workdir is configured, it
SHALL use the cached sandbox home workspace or the remote home fallback.

#### Scenario: Explicit provider workdir differs from the cached home

- **WHEN** the selected provider env configures `/srv/code` and the sandbox home
  cache resolves to `/root`
- **THEN** the pane changes into `/srv/code` before running shell setup

### Requirement: Deferred attach refusals provide safe retry guidance

A refusal while an agent's provider setup is pending SHALL sanitize displayed
choice, worktree and setup-step text. It SHALL provide a shell-quoted retry
command when the worktree path can be shown intact within the display cap; for
lossy paths, it SHALL direct the user to run `thegn env up` from the worktree.

#### Scenario: Retry path contains shell metacharacters

- **WHEN** the pending worktree path contains a semicolon but is otherwise
  displayable intact
- **THEN** the retry command quotes the original path as one shell argument

#### Scenario: Retry path cannot be displayed intact

- **WHEN** the worktree path contains control bytes or exceeds the display cap
- **THEN** the refusal directs the user to run `thegn env up` from the worktree

### Requirement: Workspace env selection preserves an explicitly configured local main env

Environment selection precedence SHALL be worktree > workspace > repo `.thegn.toml` > configured default. When `sandbox.main_env` names a local env and the main checkout has no worktree env selection, `thegn env set <remote> --workspace` SHALL record `main_env` for the main checkout while linked worktrees inherit the workspace env. The command SHALL report the count of registered existing worktrees without their own env selection and require confirmation when that count is nonzero; `--yes` SHALL allow non-interactive confirmation.

#### Scenario: Remote workspace selection keeps the main checkout local

- **WHEN** `sandbox.main_env` names a local env and the user selects a remote env for the workspace
- **THEN** the main checkout resolves to `main_env` and a linked worktree without an explicit selection resolves to the remote workspace env

#### Scenario: Workspace selection reports affected worktrees

- **WHEN** `thegn env set <remote> --workspace` has registered worktrees without their own env selection
- **THEN** it prints how many existing worktrees will inherit the selection and asks for confirmation before saving it

#### Scenario: Clearing a worktree selection that resolves to the same env is not a switch

- **WHEN** a worktree and its workspace both select the same env and `thegn env clear` clears the worktree selection
- **THEN** `env set` compares the env resolved before and after the write, finds it unchanged, and neither pulls the bound sandbox nor warns that the previous sandbox is still running

### Requirement: Host patterns have one grammar

Every egress host rule SHALL be parsed by one grammar: a bare `x.com` matches
the host and every subdomain, `*.x.com` matches strict subdomains only, `=x.com`
matches exactly that host, and `*` matches any host and stands alone. An entry
MAY carry a port suffix (`:443`, `:8000-8100`, `:*`); without one the policy's
ports apply. Names SHALL be normalised (trimmed, lowercased, one trailing dot
dropped, IDNA to A-labels) and the `*`, `=` and `_` markers and the allowed
character set SHALL be checked after percent-decoding and IDNA mapping. A name
outside letters, digits, hyphen and dot (plus `_` in non-registrable labels) MUST
be refused, as MUST an IP literal in any spelling. A pattern MUST keep its
meaning when written as its canonical string and parsed again. A block entry
without a port suffix MUST block every port of the host, whatever the policy's
default ports.

#### Scenario: Encoded or mapped markers are refused

- **WHEN** an entry is `%2a.example.com`, a fullwidth-asterisk `.example.com`,
  `ex!ample.com` or `ex(ample.com`
- **THEN** parsing fails instead of producing a pattern of another kind

#### Scenario: A portless block covers every port

- **WHEN** the allow list holds `x.com:8080` and the block list holds `x.com`
- **THEN** a request to `x.com` on port 8080 is denied

#### Scenario: A ported ceiling does not admit a portless entry

- **WHEN** a ceiling entry is `github.com:22` and a repo entry is `github.com`
- **THEN** the name-only clamp match does not admit the repo entry

### Requirement: Retry output preserves journal identifiers safely

`thegn env sync-retry --json` SHALL preserve full journal worktree, environment
and sandbox identifiers. Human output MUST neutralize terminal-sensitive
characters; teardown hints MUST quote displayable paths for shell use and omit
the command form when the path contains terminal-sensitive characters.

#### Scenario: Retry path needs terminal-safe display

- **WHEN** a retained pull-back has a path containing spaces or terminal-sensitive characters
- **THEN** JSON retains the exact path, human output is terminal-safe, and its hint is safely quoted or directs the operator to the JSON value

### Requirement: Provider cache diagnostics expose the authentication and reuse scope

When a provider host cache is configured, `thegn doctor` SHALL report the
signer identity, closure scope, provider-store/checkpoint sharing scope, and
signature-verification state in text and JSON without exposing public or
secret key material. The report SHALL distinguish Nix signature verification
from per-worktree closure authorization. Host-cache substitution SHALL keep
Nix signature checks enabled; Nix SHALL reject unsigned or incorrectly signed
cache metadata before registering the substituted path.

#### Scenario: Doctor reports host-cache trust without key material

- **WHEN** `thegn doctor --json` runs with host-cache substitution configured
- **THEN** it reports the installation signer name, broad signed-path closure
  scope, provider store/checkpoint sharing scope, and verification state
- **AND** the output contains neither public nor secret key material

#### Scenario: Cache content lacks the trusted signer

- **WHEN** a configured host cache offers unsigned metadata or metadata signed
  by a different key
- **THEN** Nix refuses that substitution before registering the path, while
  signature verification remains enabled

### Requirement: Persistent provider Nix state is bound to authenticated trust scope

Provider Nix stores and checkpoints SHALL be reused only when their admitted
cache signer, closure scope, worktree/revision identity, tunnel generation, and
launch security policy match the current sandbox. A restart or restore whose
trust scope cannot be established, including a legacy checkpoint, MUST use a
fresh isolated store or refuse reuse. Egress-policy verification alone does
not establish Nix store trust.

#### Scenario: Restart changes worktree trust scope

- **WHEN** a provider sandbox restarts for a different worktree or launch
  security policy
- **THEN** it reuses the existing Nix store only after the cache and tunnel
  identities are revalidated against the new trust scope
- **AND** otherwise it uses an isolated store or refuses startup

#### Scenario: Checkpoint has no matching trust identity

- **WHEN** a manual restore or warm-spare recycle selects a checkpoint without
  an authenticated trust-scope identity matching the current worktree
- **THEN** the provider refuses the restore/recycle or clears the Nix store
  before reuse
- **AND** a successful network-egress recheck alone does not admit the store

### Requirement: The Lead's macOS keychain access is configurable

The macOS Lead Seatbelt profile SHALL allow login-keychain access by default.
When `[lead] macos_keychain = false`, it SHALL deny Mach lookup of
`com.apple.SecurityServer` and `com.apple.securityd`, and deny access to
`~/Library/Keychains`.

#### Scenario: Keychain access is denied for the Lead

- **WHEN** the Lead launches on macOS with `[lead] macos_keychain = false`
- **THEN** its Seatbelt profile denies both keychain services and the login Keychains directory

### Requirement: Reverse-forward targets have explicit host and port syntax

Reverse-forward specs SHALL accept a nonzero sandbox port with either an
implicit loopback target port or an explicit `host:port` target. Explicit hosts
SHALL be syntactically valid DNS names, IPv4 literals, or bracketed IPv6
literals; target ports SHALL be nonzero `u16` values. Extra separators and
malformed or unbracketed IPv6 host forms MUST be rejected before registering a
listener, without performing DNS resolution during parsing.

#### Scenario: Malformed explicit host is rejected

- **WHEN** a reverse-forward target contains an extra separator or malformed
  address brackets
- **THEN** parsing rejects it and no listener is registered

#### Scenario: Bracketed IPv6 target is accepted

- **WHEN** an explicit reverse-forward target uses a valid bracketed IPv6
  literal and nonzero port
- **THEN** parsing preserves the host and port for the dialer
