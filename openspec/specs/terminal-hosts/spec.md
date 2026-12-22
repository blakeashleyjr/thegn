# terminal-hosts Specification

## Purpose

First-class terminal groups (local, ssh, mosh, container) persisted and rendered in the sidebar alongside worktrees, with connection-kind-driven spawning and graceful degradation.

## Requirements

### Requirement: Terminals are first-class sidebar groups outside git

thegn SHALL manage terminal environments (local, ssh, mosh, container) persisted in a `terminals` table and rendered as a Terminals section in the sidebar, where selecting a terminal row behaves like a worktree row (activate the group, show its tabs, spawn if not running); git-only queries (PR counts, branch) MUST return empty/None for terminal groups rather than erroring.

#### Scenario: Select a terminal row

- **WHEN** the user selects a terminal row
- **THEN** that terminal becomes the active group, its tabs appear, and a session
  spawns if none is running

#### Scenario: Git queries are safe for terminals

- **WHEN** a git-dependent query runs against a terminal group
- **THEN** it returns empty/None without raising an error

#### Scenario: SSH option arguments do not split a host group

- **WHEN** terminals connect to the same host with different SSH options
- **THEN** their sidebar rows share one host group based on the SSH target

### Requirement: A terminal is one shell, reachable from any workspace

A terminal SHALL have at most one live session at a time regardless of which
workspace it is opened from. Because the `terminals` registry is global and its
sidebar row renders in every workspace, activating a terminal MUST reunite it
with its existing session before spawning: reusing the group when resident,
migrating the live group when it is parked with another workspace, and restoring
its persisted layout (so the daemon session reattaches) when neither. Only a
terminal with no live and no persisted session spawns a new one.

#### Scenario: Re-open a terminal from another workspace

- **WHEN** the user opens a terminal in one workspace, switches to another
  workspace, and activates that same terminal row there
- **THEN** the original session is re-shown — same running process, same
  scrollback — rather than a second group with a new shell

#### Scenario: Re-open a terminal with no resident group

- **WHEN** a terminal's group is resident in no workspace (a fresh launch, or a
  workspace evicted from the resident pool) but its layout was persisted
- **THEN** the terminal is restored from that layout so its session reattaches,
  falling back to repainting the persisted scrollback tail when the session is
  gone

#### Scenario: Reactivate a parked terminal after a tab exits

- **WHEN** a parked terminal loses one tab and is later reactivated
- **THEN** the surviving active tab remains selected and ordinal tab titles are
  renumbered to match the remaining tabs

### Requirement: Restored history does not hide a hung fallback shell

When a daemon session falls back to a fresh shell, the startup watchdog SHALL
measure output produced since that fallback moment. Repainted persisted
scrollback is historical context and MUST NOT count as output from the fresh
shell or prevent the watchdog from swapping a shell that stays silent past its
deadline.

#### Scenario: A fallback shell stays silent after scrollback is restored

- **WHEN** a daemon session falls back, persisted scrollback is repainted, and
  the fresh shell produces no output before its watchdog deadline
- **THEN** the pane remains eligible for the watchdog swap despite the visible
  restored history

#### Scenario: Degraded panes in one remote tab share the extended window

- **WHEN** two degraded panes in one remote tab reach the base watchdog
  deadline during the same event-loop tick
- **THEN** both entries remain armed while the tab's one-time extension starts,
  and both remain guarded through the shared doubled window

### Requirement: Connection kind drives the spawned process

A terminal's `kind` SHALL determine the spawned process: `local` drops into `$HOME`, while `ssh`/`mosh` exec the connection binary instead of `$SHELL`, degrading gracefully when the binary is unavailable.

#### Scenario: Remote terminal connects

- **WHEN** an `ssh` terminal is opened
- **THEN** the pane execs `ssh <connection>` rather than a local shell

#### Scenario: Registered SSH host keeps its connection settings

- **WHEN** the user creates a terminal from a registered SSH host
- **THEN** its SSH command carries the configured port, jump host, identity,
  ssh config, agent forwarding and extra arguments through to the pane

#### Scenario: Registered SSH arguments retain their boundaries

- **WHEN** a registered SSH host has an identity path, SSH config path or extra
  argument containing whitespace
- **THEN** the pane receives each configured value as one SSH argument

#### Scenario: Manual SSH name uses the connection target

- **WHEN** a manual SSH connection includes options or a remote command
- **THEN** the generated terminal name uses the first target after its options,
  not a later remote-command argument

#### Scenario: SSH option values do not become the terminal host

- **WHEN** a manual SSH or Mosh connection uses options with values, including
  grouped OpenSSH short options
- **THEN** the generated terminal name uses the destination host

#### Scenario: SSH jump host does not change terminal grouping

- **WHEN** terminals connect to the same host with and without SSH options
- **THEN** they share one sidebar host group whose label is the destination

#### Scenario: Missing connection binary

- **WHEN** the connection binary for a terminal is not installed
- **THEN** an error is shown rather than crashing the session

### Requirement: Tailnet host promotion pins the node identity

An explicit tailnet host promotion SHALL persist the stable node ID together
with the MagicDNS SSH target. Promotion MUST fail when the candidate has no
stable node ID or when the same MagicDNS target is already pinned to another
node ID. When the same MagicDNS target is already defined as an SSH host
without a node ID, promotion MUST fail naming that host's alias, not report a
node-ID conflict.

#### Scenario: Promote a tailnet candidate

- **WHEN** the user promotes a candidate with a stable node ID
- **THEN** the saved host definition includes that node ID and its MagicDNS
  target

#### Scenario: MagicDNS target changes node identity

- **WHEN** discovery reports a previously promoted MagicDNS target with a
  different node ID
- **THEN** promotion fails without changing the saved host definition

#### Scenario: MagicDNS target already defined without a node ID

- **WHEN** the user promotes a candidate whose MagicDNS target is already an
  SSH host added without a node ID (e.g. `thegn host add me@box.tailnet.ts.net`)
- **THEN** promotion fails with a message that names the existing alias and
  says it has no node ID, and the saved host definition is unchanged

### Requirement: Tailnet discovery treats peer reports as untrusted

Tailnet discovery SHALL list only peers whose MagicDNS name is a plain DNS
host name, so a promoted SSH target can never be read as an ssh option or
carry shell text. Control characters MUST be removed from every reported
string before it is listed or printed. A short-name promotion selector MUST
match exactly one candidate; when several candidates report the same short
name, promotion MUST fail and list their MagicDNS names instead of picking
one.

#### Scenario: Option-shaped MagicDNS name

- **WHEN** the tailnet reports a peer whose MagicDNS name starts with `-`
- **THEN** discovery does not list it and it cannot be promoted

#### Scenario: Two peers claim the same short name

- **WHEN** two peers report the host name `nuc` and the user promotes `nuc`
- **THEN** promotion fails, names both MagicDNS targets and saves nothing

### Requirement: Host listing reports catalog read failures

`thegn host list` SHALL read stored host definitions before deciding that the
catalog is empty. A database open or host-definition query failure MUST return
an error instead of printing an empty catalog and succeeding. A readable
database with no config- or DB-defined hosts remains a successful empty list.

#### Scenario: Stored host catalog cannot be read

- **WHEN** the user runs `thegn host list` with no configured hosts and the
  state database cannot be opened
- **THEN** the command returns a failure instead of reporting no hosts

#### Scenario: Host catalog is genuinely empty

- **WHEN** the user runs `thegn host list` with no configured or stored hosts
  and the database is readable
- **THEN** the command succeeds with an empty catalog
