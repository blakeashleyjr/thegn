# env-bundles Specification

## Purpose

Named env bundles bound at any scope and resolved through one pane-spawn compose seam: config-dir redirection, opt-in allowlisted .env, off-loop secret resolvers, and dotfile / synthetic-HOME tiers.

## Requirements

### Requirement: Named bundles bind at any scope and compose

A bundle SHALL be a named declarative unit (`[bundle.<name>]`) of env vars, account selections, config-dir redirections, optional dotfiles, and an optional synthetic HOME, bindable per global/workspace/worktree, and the effective environment MUST be the per-key-override merge of (curated base ◁ extends chain ◁ global ◁ workspace ◁ worktree).

#### Scenario: Worktree bundle refines workspace bundle

- **WHEN** a worktree binds a bundle and its workspace binds another
- **THEN** the worktree bundle's keys override while unset keys fall through to
  the workspace bundle rather than discarding it

#### Scenario: A workspace binding without a workspace is refused

- **WHEN** a workspace-scope binding is set or cleared with no workspace slug
- **THEN** the call returns an error and no binding is written under an empty
  workspace scope

### Requirement: A single compose seam resolves env for every pane

Pane environment SHALL be resolved by one core `compose()` seam returning env overrides, blocked keys, and mounts, and it MUST be applied to every pane spawn — shells as well as agents — so a shell in a bound worktree sees that bundle's identity rather than the launching shell's.

#### Scenario: Shell pane gets the bundle identity

- **WHEN** a plain shell pane is spawned in a worktree bound to the `work` bundle
- **THEN** it sees the work git identity / account, not the launching shell's
  credentials

### Requirement: Bundle-provided HOME and credential directories are created owner-only

Before a pane launch, every non-managed directory an active bundle requires to
exist — including its explicit synthetic `home`, account credential home, and
config-dir redirection — SHALL be created with owner-only permissions (mode
`0700` on Unix) rather than inheriting the host process umask, so the bundle
HOME and credential files written into it do not start world-readable. A
managed bundle HOME SHALL instead be prepared through the versioned-identity
no-follow check, which refuses a symlink or non-directory at the namespace,
bundle, or HOME entry and leaves legacy trees untouched. Failure to create or
prepare any such directory SHALL refuse the launch with a visible notice.

#### Scenario: Missing explicit bundle HOME is owner-only under a permissive umask

- **WHEN** a local pane launches with an active bundle whose explicit `home`
  directory does not exist while the process umask is permissive
- **THEN** the created HOME directory has mode `0700` before the pane starts

#### Scenario: A symlinked managed bundle HOME is refused

- **WHEN** an entry in a managed bundle HOME path is a symlink or non-directory
- **THEN** launch preparation fails and the pane is refused instead of
  following the link

### Requirement: Opt-in .env is allowlisted, low-precedence, and filtered

A worktree `.env` SHALL load only when explicitly opted in and allowlisted by content hash (SHA-256 of the file content, stable across toolchains; an allowlist value recorded by an older build in another format MUST read as not allowed), MUST load at low precedence (never overriding bundle-set values), and MUST drop credential-like keys (`*_TOKEN`/`*_KEY`/`*_SECRET`/`*_PASSWORD`) by default.

#### Scenario: .env cannot inject a secret or override creds

- **WHEN** an allowlisted `.env` defines `FOO` and `SECRET_KEY`
- **THEN** `FOO` fills only an unset gap and `SECRET_KEY` is filtered out

#### Scenario: A .env that is not a bounded regular file is skipped

- **WHEN** the worktree `.env` is a FIFO, a device, a final symlink, or larger
  than 1 MiB
- **THEN** it is not read, contributes no keys, and opening a FIFO does not
  block the launch

### Requirement: Secrets resolve at launch and are never persisted

Bundle values referencing a secret resolver SHALL be resolved at launch time off the event loop and MUST NOT be persisted to config, DB, or logs; a resolver failure MUST degrade (warn + skip the key) without blocking the spawn.

#### Scenario: Resolved secret is not persisted

- **WHEN** a bundle value resolves via a secret resolver
- **THEN** the value reaches the child environment but appears in no persisted
  store or log

### Requirement: A zone-owned bundle is a credential sub-vault

A bundle MAY declare an owning zone. A zone-owned bundle SHALL be composable only
by a worktree that belongs to that zone; a foreign or unzoned worktree that would
compose it (whether bound directly, at the workspace or global scope, or reached
via another bundle's `extends`) has it skipped and the denial recorded, and the
launch continues without it. A global (unzoned) bundle remains composable
everywhere.

#### Scenario: A foreign worktree is denied a zone-owned bundle

- **WHEN** a worktree in zone `clientB` composes a bundle owned by zone `clientA`
- **THEN** the bundle is skipped, the denial is recorded, and its env is not
  applied

#### Scenario: An ambiguous foreign managed HOME does not block launch

- **WHEN** a foreign worktree composes a globally bound zone-owned bundle whose
  `home = "managed"` has an ambiguous legacy slug HOME
- **THEN** the bundle is skipped and denied without an admission failure, a
  permitted bundle still folds, and the legacy HOME is preserved

#### Scenario: A member composes its own zone's bundle

- **WHEN** a worktree in zone `clientA` composes a bundle owned by `clientA`
- **THEN** the bundle's env is applied

#### Scenario: extends reachability is covered

- **WHEN** a bundle `extends` a bundle owned by a different credential zone
- **THEN** admission rejects the active bundle graph before resolving secrets
  or preparing homes

#### Scenario: A global bundle stays usable inside a zone

- **WHEN** a worktree in a zone composes a bundle with no owning zone
- **THEN** the bundle's env is applied

### Requirement: Managed dotfile preparation must be proven before launch

When a configured launch materializes bundle dotfiles, it SHALL fail before
admitting any pane if staging, publication, or dotfile signature persistence
fails. It MUST NOT report a successful prepared HOME while its materialization
signature could not be recorded.

#### Scenario: Dotfile signature cannot be persisted

- **WHEN** dotfiles have been published but their signature cannot be written
- **THEN** materialization returns an error and the pane launch is refused

#### Scenario: Switching dotfile mode replaces a published directory

- **WHEN** a bundle that published a directory entry in `template` mode is
  switched to `symlink` mode (or a source directory becomes a file)
- **THEN** the old directory is moved aside and replaced, not refused on every
  later launch

#### Scenario: Template dotfiles pick up nested edits

- **WHEN** a file below a top-level template entry is edited, even within the
  same second as the last materialization
- **THEN** the next materialization re-copies the template; an unchanged tree
  is still a no-op

### Requirement: Managed bundle homes use versioned identities

A managed bundle HOME path SHALL include a readable display prefix and a
collision-resistant identity derived from the exact bundle name, owning zone,
effective inherited bundle and referenced identity generation. A change to
the bundle's zone or effective policy generation SHALL select a different HOME
path. Versioned homes SHALL
live beneath a reserved namespace that cannot be a legacy slug HOME. A legacy
slug tree found at the candidate legacy identity SHALL be preserved and SHALL
require explicit ownership resolution before a managed HOME can be prepared.
Bundle names and their normalized aliases, references, and inheritance cycles
SHALL be validated before any resolver or filesystem effect.

#### Scenario: Bundle HOME changes with its zone

- **WHEN** a bundle's owning zone changes
- **THEN** its managed HOME resolves to a different versioned identity path

#### Scenario: A version-shaped legacy tree is preserved

- **WHEN** an existing legacy HOME occupies the candidate bundle's old slug
- **THEN** thegn refuses to claim it and leaves all contents untouched

#### Scenario: Invalid bundle graph has no launch effects

- **WHEN** the active bundle graph contains an unknown parent, normalized alias,
  cycle, reserved name, or cross-zone inheritance edge
- **THEN** composition fails before running a secret resolver or preparing a
  managed HOME
