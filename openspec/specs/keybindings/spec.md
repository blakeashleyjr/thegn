# Keybindings

## Purpose

Every thegn action is reachable through a rebindable keymap registry that
supports modal keymaps, a leader/prefix layer, and chorded sequences. Bindings
layer from presets through user, profile, and workspace overrides; conflicts are
detected at load; and pending sequences surface which-key hints. Repo overlays
are the highest layer but are constrained as untrusted input.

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

#### Scenario: Reserved terminal chords and first strokes

- **WHEN** configuration binds `Ctrl c`, `Ctrl d` or `Ctrl z`, or a sequence
  whose first stroke is one of them such as `Ctrl c Ctrl x`
- **THEN** `thegn keys validate` fails and startup reports a reserved-chord
  conflict naming the binding
- **AND** a reserved chord only in a continuation (`Ctrl x Ctrl c`) or a longer
  chord that merely shares its first letter (`Ctrl Alt c`) is not a conflict

### Requirement: Bindings layer from presets through workspace overrides

Bindings SHALL layer in order — preset (IDE/vim/emacs) → profile → user
`[keybinds]` → per-workspace → repo-root overlay — so that more specific
layers win, and a first-launch picker MAY choose a preset that persists. Repo
overlays MUST NOT bind sensitive actions and MUST use a modifier or leader for
other actions.

#### Scenario: Per-workspace override wins

- **WHEN** a workspace defines a keybind that differs from the user default
- **THEN** the workspace binding takes effect in that workspace

#### Scenario: Inspection surfaces see the same layers as the host

- **WHEN** the active profile's `[profiles.<name>.keybinds]` rebinds an action
- **THEN** the hint strip, cheatsheet, `thegn keys list` and `thegn keys validate` show that chord and report the conflicts it creates, applying the layers in the same order as the host keymap
- **AND** `leader` and `space` are one key in both, so `Ctrl leader` collides with `Ctrl Space`
- **AND** named-key aliases such as `f1`/`F01` and `esc`/`Escape` resolve to one key in both, so a conflict between them is reported
- **AND** dashed punctuation bindings such as `Alt-/` and `Ctrl-Alt--` parse to the same chord in both

#### Scenario: Legacy and canonical project action spellings fold into one global row

- **WHEN** `new-workspace` or `switch-workspace` is rebound or inspected through either its legacy id or its canonical host id (`new-project`, `switch-project`)
- **THEN** `thegn keys list` and the generated keybindings help page show one global builtin row under the canonical id with the effective chord
- **AND** a configured `[[actions]]` entry sharing that canonical name stays a separate row with a distinct displayed id while its configured name still drives dispatch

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
- **AND** the plain popup footer and pending-prefix status advertise `/` as the
  filter shortcut only when an unmodified `/` is not a bound continuation

#### Scenario: A bound slash continuation takes precedence

- **WHEN** a pending sequence has a continuation bound to a slash key and that
  exact key (including modifiers) is pressed
- **THEN** the continuation runs instead of opening the filter or being ignored
- **AND** a slash event that differs only by modifiers still opens the filter

#### Scenario: Enter runs the selected filter row

- **WHEN** the which-key filter is open and a row is selected
- **THEN** `Enter` runs that row
- **AND** the plain popup, which has no selection, does not advertise `Enter` as
  a run key

### Requirement: A mismatching key is retried as fresh input

When a key does not continue a pending sequence, the keymap MUST retry that
key as fresh input after abandoning the pending sequence. A valid continuation
of the pending sequence MUST still take precedence. The fresh input MAY fire a
binding or begin another sequence; when it has no fresh match, it MUST fall
through to the focused pane.

#### Scenario: A mismatch invokes a fresh binding or prefix

- **WHEN** a pending sequence receives a key that does not continue it
- **THEN** the pending sequence is abandoned and the key is matched from the
  start of the keymap
- **AND** a fresh binding fires or a fresh prefix becomes pending
- **AND** the key falls through to the focused pane if it has no fresh match

### Requirement: The action registry is complete

Every `Action` variant's `key()` id SHALL have an `ActionSpec` (label, hint, default chords, palette flag, search keywords), `Action::from_key(key())` SHALL return the same action, and every declared default chord SHALL dispatch that action through a fresh default keymap. Parametric families (`summon-*`, `custom-action`) are the only sentinels exempt from the spec requirement.

#### Scenario: Variant without a spec

- **WHEN** an `Action` variant is added with a `key()` arm but no `ActionSpec`
- **THEN** `every_action_key_has_a_spec_and_round_trips` fails naming the id

#### Scenario: Spec chord disagrees with the keymap

- **WHEN** a spec declares a default chord the default keymap binds to a different action
- **THEN** `declared_default_chords_actually_dispatch` fails

#### Scenario: GUI default disagrees with the TUI without an exception

- **WHEN** a GUI default chord fires a different action from the TUI default
  and the pair has no allow-list entry
- **THEN** `the_gui_defaults_match_the_tui_defaults_or_are_allow_listed` fails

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

### Requirement: Custom action dispatch

Configured `[[actions]]` shell actions SHALL run as detached commands with
stdin, stdout and stderr disconnected from the terminal UI. They SHALL NOT
expose pane placement or close-on-exit options.

#### Scenario: A custom shell action runs

- **WHEN** a configured `[[actions]]` shell action is invoked
- **THEN** the host runs it as a detached command with stdin, stdout and stderr
  disconnected from the terminal UI
- **AND** the action configuration does not expose pane placement or
  close-on-exit options
