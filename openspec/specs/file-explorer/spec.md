# File Explorer

## Purpose

thegn provides per-worktree file browsing, preview, and search through a yazi
drawer carved into the chrome as a reserved, focusable panel, plus project-wide
fuzzy find and ripgrep search. File-management actions run from the tree, and the
external file tools are memory-capped so a runaway preview process cannot take
down the terminal.

## Requirements

### Requirement: Yazi drawer is a reserved focusable panel

The file drawer SHALL be a reserved chrome region (a focusable `Drawer` zone) toggled by a keybind, sized as part of layout computation, with its open/closed state persisted per worktree. The drawer SHALL run the configured file-manager provider (yazi by default), and the drawer's pooling, prewarm, layout, per-worktree open flags, and containment MUST behave identically for every provider kind.

#### Scenario: Toggle the drawer

- **WHEN** the user toggles the file drawer
- **THEN** a reserved drawer region opens, is focusable, and its state is
  remembered for that worktree

#### Scenario: A swapped manager keeps the drawer chrome behavior

- **WHEN** `[drawer] kind = "custom"` selects a non-yazi manager and the user
  toggles, hides, and re-shows the drawer
- **THEN** the pool/prewarm, per-worktree open flag, and layout behave exactly
  as with yazi, and the host toggle keybind closes the drawer without any
  manager cooperation

### Requirement: Project search and fuzzy file find

The explorer SHALL provide fuzzy file finding and ripgrep project search scoped to the workspace.

#### Scenario: Ripgrep project search

- **WHEN** the user runs a project content search
- **THEN** ripgrep results across the worktree are returned

### Requirement: File management from the tree

The drawer SHALL support new/rename/delete (delete with confirmation) and show file-type icons and git/VCS-status colors.

#### Scenario: Delete asks first

- **WHEN** the user deletes a file from the tree
- **THEN** a confirmation is required before the file is removed

### Requirement: File tools are memory-capped

External file/preview tool processes launched by the drawer SHALL run under a memory cap so a runaway tool cannot OOM the terminal.

#### Scenario: Runaway preview is contained

- **WHEN** a launched file tool exceeds its memory cap
- **THEN** it is constrained by the cap rather than exhausting host memory

### Requirement: Document viewers in the preview pane

The preview pane SHALL render Mermaid diagrams, PDF documents, CSV files as a
table, and Jupyter notebooks as additional content-type routes on the existing
preview seam, reusing the tree-sitter text route and the kitty graphics route,
and MUST fall back to a text representation when the terminal lacks kitty
graphics support. All document parsing and rasterization runs off the event
loop, and these viewers depend on no AI/agent layer.

External document renderers SHALL receive a synthetic home and staging-local
Puppeteer cache path. Host `PUPPETEER_CACHE_DIR` and
`PUPPETEER_EXECUTABLE_PATH` values MUST NOT be passed to renderer processes.
PDF and Mermaid renderers MUST receive only a private staged input, and MUST
run with a minimal environment, no network, a read-only host runtime, and
writes confined to the private staging directory. The host home and runtime
socket tree MUST be hidden. Renderer binaries shadowed by the previewed
repository MUST be refused. When the containment profile is unavailable, the
renderer MUST NOT run and the preview MUST show a safe text fallback with an
explicit containment-unavailable state on every platform. A timed-out
containment probe MAY be retried by a later preview, while a second renderer
attempt in the same PDF preview reuses that timeout outcome.

#### Scenario: CSV renders as a table

- **WHEN** the user previews a `.csv` file
- **THEN** the preview pane shows the data as a bounded, scrollable table of rows
  and columns

#### Scenario: CSV rows end at LF, CRLF, or a lone CR

- **WHEN** the user previews a `.csv` file whose rows are separated by LF, CRLF,
  or a lone CR
- **THEN** each terminator ends a row, including an empty CR-delimited row, and
  a CR inside a quoted field remains data

#### Scenario: CSV at the exact row cap is complete

- **WHEN** a CSV contains exactly the preview row limit and no later row,
  whether the last row ends with LF, CRLF, a lone CR, or no terminator
- **THEN** the preview shows every row without a truncation indicator

#### Scenario: CSV past the row cap is truncated

- **WHEN** a CSV contains more than the preview row limit, including when the
  only row past the limit is an empty row terminated by a lone CR
- **THEN** the preview shows the first limit rows with a truncation indicator

#### Scenario: Mermaid renders via the graphics path on a capable terminal

- **WHEN** the user previews a Mermaid document on a terminal that supports kitty
  graphics and a usable contained Mermaid renderer is available
- **THEN** the rendered diagram is shown through the graphics preview path

#### Scenario: Mermaid safely falls back when contained rendering is unavailable

- **WHEN** the user previews a Mermaid document and no usable contained renderer
  is available
- **THEN** the preview shows its source with the renderer refusal reason

#### Scenario: PDF falls back to text without graphics support

- **WHEN** the user previews a PDF on a terminal with no kitty graphics support
- **THEN** the preview pane shows an extracted-text representation instead of
  failing

#### Scenario: PDF renders through graphics with usable containment

- **WHEN** the user previews a PDF on a graphics-capable terminal and a usable
  contained PDF renderer is available
- **THEN** the first page is shown through the graphics preview path

#### Scenario: PDF preserves a containment refusal in its text fallback

- **WHEN** the user previews a PDF and no usable contained renderer is
  available
- **THEN** the preview shows extracted text with the renderer refusal reason,
  or the refusal reason alone when text extraction is unavailable

#### Scenario: Jupyter notebook renders cells in order

- **WHEN** the user previews a `.ipynb` notebook
- **THEN** its cells render in order with code cells highlighted, markdown cells
  shown as text, and image outputs noted for the graphics path

#### Scenario: Word documents fall back to bounded extracted text

- **WHEN** the user previews a `.docx` file
- **THEN** the preview pane shows extracted document paragraphs within its
  line and character limits, or a clear unavailable message when extraction
  cannot proceed

#### Scenario: Word alternate content does not duplicate or hide text

- **WHEN** a `.docx` document repeats a text box under `mc:Choice` and
  `mc:Fallback`, or has a choice with no extractable text
- **THEN** repeated text is shown once, while a textless choice falls back to
  the text in `mc:Fallback`

#### Scenario: Word nonbreaking hyphens remain visible

- **WHEN** a `.docx` run contains `<w:noBreakHyphen/>`
- **THEN** the extracted preview text shows it as `-`

#### Scenario: Archives fall back to a bounded entry listing

- **WHEN** the user previews a zip-based or tar archive
- **THEN** the preview pane shows a bounded list of sanitized entry names and
  sizes and indicates when the listing is truncated; a corrupt archive shows
  an unavailable note followed by a bounded hex prefix

#### Scenario: Unsupported binary files fall back to hex

- **WHEN** the user previews an unrecognized binary file
- **THEN** the preview pane shows a hex dump of its bounded prefix instead of
  reporting that the file is unpreviewable

### Requirement: Dragging a file inserts a context-safe payload

Dragging a file row SHALL insert a shell-quoted repo-relative path into a
terminal pane. Paths containing control characters SHALL be refused, and a
click without pointer movement SHALL remain a row selection. A relative
Markdown link SHALL be inserted into a Markdown editor when its UI-tracked
document is compatible at release time; read-only previews and incompatible
editors SHALL have no insertion affordance.

#### Scenario: Drop a file on a terminal pane

- **WHEN** the user drags a file row onto a terminal pane
- **THEN** its shell-safe path is pasted without being executed

#### Scenario: Drop a file on a Markdown editor

- **WHEN** the user drags a file row onto a Markdown-compatible editor
- **THEN** a link with a literal-text-escaped basename and a path relative to
  the receiving document is pasted without being executed

### Requirement: The file manager is a provider seam

The drawer's file manager SHALL be a provider seam (`thegn_core::seam`
pattern): an object-safe sync `FileManager` trait resolved by a
`[drawer] kind` `config_enum!` — `yazi` (default, implemented), `custom`
(implemented: runs `[drawer] command` with no integration caps), with
unimplemented kinds marked `reserved` and rejected by
`thegn config validate --strict`. A caps struct MUST declare each optional
integration (git-status linemode, accent theming, drawer control channel,
private config isolation, image-preview policy), and integrations MUST be
attempted only when their caps bit is set. A non-empty `[drawer] command` with
`kind` unset MUST resolve to `custom` so existing configs keep today's
behavior. Lenient config load keeps a reserved `[drawer] kind` and surfaces a
reserved-kind diagnostic from the provider probe; at runtime a reserved kind
with a nonblank `[drawer] command` SHALL resolve to `custom` (the command is
whitespace-split into argv, with no yazi config seeding, theming, or
control-channel scanning), while a reserved kind with an absent or blank
command SHALL fall back to `yazi`.

#### Scenario: Swapping to a custom manager degrades cleanly

- **WHEN** `[drawer] command = "lf"` is set with no `kind`
- **THEN** the drawer spawns `lf` in the worktree as a plain contained PTY,
  and no yazi config seeding, theming, or control-byte scanning is attempted

#### Scenario: A reserved kind with a command runs as custom

- **WHEN** a config sets `[drawer] kind = "lf"` and `command = "lf -x"`
- **THEN** the runtime selects the capless `custom` provider, splitting the
  command into argv and skipping yazi config seeding and control-channel
  scanning, while strict validation still rejects `lf` as reserved and the
  provider probe still reports the reserved-kind diagnostic

#### Scenario: A reserved kind without a command falls back to yazi

- **WHEN** a config sets `[drawer] kind = "lf"` with no command
- **THEN** the runtime selects the default `yazi` provider, while strict
  validation rejects `lf` as reserved and the provider probe still reports the
  reserved-kind diagnostic

#### Scenario: A reserved kind is rejected under strict validation

- **WHEN** a config sets `[drawer] kind = "lf"` and
  `thegn config validate --strict` runs
- **THEN** validation fails naming `lf` as reserved (accepted but not
  implemented in this build)

### Requirement: Vendor specifics stay inside the provider implementation

All yazi-specific behavior — `YAZI_CONFIG_HOME` seeding, managed
image-preview/git-status blocks, the vendored `git.yazi` and drawer-control
plugins, `THEGN_YAZI_BIN` resolution — SHALL live only in the yazi
implementation module. Generic drawer code (pool, prewarm, flags, layout,
containment, PTY drain) MUST NOT reference yazi symbols, and drawer control
commands MUST be decoded through the seam's `control` operation only for
providers whose caps declare a control channel. Integration-only `[drawer]`
keys (`config_home`, `image_previews`, `git_status`) MUST be inert for
providers without the corresponding caps.

#### Scenario: Control bytes from a capless manager are ignored

- **WHEN** a `custom` manager writes an `OSC 5379;close` sequence on its PTY
- **THEN** the host does not scan or dispatch it, and the drawer stays open
  until a host keybind closes it

#### Scenario: Yazi keeps its full integration

- **WHEN** the default yazi kind opens the drawer
- **THEN** the private config is prepared, the accent theme regenerated, git
  status and control plugins active — identical to the pre-seam behavior

### Requirement: Drawer control messages survive PTY read boundaries and exact paths

The host SHALL decode the drawer control channel as a stream per visible drawer
pane. Bytes from an unterminated `ESC ]` MUST be carried into the next PTY read
up to 12,352 wire bytes, enough for a 4 KiB native path encoded at three bytes
per byte plus the OSC framing. A fresh `ESC` interrupts an unterminated OSC and
starts a new escape sequence. Each complete command in a read MUST be yielded
once and in order. Carry MUST be cleared when the drawer is hidden or restored.
The versioned `editor;v1;` payload SHALL be percent-encoded path bytes; the host
MUST decode it byte-exact to a path and open that exact path. It MUST reject
legacy unversioned editor frames, relative paths, malformed escapes, embedded
NULs and raw control bytes instead of opening a guessed path.

#### Scenario: A close message split across two reads

- **WHEN** yazi's `ESC ] 5379;close BEL` arrives as `ESC ] 5379;cl` in one PTY
  read and `ose BEL` in the next
- **THEN** the drawer closes once

#### Scenario: A filename with non-UTF-8 or terminator bytes

- **WHEN** the hovered file's name holds a non-UTF-8 byte, a `BEL` or `ESC \`
- **THEN** the plugin percent-encodes those bytes, the host decodes and opens
  the exact path, and no truncated or substituted path is opened

### Requirement: The drawer file manager reports a probe

The selected file-manager provider SHALL report a `ProbeReport` in
`thegn doctor` — kind, binary availability, config-home mode, and caps — using
a cheap offline probe (binary resolution and config checks only).

#### Scenario: A missing manager binary is diagnosed

- **WHEN** `[drawer] kind = "custom"` names a binary not on PATH and
  `thegn doctor` runs
- **THEN** the drawer provider row reports `unavailable` naming the missing
  binary, and no drawer spawn is attempted until it resolves
