# Keybindings

## Purpose

Every thegn action is reachable through a rebindable keymap registry that
supports modal keymaps, a leader/prefix layer, and chorded sequences. Bindings
layer from presets through user, profile, and workspace overrides; conflicts are
detected at load; and pending sequences surface which-key hints.

## Requirements

### Requirement: All actions are rebindable through the keymap registry

Every bound action SHALL be rebindable through the keymap registry, which MUST support modal keymaps, a leader/prefix layer, and chorded/sequence bindings.

#### Scenario: Rebind an action

- **WHEN** the user binds a key to an action in config
- **THEN** that key invokes the action

#### Scenario: Chord sequence fires

- **WHEN** the user types a configured multi-key sequence
- **THEN** the sequence matcher resolves it to its action

### Requirement: Conflicts are detected at load

The keymap SHALL detect binding conflicts when configuration is loaded.

#### Scenario: Two bindings collide

- **WHEN** configuration binds the same key to two actions
- **THEN** the conflict is detected at load

### Requirement: Bindings layer from presets through workspace overrides

Bindings SHALL layer in order — preset (IDE/vim/emacs) → user `[keybinds]` → per-profile → per-workspace — so that more specific layers win, and a first-launch picker MAY choose a preset that persists.

#### Scenario: Per-workspace override wins

- **WHEN** a workspace defines a keybind that differs from the user default
- **THEN** the workspace binding takes effect in that workspace

### Requirement: Repo-root bindings are restricted as untrusted input

Repo-root `.thegn.*` keybinds SHALL be treated as untrusted. They MUST NOT
bind actions that can mutate user state or contact remotes, including pushing,
pulling, fetching, merge-queue operations, quitting, detaching, locking the
keymap, synchronizing panes, closing tabs or panes, deleting a workspace or
worktree, rolling back changes, or sharing a worktree port. Other repo
bindings MUST begin with a modifier or use Space as a multi-key leader. Each
ignored binding MUST produce a user-visible warning, and rejected repo
bindings MUST NOT remove bindings from trusted layers.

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
- **THEN** the repo binding is ignored, the key reaches normal input handling,
  and any trusted binding for that action remains active

#### Scenario: Ignored bindings are visible without diagnostic logging

- **WHEN** an unsafe repo binding is rejected at startup, workspace switch or
  config reload while host logging is disabled
- **THEN** the host status line displays which binding was ignored

#### Scenario: Keybinding inspection uses the host policy

- **WHEN** a repo `.thegn.toml` contains a rejected binding
- **THEN** `thegn keys list`, `thegn keys validate` and workspace hints resolve
  the same filtered layers as the host keymap

#### Scenario: Inspection surfaces see the same layers as the host

- **WHEN** the active profile's `[profiles.<name>.keybinds]` rebinds an action
- **THEN** the hint strip, cheatsheet, `thegn keys list` and `thegn keys validate` show that chord and report the conflicts it creates, applying the layers in the same order as the host keymap
- **AND** `leader` and `space` are one key in both, so `Ctrl leader` collides with `Ctrl Space`

#### Scenario: Host-only actions show every default chord

- **WHEN** a host-only action declares multiple default chords and has no configured override
- **THEN** `thegn keys list` and the generated keybindings help page show every default chord
- **AND** a configured override replaces the defaults with its effective chord

#### Scenario: IDE presets map palette and search shortcuts

- **WHEN** the `vscode` keymap preset is active
- **THEN** `Ctrl-p` opens the command palette in file-path mode and `Ctrl-Shift-f` opens it in file-contents mode

- **WHEN** the `jetbrains` keymap preset is active
- **THEN** `Ctrl-Shift-f` opens Search & Replace and `Ctrl-e` opens the command palette, which shows recent files when available

#### Scenario: Which-key hint for a pending sequence

- **WHEN** a partial sequence has been typed
- **THEN** the possible continuations are surfaced as which-key hints

### Requirement: The action registry is complete

Every `Action` variant's `key()` id SHALL have an `ActionSpec` (label, hint, default chords, palette flag, search keywords), `Action::from_key(key())` SHALL return the same action, and every declared default chord SHALL dispatch that action through a fresh default keymap. Parametric families (`summon-*`, `custom-action`) are the only sentinels exempt from the spec requirement.

#### Scenario: Variant without a spec

- **WHEN** an `Action` variant is added with a `key()` arm but no `ActionSpec`
- **THEN** `every_action_key_has_a_spec_and_round_trips` fails naming the id

#### Scenario: Spec chord disagrees with the keymap

- **WHEN** a spec declares a default chord the default keymap binds to a different action
- **THEN** `declared_default_chords_actually_dispatch` fails

### Requirement: Keyboard diagnostics omit input and action payloads

Keyboard diagnostics SHALL omit character values and arbitrary action payloads
under all supported log levels. Diagnostics MAY retain safe key classes,
modifier bits, and match outcomes without changing dispatched or forwarded input.

#### Scenario: Printable input under global debug or trace logging

- **WHEN** a character is forwarded to a child while broad diagnostics are enabled
- **THEN** neither the raw nor normalized character appears in the diagnostic

#### Scenario: A configured custom action matches

- **WHEN** an input event resolves to an action carrying a custom payload
- **THEN** the log reports a match without serializing the action payload
