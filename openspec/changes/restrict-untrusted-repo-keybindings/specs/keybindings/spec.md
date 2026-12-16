## ADDED Requirements

### Requirement: Repo-root bindings are restricted as untrusted input

Repo-root `.thegn.*` keybinds SHALL be treated as untrusted. They MUST NOT
bind actions that can mutate user state or contact remotes, including pushing,
pulling, fetching, merge-queue operations, quitting, detaching, locking the
keymap, synchronizing panes, closing tabs or panes, deleting a workspace or
worktree, rolling back changes, or sharing a worktree port. Other repo
bindings MUST begin with a modifier or use Space as a multi-key leader. Each
ignored binding MUST produce a user-visible warning, and rejected repo
bindings MUST NOT remove bindings from trusted layers. Key inspection MUST use
the same filtered layers as the host keymap.

#### Scenario: Repo overlay cannot bind Enter to push

- **WHEN** a repo `.thegn.toml` binds `git-push = "Enter"`
- **THEN** the host keymap does not bind Enter to push and warns that the repo
  binding was ignored

#### Scenario: Prohibited action stays blocked on a modified chord

- **WHEN** a repo `.thegn.toml` binds a prohibited action to a modified chord
- **THEN** the repo binding is ignored and any trusted binding for that action
  remains active

#### Scenario: Permitted action cannot claim ordinary terminal input

- **WHEN** a repo `.thegn.toml` binds an otherwise permitted action to a bare
  key such as Enter or a plain letter
- **THEN** the repo binding is ignored and any trusted binding for that action
  remains active

#### Scenario: Ignored bindings are visible without diagnostic logging

- **WHEN** an unsafe repo binding is rejected at startup, workspace switch or
  config reload while host logging is disabled
- **THEN** the host status line displays which binding was ignored

#### Scenario: Key inspection uses the filtered layers

- **WHEN** a repo `.thegn.toml` contains a rejected binding
- **THEN** `thegn keys list`, `thegn keys validate` and workspace hints resolve
  the same filtered layers as the host keymap
