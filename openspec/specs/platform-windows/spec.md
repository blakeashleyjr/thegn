# Platform: native Windows

## Purpose

thegn runs natively on Windows (x86_64-pc-windows-msvc, no WSL): the
compositor targets Windows Terminal, the daemon speaks named pipes, process
trees are scoped by kill-on-close Job Objects, and every unix-substrate
feature either has a Windows-native twin or fails with an explicit,
actionable error. The port is seam-based — `thegn_core::shellinv` for shell
dialects, `thegn_svc::ipc` for daemon IPC, `thegn-host`'s `platform` module
for syscalls — so platform code never spreads inline through call sites.

## Requirements

### Requirement: The workspace compiles for Windows targets

The cargo workspace SHALL compile (`cargo check --workspace`) for
`x86_64-pc-windows-gnu` and `x86_64-pc-windows-msvc` with no unix behavior
change. Unix-only dependencies (`nix`, `libc`) MUST be target-gated, and
OS-conditional syscalls MUST live behind the host `platform` seam
(`crates/thegn-host/src/platform/`) rather than inline `#[cfg]` blocks at call
sites.

#### Scenario: Linux-side cross-check gates regressions

- **WHEN** `just check-cross` runs on a PR
- **THEN** `cargo check --workspace --target x86_64-pc-windows-gnu` passes,
  catching any newly introduced ungated unix API use

#### Scenario: msvc truth gate

- **WHEN** the `windows` CI job runs
- **THEN** `cargo check --workspace --locked` passes on `windows-latest` with a
  bare rustup toolchain (no nix)

### Requirement: Local shell invocations use the platform shell dialect

Argvs that hand a command string to the **local** user shell (pins, tool
drawer, custom actions, pane-run, editor-open) SHALL be built by
`thegn_core::shellinv`, which maps POSIX shells to `-c`/`-lc`, PowerShell to
`-NoProfile -Command`, and cmd.exe to `/C`. Call sites targeting a remote or
sandboxed Linux substrate SHALL keep literal `sh -lc` and carry an annotation
saying so.

#### Scenario: A pin command on Windows

- **WHEN** a pin with a bare `command` launches on a host whose shell resolves
  to `pwsh.exe`
- **THEN** the spawn argv is `[pwsh.exe, -NoProfile, -Command, <command>]`
  (no `-lc`, no `exec` prefix)

#### Scenario: A simple external pin command on unix uses exec

- **WHEN** a pin's bare `command` is a single simple external command eligible
  for `exec` and launches on a unix host
- **THEN** the argv is `[$SHELL, -lc, exec <command>]` exactly as before

#### Scenario: A compound pin command on unix is not exec'd

- **WHEN** a pin's bare `command` is not a single simple command (it contains
  a list or pipeline operator such as `&&`, `;` or `|`, a grouping, a leading
  `VAR=value` assignment, or starts with a shell builtin such as `cd`)
- **THEN** the argv is `[$SHELL, -lc, <command>]` without the `exec` prefix, so
  the shell preserves the command's control flow, including short-circuiting

### Requirement: Unix-substrate features stub with explicit errors on Windows

Features whose substrate is inherently unix — the shared headless agent runner
(POSIX `sh_quote` templating), the SIGUSR2 profiler, and `thegn debug`
exec-replace — SHALL return an explicit error (or logged warning, for
best-effort paths) on Windows rather than silently no-op or panic. `thegn
doctor` SHALL report `unsupported_headless_platform` for headless agent
handoffs. Dispatch SHALL hold work before activation or attempt accounting and
report the stable capability code. The pane daemon, control client, and the
profile singleton lock are NOT in this set: the daemon IPC runs over named
pipes and the singleton lock uses std's cross-platform `File::try_lock`.

#### Scenario: Any headless handoff on Windows

- **WHEN** a merge, PR, CI, review, or issue queue would dispatch a headless
  agent on native Windows
- **THEN** the handoff is rejected with the stable
  `unsupported_headless_platform` capability code before active-state or attempt
  mutations, and the work remains held for a human

#### Scenario: Singleton detection on Windows

- **WHEN** a second `thegn` launches for a profile whose compositor is live on
  native Windows
- **THEN** `instance_running` reports the live instance via the held file
  lock, the same as on unix

### Requirement: Process control routes through the platform seam

Pid liveness probes, best-effort termination, grouped spawns and tree kills,
stderr redirection, and shutdown-signal installation SHALL go through
`thegn-host`'s `platform` module. Grouped spawns use one shape on both
platforms — `spawn_grouped` returns the child plus a cloneable `GroupHandle` —
where unix keeps today's pgid semantics (`setpgid` + `killpg(SIGTERM)`) and
Windows assigns the child to a kill-on-close Job Object
(`TerminateJobObject` for explicit kills). On Windows, dropping the last
`GroupHandle` MUST also reap the tree (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`),
and a failed job assignment MUST degrade to direct-child termination rather
than failing the spawn. Termination on Windows is hard (no SIGTERM window);
call sites that rely on child-side cleanup are cancel-and-discard paths.
When the bounded runner's spawn fails, `Run.containment` SHALL report the
platform's configured containment mode (`Containment::ProcessGroup` on
Windows); the spawn error and the group and leader state describe the failed
spawn.

#### Scenario: Bounded runner reports containment on a spawn error

- **WHEN** the bounded runner cannot spawn the command on native Windows
- **THEN** `Run.containment` is `Containment::ProcessGroup`, while the spawn
  error and the unknown group and not-spawned leader describe the failed spawn

#### Scenario: Superseded test run is reaped whole

- **WHEN** a newer test run supersedes an in-flight `cargo test` (or its
  watchdog deadline passes) on native Windows
- **THEN** terminating the slot's `GroupHandle` kills the runner _and_ every
  test binary it spawned, immediately

#### Scenario: Host death leaves no orphans

- **WHEN** the thegn process dies while a grouped child tree is running on
  native Windows
- **THEN** the job's kernel handles close with the process and the whole tree
  is reaped by KILL_ON_JOB_CLOSE

#### Scenario: Compositor shutdown signal on Windows

- **WHEN** the console window closes or Ctrl+C is delivered to the compositor
- **THEN** the shutdown flag is set and the terminal waker is pulsed — the same
  contract as SIGTERM/SIGHUP on unix — so session state persists before exit

#### Scenario: One console signal registration fails

- **WHEN** Windows refuses to register one compositor shutdown signal
- **THEN** the host logs a warning for that event and continues listening for
  every event that registered successfully

#### Scenario: The shared console registration call fails

- **WHEN** Windows refuses the shared console-control handler registration
  used by the compositor's Ctrl+C, close, and shutdown receivers
- **THEN** the compositor logs a warning for each event and continues with no
  receiver registered

### Requirement: Long-lived process owners fail closed and verify job quiescence

`thegn-proc::spawn_tree` on Windows SHALL return owned pipes and an owner only
after the suspended child has been assigned to its kill-on-close Job Object
and its initial thread has resumed successfully. Assignment or resume failure
SHALL attempt to terminate and reap the suspended child without returning
pipes or an owner; if exit cannot be confirmed, the error SHALL report
incomplete cleanup. The owner SHALL retain the Job Object across leader exit,
bound its grace, termination, and leader-reap phases, and report unverified job
quiescence as `TreeStopState::Unverified`.

#### Scenario: A leader exits while a job member holds a pipe

- **WHEN** the owner is stopped after its leader exits while a descendant in
  the Job Object still holds an owned pipe
- **THEN** stopping terminates the job within its phase budgets and reports
  whether the job was verified empty

#### Scenario: Containment setup fails

- **WHEN** Job Object assignment or initial thread resume fails
- **THEN** `spawn_tree` returns an error, returns no owner or pipes, and the
  suspended child cannot execute payload code

### Requirement: Daemon IPC rides one endpoint seam on both platforms

Local daemon IPC (the pane daemon's listener, the control client's requests,
and the warm-attach WebSocket) SHALL go through `thegn_svc::ipc`: unix-domain
sockets on unix, named pipes on Windows. The pipe name MUST be derived
deterministically from the per-state-dir socket path
(`\\.\pipe\thegn-v2-<hex(sha256("thegn/daemon-pipe/v2\0" || identity))[..32]>`,
where valid UTF-8 Windows paths fold `/` to `\`, case, repeated separators,
`.` and `..` components in ordinary paths, the `\\.\` prefix for drive-absolute
and UNC paths, and the `\\?\` prefix for drive-absolute and UNC paths written
with backslash separators and no repeated separators, trailing separator,
`.` or `..` components. Drive-relative paths,
single-rooted paths,
unmatched device prefixes, and verbatim paths with dot components retain
distinct path identities. For
non-UTF-8 encoded paths, identity is the raw encoded byte sequence with no
normalization. Per-`$XDG_STATE_HOME` daemon isolation is preserved, and a
stored `\\.\pipe\…` endpoint string MUST be
recognized as-is by classification (discovery round-trips with no schema
change).

#### Scenario: Daemon serves over a named pipe

- **WHEN** `thegn daemon` starts on native Windows
- **THEN** it binds `\\.\pipe\thegn-v2-…` derived from its state dir, registers
  that name as its `DaemonRow.endpoint`, and control-client verbs and
  daemon-backed pane attaches connect through it

#### Scenario: Relative or non-UTF-8 control socket paths are refused

- **WHEN** the resolved control socket path (from `[daemon] socket`,
  `--socket`, or `XDG_RUNTIME_DIR`) is relative or not valid UTF-8 and, on
  Windows, is not an explicit `\\.\pipe\…` name
- **THEN** daemon startup fails with an error naming the value, instead of
  hashing a cwd-dependent path to a shared pipe name or registering a lossy
  endpoint string that discovery cannot reach

#### Scenario: Client verifies the connected pipe object's owner

- **WHEN** a Windows control client opens a named pipe
- **THEN** it checks the owner SID on that connected pipe handle and compares
  it with its own SID before returning the stream; an unverifiable or
  different owner fails with `PermissionDenied`
- **AND** daemon pipe instances set the daemon SID as owner and use a
  protected DACL limited to that owner and SYSTEM

#### Scenario: Spellings of one socket path share one pipe

- **WHEN** two processes spell the same socket path differently (for example
  `C:\thegn\daemon.sock`, `C:/thegn//run/../daemon.sock` when both resolve to
  the same location, `\\.\C:\thegn\daemon.sock`, or
  `\\?\C:\thegn\daemon.sock`)
- **THEN** they derive the same pipe name, so the second sees the first
  daemon as already running instead of starting another one on the same
  state dir

#### Scenario: Distinct path types retain distinct pipe names

- **WHEN** socket paths differ by drive-relative versus drive-rooted form,
  volume-device versus relative namespace, or ordinary versus verbatim
  dot-component semantics
- **THEN** they derive different pipe names, and non-UTF-8 paths are keyed by
  their raw encoded bytes

#### Scenario: Pipe names isolate state dirs

- **WHEN** two daemons start with different `XDG_STATE_HOME`s (e.g. a dev
  instance under `just start` beside the daily driver)
- **THEN** their pipe names differ and neither sees the other as
  "already running"

#### Scenario: Upgrade retains the previous path identity lock

- **WHEN** a new daemon starts for a path whose previous v2 spelling derives a
  different pipe name, and a pre-normalization daemon still owns that name
- **THEN** startup returns `AlreadyRunning` and does not bind a second pipe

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

#### Scenario: Client refuses a pipe served by another user

- **WHEN** the control client opens the daemon pipe name and the serving
  process's token user SID differs from the client's, or cannot be queried
- **THEN** the client fails with PermissionDenied before writing any request
  bytes, so no bearer token reaches a pipe squatted by another local user

#### Scenario: A client failing during the identity read is dropped

- **WHEN** an accepted pipe client errors or resets during the one-byte
  identity read
- **THEN** the listener logs and drops that connection without reporting a
  listener accept error, so other pending accepts are not delayed

#### Scenario: Pipe creation and restart retain the access policy

- **WHEN** the daemon creates its first pipe instance or a successor after an
  accepted connection
- **THEN** each instance has the protected owner/SYSTEM DACL and rejects
  remote clients, and a failed setup is reported rather than weakened

### Requirement: The compositor targets Windows Terminal and refuses conhost

On native Windows the compositor SHALL start only when the environment shows
evidence of a modern terminal (`WT_SESSION`, a known-modern
`$TERM`/`$TERM_PROGRAM`, an explicit truecolor advertisement, or a 256-color
`$TERM`). Legacy conhost.exe MUST be refused at startup with an error naming
Windows Terminal — degrading silently into broken rendering is not an option.
Under Windows Terminal, capability detection MUST resolve Full Unicode,
undercurl, and synchronized output without POSIX locale variables.

#### Scenario: Launch inside Windows Terminal

- **WHEN** `thegn` starts with `WT_SESSION` set and no `LANG`/`LC_*`
- **THEN** the compositor runs with truecolor + Full Unicode glyphs +
  undercurl + DECSET-2026 sync, not the ASCII/basic fallback

#### Scenario: Launch inside bare conhost

- **WHEN** `thegn` starts on Windows with no modern-terminal evidence
- **THEN** it exits with an error pointing at Windows Terminal instead of
  rendering degraded chrome

### Requirement: Pane shells resolve and invoke by platform dialect

New-pane shells SHALL resolve platform-natively: `$SHELL`/probe-chain on unix,
pwsh → powershell → `%COMSPEC%` on Windows — never a hardcoded `/bin/sh` on a
host that lacks it. Shell argv construction SHALL apply POSIX interactive/login
flags (`-i`/`-l`) only to POSIX-flavored shells; PowerShell and cmd.exe get a
bare argv.

#### Scenario: New tab on Windows

- **WHEN** a worktree tab opens its default pane on native Windows with pwsh
  installed
- **THEN** the pane spawns `pwsh.exe` with no arguments (no `-i`, no `-l`)
  under ConPTY

#### Scenario: Unix last-resort shell probe uses the current user

- **WHEN** no configured or `$SHELL` shell resolves on unix
- **THEN** the probe chain includes the NixOS per-user profile shell for the
  name in `USER`
- **AND** an empty `USER`, or one containing `/`, `.` or `..` components, is
  skipped rather than used to build a path

### Requirement: Display-path basenames are separator-agnostic

Anywhere a display name is derived from a filesystem-absolute path (tab
titles, sidebar/search labels, overlays, toasts, share labels, provider
inference) the derivation SHALL treat `/` and `\` as separators (via
`util::basename`), and provider inference SHALL strip a trailing `.exe`.
Git-relative paths (which git emits with `/` on every platform) keep plain
`'/'` handling.

#### Scenario: Windows worktree title

- **WHEN** a worktree at `C:\Users\u\worktrees\feature-x` is shown in the tab
  bar or search labels
- **THEN** the displayed leaf is `feature-x`, not the full backslashed path

### Requirement: Activity tracking works on Windows

The per-worktree activity scan (`cpu_jiffies_by_path`) SHALL return real
samples on native Windows — per-process cwd matched longest-prefix against
worktree paths, summing a monotonically increasing per-process CPU counter —
so the sidebar activity dots behave as on Linux. Processes whose cwd is
unreadable (elevated/protected) are skipped silently, mirroring unreadable
`/proc` entries.

#### Scenario: Busy pane lights the dot

- **WHEN** a build runs inside a pane whose cwd is under a managed worktree on
  native Windows
- **THEN** successive activity scans attribute growing CPU to that worktree
  and its sidebar dot goes busy, then quiet after the configured cooldown

### Requirement: Secret files are owner-only on every platform

Secret-file fallbacks (provider token files and their directory, share
credentials, VPN keys) SHALL be restricted to the owning user everywhere:
mode 0600/0700 on unix and an owner-only DACL (inheritance stripped, only the
current user granted) on Windows. Failures are best-effort — the OS keyring /
Credential Manager remains the primary store.

#### Scenario: Token file on Windows

- **WHEN** a provider token falls back to a file write on native Windows
- **THEN** the file's ACL grants access only to the current user (no
  inherited ACEs)

### Requirement: Container backends are declined on native Windows with the reason

Backend selection SHALL NOT pick an OCI runtime (podman/docker/smol) for a
local placement on native Windows even when its CLI is installed and answering: Docker/Podman
Desktop containers are Linux VMs that cannot bind-mount the worktree at its
real absolute path, which violates the sandbox contract. The decline warning
MUST name that reason and point at WSL2; the chain then selects `jobobject`
(kill-on-close Job Object scoping) ahead of the bare host shell.

#### Scenario: Docker Desktop installed

- **WHEN** backend `auto` resolves on native Windows with `docker` on PATH
- **THEN** docker is skipped with the same-path/WSL2 warning and the
  `jobobject` backend is selected

#### Scenario: Remote placement from a Windows host

- **WHEN** backend `auto` resolves for an ssh placement from a Windows host
  with podman available on the remote
- **THEN** podman is selected and no native-Windows decline is reported

### Requirement: Desktop notifications deliver on Windows

The desktop-notification dispatcher SHALL deliver toasts on native Windows
(WinRT toast via PowerShell), best-effort with null stdio on the dedicated
dispatcher thread — the same degradation contract as `notify-send` on Linux
and `osascript` on macOS: a missing/failed notifier never disturbs the
session, and the in-app inbox still records everything.

#### Scenario: Agent finishes on Windows

- **WHEN** an agent-done event meets the configured urgency threshold on
  native Windows
- **THEN** a toast titled with the event appears via the WinRT notifier, and
  a PowerShell-less system simply skips delivery
