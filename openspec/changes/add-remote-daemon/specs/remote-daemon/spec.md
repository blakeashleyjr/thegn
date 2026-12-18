# Remote Daemon Specification

## Purpose

Define compatibility, lifecycle, state, installation, and remote worktree
behavior for a thegn daemon reached through a connector.

## ADDED Requirements

### Requirement: Remote daemon state is isolated and expires when idle

The remote daemon SHALL store state under
`XDG_STATE_HOME=<remote>/.../thegn/remote/<home-digest12>`, where the digest
identifies the remote home. It SHALL exit after its configured idle interval
when it owns no live sessions and no explicit keepalive hold remains.

#### Scenario: A daemon starts for a remote home

- **WHEN** the connector starts or reuses the daemon for a remote home
- **THEN** daemon state is isolated under that home's digest-qualified remote
  state directory

#### Scenario: A daemon becomes idle

- **WHEN** the daemon has no live sessions and no keepalive hold through its
  idle interval
- **THEN** the daemon exits and releases its resources

### Requirement: Remote version compatibility fails closed

Before opening work, the client SHALL compare exact `version` and `git_sha`
values reported by `remote-info`. A missing field or any mismatch MUST fail
closed with a compatibility diagnostic and MUST NOT open a session.

#### Scenario: Remote daemon identity matches

- **WHEN** remote-info reports the exact local `version` and `git_sha`
- **THEN** the client may continue to the open request

#### Scenario: Remote daemon identity differs

- **WHEN** either exact identity value is absent or differs
- **THEN** the client refuses the open and reports the mismatch

### Requirement: Remote daemon install is explicit and content-addressed

Remote daemon installation SHALL use compressed, content-addressed delivery.
The install decision SHALL default to `ask`, and the default supported target
set SHALL include `aarch64-unknown-linux-musl`. Installation MUST verify the
artifact identity before replacement and SHALL not write outside the isolated
remote state and install paths.

#### Scenario: User approves installation

- **WHEN** the daemon is missing and the user approves the proposed artifact
- **THEN** the client transfers the compressed content-addressed artifact,
  verifies it, and installs it for the selected target

#### Scenario: Install decision is not configured

- **WHEN** installation is required and no policy is configured
- **THEN** the client asks before installing

### Requirement: Remote open confirms shell semantics

An `OpenSpec.shell` request SHALL be considered accepted only when the open
reply echoes `honoured`. Whenever `shell` is set, `argv` MUST be empty. The
client SHALL use optimistic OPEN only when it can still process the reply as
the confirmation of the open; a refused or unconfirmed open MUST NOT be
reported as established.

#### Scenario: Shell request is honoured

- **WHEN** the open reply echoes `honoured` for the requested shell
- **THEN** the client reports the requested shell as active

#### Scenario: Shell request is not honoured

- **WHEN** the open reply omits or rejects the `honoured` echo
- **THEN** the client reports failure and does not claim that shell is active

#### Scenario: Shell and argv are both supplied

- **WHEN** an open request sets `shell` and also supplies non-empty `argv`
- **THEN** the request is rejected before remote execution

### Requirement: Remote branch sync is narrow and transport-safe

Remote worktree synchronization SHALL transfer compressed, content-addressed
bundles containing only `refs/heads/<worktree-branch>`. Sync MUST be disabled
for connectors that cannot preserve binary stdin and stdout. Synchronization
MUST NOT include other branches or tags implicitly.

#### Scenario: A worktree branch is synchronized

- **WHEN** sync is requested for a binary-safe connector and named worktree
  branch
- **THEN** the bundle contains only that branch ref and is verified by its
  content identity after transfer

#### Scenario: Connector is not binary-safe

- **WHEN** sync is requested over an exec connector that cannot preserve binary
  streams
- **THEN** sync is refused without attempting text or shell encoding

### Requirement: Dial-home is a generic dev-channel worker boundary

Any dial-home work associated with the remote daemon SHALL be a generic
AI-free worker available only on the dev channel. The worker's implementation
and lifecycle belong to the separate `add-dial-home-worker` change.

#### Scenario: Dial-home is requested outside the dev channel

- **WHEN** a non-dev channel requests the dial-home worker
- **THEN** the worker is unavailable

#### Scenario: Dial-home starts on the dev channel

- **WHEN** the dev channel starts the generic worker
- **THEN** the worker runs without AI-specific behavior

### Requirement: Remote CLI and catalog report daemon compatibility

Remote CLI commands and catalog rows SHALL identify the selected connector,
remote endpoint, daemon compatibility state, and connection lifecycle using
credential-free diagnostics. They MUST NOT report a connector transport as an
isolation boundary or show secret values.

#### Scenario: Remote daemon is compatible

- **WHEN** a remote catalog row is displayed for a compatible daemon
- **THEN** it reports the connector and remote daemon state without exposing
  credentials

#### Scenario: Remote daemon version is incompatible

- **WHEN** remote-info reports a version or git SHA mismatch
- **THEN** CLI and catalog state report incompatibility and the open remains
  refused
