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

### Requirement: Connection kind drives the spawned process

A terminal's `kind` SHALL determine the spawned process: `local` drops into `$HOME`, while `ssh`/`mosh` exec the connection binary instead of `$SHELL`, degrading gracefully when the binary is unavailable.

#### Scenario: Remote terminal connects

- **WHEN** an `ssh` terminal is opened
- **THEN** the pane execs `ssh <connection>` rather than a local shell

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

### Requirement: Host aliases disambiguate distinct saved authorities

Generated default host aliases SHALL include the first 128 bits of the
versioned SHA-256 authority digest. The readable prefix SHALL be shortened as
needed to keep the alias within the persisted alias length limit.

Enrollment SHALL refuse when the resulting digest-qualified alias is already
occupied by another authority or reserved by a declarative host. It SHALL leave
the saved definition unchanged and ask the user to choose an explicit alias.

#### Scenario: Distinct authorities derive the same readable alias

- **WHEN** a host receives a generated default alias
- **THEN** the alias includes a 128-bit authority digest suffix and remains
  valid within the persisted alias length limit

#### Scenario: The generated alias is already occupied

- **WHEN** the digest-qualified alias is held by another authority or a
  declarative host
- **THEN** enrollment fails without changing the saved definition and asks the
  user to choose an explicit alias

#### Scenario: Legacy persisted aliases are ambiguous

- **WHEN** migration finds multiple stored bindings for one alias or an
  invalid persisted alias
- **THEN** migration preserves the rows, rolls back its schema changes, and
  reports the alias that needs operator resolution

#### Scenario: Concurrent tailnet promotions claim one DNS target

- **WHEN** promotions for the same normalized DNS target carry different node
  IDs
- **THEN** at most one claim is persisted and the competing write fails
