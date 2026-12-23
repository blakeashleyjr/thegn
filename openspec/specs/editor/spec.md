# editor Specification

## Purpose

The editor seam (`thegn_core::editor`) is how every "open this file in the user's editor" path — panel keys, drawer commands, git after-actions, test/problem/symbol jumps, `thegn config edit` — resolves _which_ editor, _what shell line_ opens the file at a line/column in that program's own syntax, and _where_ it runs (a center pane for terminal editors, a detached window for GUI ones). One ladder, one program table, one placement decision, probed by `thegn doctor`.

## Requirements

### Requirement: Editor resolution ladder

The system SHALL resolve the user's editor through `thegn_core::editor::editor_for`, trying in order: a non-empty `[editor] command` template; a concrete `[[tools]] editor` command (with a legacy trailing ` .` stripped and `${…}`-style env-default commands skipped); `$VISUAL`; `$EDITOR`; and finally `vi`.

#### Scenario: Template wins over everything

- WHEN `[editor] command = "myed --file {path} --at {line}"` is set and `$EDITOR` is also set
- THEN `editor_for(cfg).open(req)` renders the template with the request's path (shell-quoted), line and column, and reports id `template`

#### Scenario: Unconfigured user falls through to the environment

- WHEN `[editor] command` is empty and `[[tools]] editor` is the legacy `${EDITOR:-vi} .` default
- THEN the ladder skips both layers and uses `$VISUAL`, then `$EDITOR`, then `vi`

### Requirement: Program-aware launch lines

The system SHALL compose the launch line using the target program's own line-jump syntax from one program table (`program_profile`): `+N` for the vi/emacs family, `file:N[:M]` for helix/zed/sublime/kakoune, `-g file:N[:M]` for the VS Code family, `--line N` for kate/gedit/JetBrains launchers, and no jump for unknown programs. Paths SHALL be shell-quoted via `sh_quote`; on Unix a non-UTF-8 path SHALL preserve its exact OS bytes as one shell argument, including spaces, glob characters, and trailing newlines, with no word splitting or glob expansion. A legacy (non-worktree-validated) request path that starts with `-` SHALL be anchored as `./<path>` so the program cannot read it as an option; quoting alone stops shell injection, not option injection. When the logical Emacs provider is selected with `[editor] provider = "emacs"`, columns at the handoff seam are 1-based and SHALL reach Emacs's `+LINE:COLUMN` unchanged, since Emacs reads that column as 1-based too.

#### Scenario: Line jump follows the program

- WHEN the resolved program is `hx` and the request has line 3
- THEN the command is `hx <path>:3` (quoted only when the target needs it), and for `vim` it is `vim +3 <path>`

#### Scenario: A dash-leading legacy path is not an option

- WHEN a legacy open request names the relative path `-c:!touch x` with line 3 and the program is `vim`
- THEN the command is `vim +3 './-c:!touch x'`

#### Scenario: Legacy shell launch preserves non-UTF-8 path bytes

- **WHEN** a legacy shell launch targets a non-UTF-8 Unix path containing
  spaces, glob metacharacters, or trailing newlines
- **THEN** the shell receives the path plus its optional position suffix as a
  single argument whose bytes match the exact OS path

### Requirement: Placement per program, overridable

`Editor::open` SHALL return a placement — `Pane` for terminal editors,
`External` for windowed editors per the program table when
`[editor] open_in = "auto"` — and `open_in = "pane"` or `"external"` SHALL
force the placement. The host SHALL honour it: `Pane` opens a center tab (or
split), `External` spawns the command detached and reaped with stdin, stdout
and stderr disconnected, leaving no dead pane.

#### Scenario: Windowed editor detaches

- WHEN `$EDITOR` resolves to `code` with `open_in = "auto"` and a panel "open in editor" action fires
- THEN the launch is spawned via `spawn_detached_reaped` with stdin, stdout and stderr disconnected
- AND no center tab is created

### Requirement: Editor config and env knobs

The config SHALL expose `[editor] command` and `[editor] open_in` (`auto`/`pane`/`external`, with `terminal` and `detached`/`gui` accepted as aliases), overridable via `THEGN_EDITOR_COMMAND` and `THEGN_EDITOR_OPEN_IN`.

#### Scenario: Env overlay

- WHEN `THEGN_EDITOR_COMMAND=hx {path}` and `THEGN_EDITOR_OPEN_IN=external` are set
- THEN the loaded config's `editor.command` and `editor.open_in` reflect them

### Requirement: One host chokepoint

Every host "open in editor" path (panel keys, drawer command, git after-actions, test/problem/symbol jumps, `thegn config edit`) SHALL obtain its command through the editor seam (`panel_util::open_editor` / `editor_open_command` in the compositor; `editor_for` in the CLI). `util::editor()` SHALL NOT exist.

#### Scenario: CLI config edit uses the ladder

- WHEN `thegn config edit` runs with `[editor] command` set
- THEN the template — not `$EDITOR` — opens the config file

#### Scenario: Config edit refuses a non-UTF-8 path

- WHEN `thegn --config <path> config edit` receives a path that is not valid
  UTF-8
- THEN it exits with an actionable refusal before seeding the file or launching
  an editor

### Requirement: Editor targets include projects and source positions

The editor seam SHALL accept a project root, a file, or a file with optional
line and column. Project opens SHALL use each editor profile's project launch
form; terminal editors SHALL retain pane placement with the project root as
their working directory.

#### Scenario: Open a project in a GUI editor

- **WHEN** a worktree project target is opened with a GUI editor profile
- **THEN** the resolved launch receives the quoted worktree root and uses
  external placement

#### Scenario: Open a source position

- **WHEN** a file target includes line and column
- **THEN** the editor profile receives the position through its supported argv
  form without shell interpolation

### Requirement: All UI handoffs use the editor provider seam

Sidebar, diff, pull-request, and palette editor actions SHALL resolve and launch
through the same editor provider seam, honoring configured resolution and
external-versus-pane placement.

#### Scenario: A sidebar project handoff honors an override

- **WHEN** the targeted worktree has an editor override
- **THEN** the shared provider opens that worktree with the override rather than
  a UI-specific default
