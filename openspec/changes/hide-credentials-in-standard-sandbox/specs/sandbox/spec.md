# Sandbox

## ADDED Requirements

### Requirement: Standard hides credentials and sibling repositories

A local `standard` sandbox with worktree file access SHALL hide, from its
read-only `$HOME`, the well-known credential locations that exist (including
`~/.aws`, `~/.azure`, `~/.config/gcloud`, `~/.kube`, `~/.docker/config.json`,
`~/.netrc`, `~/.git-credentials`, `~/.config/gh`, `~/.secrets`, gpg private
keys, keyrings and browser profiles), every `~/.ssh` entry other than
`known_hosts`, `known_hosts.old`, `config`, `authorized_keys` and `*.pub`, and
every git repository that is not dot-named and sits in the parent directory of
the worktree or of its main checkout. The worktree, its main checkout and its
git common dir SHALL stay visible. bwrap and local podman/docker SHALL mask a
hidden directory with an empty tmpfs and a hidden file with a read-only
`/dev/null` bind wherever a bind exposes it; systemd SHALL make an expressible
hidden path inaccessible unless that would hide the worktree or a mount. A
hidden path at or above an explicit sandbox mount destination SHALL NOT be
masked. The `standard` profile SHALL NOT bind the link targets of `~/.ssh`
identity keys. The `sealed` profiles are unchanged. On macOS, it SHALL also
hide existing `~/Library/Keychains`, Cookies, Safari, Mail, Messages,
Calendars, AddressBook, browser profile, Safari container, password-manager,
GitHub CLI and Docker support paths. It SHALL hide existing 1Password group
containers whose names end in `.com.1password`, scanning at most 4096
directory entries and skipping symlinks. These additional paths SHALL NOT be
hidden on Linux.

The resolver SHALL preserve hidden host paths as native paths without lossy
text conversion. If a hidden path contains non-UTF-8 bytes that backend
arguments cannot represent losslessly, the sandbox launch SHALL be refused
rather than leave that path visible.
The standard profile SHALL also hide existing `$XDG_STATE_HOME/thegn` and
`$XDG_DATA_HOME/thegn` roots and their top-level entries. Entries under
`accounts/<provider>/<account>` and `lead-harness/<id>` SHALL be hidden at the
levels needed to preserve siblings when an explicit mount is honoured.

#### Scenario: macOS Library credentials are hidden

- **WHEN** a macOS standard pane has Library credential paths and a matching
  1Password group container
- **THEN** those existing paths are hidden, including paths containing spaces

#### Scenario: macOS Library paths do not affect Linux

- **WHEN** the same Library paths exist on Linux
- **THEN** the macOS-specific paths are not added to the hidden list

#### Scenario: Credentials are unreadable in a standard bwrap pane

- **WHEN** a standard bwrap pane runs with `~/.aws/credentials`,
  `~/.netrc` and `~/.ssh/id_ed25519` present on the host
- **THEN** the pane sees an empty `~/.aws`, an empty `~/.netrc` and an empty
  `~/.ssh/id_ed25519`, while `~/.ssh/known_hosts` and `~/.ssh/config` stay
  readable

#### Scenario: Sibling repositories are hidden

- **WHEN** a standard pane opens a linked worktree whose main checkout sits
  beside other repositories
- **THEN** those repositories and the other worktrees beside this one appear
  empty, while this worktree and the main checkout's git dir stay usable

#### Scenario: Non-UTF-8 hidden paths are not exposed

- **WHEN** a sibling repository or a hidden path under a non-UTF-8 home has a
  name that is not valid UTF-8
- **THEN** the resolver preserves its native path and masks it, or refuses the
  launch if the backend cannot express that path losslessly

#### Scenario: An explicit mount wins

- **WHEN** a bundle identity mounts `~/.config/gh` into a standard pane
- **THEN** that directory is not masked

#### Scenario: thegn state is hidden while a managed account mount stays visible

- **WHEN** a standard pane explicitly mounts
  `$XDG_STATE_HOME/thegn/accounts/claude/work`
- **THEN** that account mount stays visible, its sibling account directories
  remain hidden, and unrelated state such as `thegn.db` is hidden

### Requirement: Standard keeps agent settings read-only

A non-sealed sandbox SHALL NOT carve a coding agent's config dir
(`~/.claude`, `~/.codex`, or the env-selected `CLAUDE_CONFIG_DIR` /
`CODEX_HOME`) read-write as a whole. It SHALL carve read-write only the
existing runtime-state entries the agent writes (for Claude Code: `projects`,
`todos`, `sessions`, `session-env`, `shell-snapshots`, `statsig`, `ide`,
`debug`, `file-history`, `plans`, `logs`, `history.jsonl`; for Codex:
`sessions`, `archived_sessions`, `log`, `shell_snapshots`, `history.jsonl`)
and the provider's login file. Settings, hooks, plugins, skills and installed
binaries in the dir SHALL stay read-only.

#### Scenario: A pane cannot rewrite agent settings

- **WHEN** a process in a standard pane writes `~/.claude/settings.json`
- **THEN** the write fails, while a write under `~/.claude/todos` succeeds

### Requirement: The profile explanation states what standard protects

The first-run sandbox step and the new-worktree dialog SHALL state that
`standard` hides credential files and sibling repositories and keeps agent
settings read-only, and that it does not stop a hostile agent because the rest
of home is readable and the network is open.

#### Scenario: The dialog explains standard

- **WHEN** the user selects `standard` in the new-worktree dialog or the
  first-run sandbox step
- **THEN** the panel names what is hidden and says it is not a boundary
  against a hostile agent
