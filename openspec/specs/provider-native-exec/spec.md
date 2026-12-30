# provider-native-exec Specification

## Purpose

CLI-free native execution for managed providers (e.g. Sprites over WSS), so agents run in the remote environment without a local provider CLI.

## Requirements

### Requirement: Providers expose a generic native exec capability

A managed-sandbox provider SHALL declare an `exec_api` capability and, when set, MUST offer `open_exec` (start a PTY exec session) and `attach_exec` (resume a persisted session) returning a transport-agnostic session handle of channels (output frames, a control sink for stdin/resize/close, and the announced session id), with no vendor CLI involved.

#### Scenario: Sprites advertises native exec

- **WHEN** the provider is Sprites
- **THEN** `caps().exec_api` is true and `open_exec` connects to its WSS exec API with the bearer token

#### Scenario: A provider without native exec reports it

- **WHEN** `open_exec` is called on a provider whose `exec_api` is false
- **THEN** it returns a clear unsupported error rather than a partial session

#### Scenario: Iroh rejects an oversized exec request locally

- **WHEN** `open_exec` receives argv or environment data whose encoded request
  exceeds the Iroh wire payload limit
- **THEN** it returns an `exec request too large` diagnostic before waiting for
  bidirectional stream capacity

### Requirement: An interactive pane can be backed by a provider exec session

A pane SHALL support a stream transport whose bytes come from a provider exec session instead of a local PTY, and it MUST feed the same emulator/grid and emit the same pane output/exit events as a PTY pane so the event loop and renderer are transport-blind.

#### Scenario: Native pane behaves like a terminal

- **WHEN** a worktree's env selects native provider exec
- **THEN** opening its shell pane streams the sandbox shell over the API, forwards keystrokes and resizes, and ends the pane on the remote shell's exit — with no vendor CLI process spawned

#### Scenario: Native shell applies a configured workdir literally

- **WHEN** a native shell is opened with a workdir containing spaces or shell
  metacharacters
- **THEN** the shell changes to that exact directory before running the shell
  command, without interpreting the workdir as shell syntax

### Requirement: The provider pane route is decided off the UI loop

Opening a pane in a worktree with a provider env SHALL decide its route (SSH
over the provider proxy, native provider exec, a plain shell after an account
read refusal, or the resolved launch spec) on the spec worker, beside the
launch specs. The compositor loop MUST only schedule the decision it receives:
it SHALL NOT open the state database, wait on the keyring, or generate a
managed SSH key to open a pane. Each spec batch carries its own decision, so a
route is never reused from an earlier batch.

#### Scenario: The state database is contended while a pane opens

- **WHEN** a spec batch for a provider-configured worktree reaches the loop
- **THEN** the loop spawns its panes without opening the state database

#### Scenario: The provider credential is missing

- **WHEN** the selected provider env has no usable token and its failover
  policy requires a halt
- **THEN** the worker returns the existing sandbox halt and no pane opens

#### Scenario: A permitted launch cannot build a native provider route

- **WHEN** the resolved launch spec is permitted but native provider exec is
  unavailable for another reason
- **THEN** the worker carries the resolved launch-spec route to the loop

#### Scenario: The sandbox binding changes between pane batches

- **WHEN** a worktree is bound to a different sandbox before the later batch's
  route is resolved
- **THEN** that batch's decision names the newly bound sandbox, and a session
  persisted for the previous sandbox is not attached

### Requirement: A per-env exec mode selects native vs CLI

An env's provider config SHALL accept an `exec` mode of `auto`, `api`, or `cli` defaulting to `auto`, where `auto` uses native exec when the provider supports it (else the CLI), `api` forces native exec, and `cli` always uses the vendor CLI bridge.

#### Scenario: Auto prefers native when available

- **WHEN** `exec` is unset (auto) and the provider has `exec_api`
- **THEN** the interactive pane attaches over the native API, not the CLI

#### Scenario: CLI mode keeps the bridge

- **WHEN** `exec = "cli"`
- **THEN** the pane is wrapped through the configured `interactive_command`

### Requirement: Native exec sessions reattach across restart

A native-exec pane's provider session id SHALL be persisted with the tab layout. On restart, the pane MUST reattach and replay scrollback when the persisted provider and sandbox match the currently selected target and the session remains live. If the selected provider or sandbox differs, the pane SHALL start a fresh exec on the selected target without trying to attach the old target's session. During recovery on the same target, a fresh exec is allowed only after a successful, valid authoritative session roster proves the persisted identifier absent.

#### Scenario: Restart resumes the live session

- **WHEN** thegn restarts with a persisted native-exec pane whose remote session is still alive
- **THEN** the resurrected pane reattaches and replays the scrollback rather than starting a new shell

#### Scenario: Selected target changed since the session was persisted

- **WHEN** the persisted session's provider or sandbox differs from the currently selected target
- **THEN** the pane starts a fresh exec on the selected target without attaching the persisted session

### Requirement: Provider fallback requires authoritative session absence

Native provider recovery on the same provider and sandbox SHALL open a fresh
session only after a successful, valid authoritative session roster proves the
persisted identifier is absent. Named sessions MUST remain on their native
identity-bearing transport. A provider or sandbox change selects a different
target and starts a fresh exec there; the old target's session identifier is
not queried against the newly selected target.

#### Scenario: Provider roster is inaccessible

- **WHEN** the roster response is unauthorized, missing, unavailable or malformed
- **THEN** recovery does not interpret it as an empty roster or open a duplicate shell

#### Scenario: A named provider session meets a connected call-home transport

- **WHEN** a persisted native session is restored while an iroh transport is connected
- **THEN** attachment and absence queries use the native provider that owns the identifier

### Requirement: Explicit provider-pane close kills the remote session

An explicit close of a provider-backed pane SHALL request termination of its
persistent remote exec session. Detach and process-lifecycle teardown paths
MUST retain their existing detach semantics.

#### Scenario: Explicitly closing a provider pane

- **WHEN** a provider-backed pane closes without being marked detached
- **THEN** the provider's persistent exec session is killed, with an already
  absent session treated as success

### Requirement: Sprite-exec returns a representable process status

The sprite-exec bridge SHALL preserve remote exit codes from 0 through 255.
For a remote exit code outside that range, it SHALL exit with status 1 so the
remote failure cannot be truncated into local success.

#### Scenario: Remote exit code exceeds the process status range

- **WHEN** a remote command or finished session reports exit code 256
- **THEN** sprite-exec exits with status 1

### Requirement: Sprite-exec TTY sessions outlast long outages

When the stream of a TTY sprite-exec session drops without an exit status, the
bridge SHALL reattach to the announced session with backoff and then every
15 seconds for as long as attaching fails with a transport error, showing a
one-line notice that names the session. It SHALL stop when the provider answers
that the session does not exist, when the provider definitely refuses the
request, when the local terminal closes, or when the user presses Ctrl-C after
the notice offers it. Reattached streams that repeatedly drop at once MUST NOT
be retried forever when the session roster shows that the session has ended.
When it gives up and the remote process may still be running, it SHALL print
`thegn sprite-exec <sprite> --attach <session>`, and that command SHALL attach a
PTY session interactively when stdin and stdout are terminals.

#### Scenario: The network returns after five minutes

- **WHEN** every reattach fails to connect for 5 minutes and the next one succeeds
- **THEN** the pane continues the same remote session

#### Scenario: The session is gone

- **WHEN** the provider answers a reattach with 404
- **THEN** the bridge stops at once with exit 75 and a line naming the session

#### Scenario: The user stops a long outage

- **WHEN** the user presses Ctrl-C after the notice says that it stops the retries
- **THEN** the bridge exits 75 and prints the `--attach` command for the session
