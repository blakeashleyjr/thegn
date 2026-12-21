# Platform: native Windows

## MODIFIED Requirements

### Requirement: Unix-substrate features stub with explicit errors on Windows

Features whose substrate is inherently unix — the sealed-sandbox model relay
(its consumers are Linux containers that bind-mount the socket), the
merge-queue headless agent (POSIX `sh_quote` templating), the SIGUSR2
profiler, `thegn debug` exec-replace, and the ACP unix-socket transport —
SHALL return an explicit error (or logged warning, for best-effort paths) on
Windows rather than silently no-op or panic. The pane daemon and control
client are NOT in this set: they run natively over named pipes.

#### Scenario: Sealed-sandbox relay on Windows

- **WHEN** a sealed-agent launch asks for the model relay on native Windows
- **THEN** relay spawn returns an `Unsupported` error naming Linux containers
  as the missing substrate, and the caller surfaces it

## ADDED Requirements

### Requirement: Daemon IPC rides one endpoint seam on both platforms

Local daemon IPC (the pane daemon's listener, the control client's requests,
and the warm-attach WebSocket) SHALL go through `thegn_svc::ipc`: unix-domain
sockets on unix, named pipes on Windows. The pipe name MUST be derived
deterministically from the per-state-dir socket path
(`\\.\pipe\thegn-v2-<hex(sha256("thegn/daemon-pipe/v2\0" || identity))[..32]>`)
so per-`$XDG_STATE_HOME` daemon isolation is preserved, and a stored
`\\.\pipe\…` endpoint string MUST be
recognized as-is by classification (discovery round-trips with no schema
change). The pipe name uses the `thegn-v2-` prefix and the first 32 hex digits
of SHA-256 over `thegn/daemon-pipe/v2\0` followed by the path identity. For
valid UTF-8 Windows paths, identity folds `/` to `\`, case, repeated
separators, and `.` and `..` components in ordinary paths. It also folds
`\\.\` for drive-absolute and UNC paths, and `\\?\` for drive-absolute and
UNC paths written with backslash separators and without `.` or `..` components.
Those prefixed paths must also have no repeated or trailing separator.
Drive-relative, single-rooted,
unmatched device-prefix, and verbatim paths with dot components retain distinct
identities. Non-UTF-8 encoded paths use their raw encoded bytes without
normalization.

#### Scenario: Daemon serves over a named pipe

- **WHEN** `thegn daemon` starts on native Windows
- **THEN** it binds `\\.\pipe\thegn-…` derived from its state dir, registers
  that name as its `DaemonRow.endpoint`, and control-client verbs and
  daemon-backed pane attaches connect through it

#### Scenario: Equivalent path spellings share one pipe

- **WHEN** two processes use equivalent ordinary Windows paths, such as
  `C:\thegn\daemon.sock` and `C:/thegn//run/../daemon.sock`, or a supported
  drive or UNC device-prefix alias
- **THEN** they derive the same pipe name, while distinct path types and raw
  non-UTF-8 byte sequences remain distinct

#### Scenario: Pipe names isolate state dirs

- **WHEN** two daemons start with different `XDG_STATE_HOME`s (e.g. a dev
  instance under `just start` beside the daily driver)
- **THEN** their pipe names differ and neither sees the other as
  "already running"

#### Scenario: Upgrade retains the previous path identity lock

- **WHEN** a new daemon starts for a path whose previous v2 spelling derives a
  different pipe name, and a pre-normalization daemon still owns that name
- **THEN** startup returns `AlreadyRunning` and does not bind a second pipe

### Requirement: Named-pipe control access is owner-scoped and identity-verified

Every Windows daemon pipe instance SHALL be created with a protected DACL that
grants access only to the daemon process user and SYSTEM, and SHALL reject
remote clients. Before a connection receives implicit local-admin access, the
listener SHALL impersonate that pipe client and compare the client token's user
SID with the daemon process user's SID. A failed or malformed token query and
a mismatched SID SHALL fall through to scoped-token authentication; they MUST
NOT grant implicit admin. Pipe ACL creation and successor-instance failures
SHALL be surfaced to diagnostics and MUST NOT silently create a weaker pipe.

#### Scenario: Same-user client uses local admin

- **WHEN** a local named-pipe client connects with the same user SID as the
  daemon
- **THEN** the listener records both token SIDs and the configured local-admin
  policy may grant implicit admin

#### Scenario: Different or unknown client identity

- **WHEN** the client SID differs from the daemon SID or cannot be queried
- **THEN** the connection does not receive implicit admin and must present a
  valid scoped token

#### Scenario: Pipe creation and restart retain the access policy

- **WHEN** the daemon creates its first pipe instance or a successor after an
  accepted connection
- **THEN** each instance has the protected owner/SYSTEM DACL and rejects
  remote clients, and a failed setup is reported rather than weakened

### Requirement: The IPC endpoint is the single-daemon lock on both platforms

`bind_exclusive` SHALL preserve the daemon's bind-race semantics everywhere:
whoever binds the endpoint is the daemon; a second binder learns
`AlreadyRunning` and exits 0. On unix this keeps the connect-probe +
stale-file unlink + `AddrInUse` mapping; on Windows the first pipe instance is
the lock (`ACCESS_DENIED` for the loser), created with
`reject_remote_clients`, and a dead daemon's pipe vanishes with its process
(no stale-endpoint recovery needed).

#### Scenario: Spawn race on Windows

- **WHEN** two `thegn daemon` processes race to start for the same state dir
- **THEN** exactly one owns the pipe and serves; the other observes
  `AlreadyRunning` and exits 0, and clients connect to the winner
