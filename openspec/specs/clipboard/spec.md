# clipboard Specification

## Purpose

TBD - created by archiving change add-remote-image-paste. Update Purpose after archive.

## Requirements

### Requirement: Copy selection and pane contents have separate actions

`copy-selection` SHALL copy a saved or live selection belonging to the focused
pane and SHALL report “Nothing selected” without copying when none exists.
`copy-pane` SHALL ignore selections and copy the whole pane. Its
`[clipboard] copy_pane` setting SHALL select `screen` (default) or `scrollback`.
Scrollback copies SHALL include retained history and the live screen, and SHALL
be refused when larger than `MAX_PAYLOAD_BYTES`. The selection highlight SHALL
clear after either action, and any other keypress SHALL continue to clear it
before the key action runs, except `n`/`N` during an active search walk, which
SHALL move the highlight to the next or previous search hit.
An oversized copy request SHALL supersede pending and in-flight native
clipboard work, and its refusal SHALL remain the reported outcome if older
work completes afterward.

When the compositor enables mouse reporting, it SHALL enable XTSHIFTESCAPE so
terminals that support the mode, including Ghostty, pass Shift-modified mouse
events to host selection handling. It SHALL reset XTSHIFTESCAPE during normal
and panic teardown. Kitty and WezTerm require their respective mouse reporting
configuration to pass Shift-drag through: grabbed Shift+left mouse mappings in
kitty and a non-Shift `bypass_mouse_reporting_modifiers` value in WezTerm. A
Shift drag over a mouse-reporting pane SHALL select pane text instead of being
forwarded to the pane application when the outer terminal passes the gesture
through.

#### Scenario: Shift drag selects text in a mouse-aware pane

- **WHEN** the user Shift-drags inside a pane whose application requested mouse
  reporting and the outer terminal supports or is configured to pass the
  gesture through
- **THEN** the host creates or extends its pane text selection

#### Scenario: Shift escape mode is restored at exit

- **WHEN** the compositor starts and later exits, including through panic
  restoration
- **THEN** it emits `CSI > 1 s` on startup and `CSI > 0 s` on teardown

#### Scenario: Repair terminal copy binding after confirmation

- **WHEN** doctor identifies Ghostty, kitty, or WezTerm and the user confirms
  `thegn doctor --fix-terminal`
- **THEN** it appends a binding that copies a terminal selection and passes
  Ctrl+Shift+C through when the terminal selection is empty

#### Scenario: Copy a selected range with a key binding

- **WHEN** the user selects text in the focused pane and invokes `copy-selection`
- **THEN** the selected text is sent through the normal copy destinations,
  including OSC 52, the system clipboard, and the default register

#### Scenario: Copy the visible screen independent of selection

- **WHEN** the user invokes `copy-pane` while a selection exists
- **THEN** the pane's visible screen is sent through the normal copy destinations

#### Scenario: Copy selection with no selection

- **WHEN** the user invokes `copy-selection` without a focused-pane selection
- **THEN** no copy occurs and the status reports “nothing selected”

#### Scenario: Copy the configured scrollback scope

- **WHEN** `[clipboard] copy_pane` is `scrollback` and the user invokes `copy-pane`
- **THEN** retained history and the live screen are sent through the normal copy destinations

#### Scenario: Refuse scrollback larger than the clipboard limit

- **WHEN** the configured scrollback copy exceeds `MAX_PAYLOAD_BYTES`
- **THEN** no copy occurs and the status reports the size refusal

#### Scenario: Copy the highlighted text after output

- **WHEN** a released selection is still highlighted, output scrolls the pane
  and the user invokes `copy-selection`
- **THEN** the text that was selected is copied

### Requirement: A released mouse selection stays highlighted

A mouse selection SHALL stay highlighted after the button is released, over the
same text while output or the user scrolls the pane. It SHALL clear on the next
key or left click in the terminal area, when its pane is resized or hidden, and
when its text is erased or its first line leaves the scrollback. A selection
whose cells no longer show the copied text at release SHALL NOT be highlighted.

Releasing the button SHALL copy the selection when `[clipboard] copy_on_select`
is `true` (the default) and SHALL write nothing when it is `false`; the
`copy-pane` action copies the selection in both cases.

#### Scenario: Output arrives after the release

- **WHEN** the user selects text, releases the button and the pane prints more
  lines
- **THEN** the highlight moves up with the selected text

#### Scenario: Copy on select is off

- **WHEN** `[clipboard] copy_on_select = false` and the user drags over text
- **THEN** the text is highlighted and no clipboard, PRIMARY selection or
  register is written

### Requirement: Multi-click selects words and lines

Two presses on one cell within 400 ms SHALL select the word under the pointer,
bounded by the characters in `[clipboard] word_separators`; three SHALL select
the whole logical line. Both SHALL cross soft wraps, and dragging with the
button held SHALL grow the selection by the same unit. A double click on a blank
cell SHALL select nothing.

Text copied from a pane SHALL join rows that the terminal soft-wrapped, without
a line break, and SHALL contain each wide glyph once.

#### Scenario: Double-click a wrapped path

- **WHEN** a path is wrapped over two rows and the user double-clicks it
- **THEN** the whole path is selected and copied without a line break

### Requirement: Middle click pastes the PRIMARY selection

When copy-on-select copies text, thegn SHALL also store it as the PRIMARY
selection on platforms that have one, best-effort. A middle click on a pane
whose program does not take mouse reports (or with `Shift` held) SHALL paste
PRIMARY into that pane through the bracketed-paste hardening, falling back to
the clipboard's text when PRIMARY is empty or unsupported. The read SHALL run
off the event loop, and only in response to that click.

#### Scenario: Middle click in a shell

- **WHEN** the user selects text and middle-clicks a pane at a shell prompt
- **THEN** the selected text is pasted into the pane under the pointer

#### Scenario: Nothing to paste

- **WHEN** neither PRIMARY nor the clipboard holds text
- **THEN** nothing is sent and a status message says so

### Requirement: Pasting a clipboard image drops a file and pastes its path

When an explicit paste action finds an image (and no text) on the system
clipboard, thegn SHALL read the image once via the platform clipboard tools
(PNG interchange), fully decode and validate it as a PNG within bounded
dimensions and decoder allocation, write it to a drop location as a
generated-name file, and paste the file's absolute path into the focused pane
through the existing bracketed-paste hardening. For a pane whose worktree is
**local**, the drop location is thegn's local paste directory. For a pane whose
worktree is **remote**, the bytes SHALL stream over the worktree's existing
ssh control channel (multiplexed `SshTarget`/`GitLoc` transport — no scp/sftp dependency)
into a confined remote drop directory, and the **remote** path is pasted.
Filenames MUST be thegn-generated (clipboard-supplied metadata is never
used); the whole read/transfer flow MUST run off the event loop with the
result delivered over a channel that pulses the `TerminalWaker`. Escape-
sequence transport (OSC 52) MUST NOT be used to carry image data — it is
text-selection-only, size-capped by terminals, and its read direction is a
security hazard; the file drop is the mechanism. Text paste behavior is
unchanged, and text wins when both are present (a dedicated paste-image
action covers that case). A transfer or read failure SHALL surface as a
status message naming the cause — never silently dropped.

An unavailable platform clipboard reader SHALL produce a status message that
identifies image paste as unavailable and lists the supported platform reader
tools. Invalid PNG data SHALL be refused before any drop file is written or
bytes are sent to a remote worktree, with the decode failure shown in the
status message.

#### Scenario: Screenshot into a remote agent pane

- **WHEN** the user copies a screenshot and invokes paste in a pane whose
  worktree lives on an ssh-reached host
- **THEN** the image streams over the worktree's existing control channel to
  a generated-name file in the remote drop directory, and the remote absolute
  path is pasted into the pane as one bracketed-paste chunk

#### Scenario: Local pane pastes a local path

- **WHEN** the user pastes a clipboard image into a local-worktree pane
- **THEN** the image lands in the local paste directory and its absolute
  path (readable by the pane's process) is pasted

#### Scenario: No image and no text is an honest no-op

- **WHEN** paste is invoked with neither text nor a readable image on the
  clipboard (or the platform clipboard tool is missing)
- **THEN** nothing is written or sent, and a status message names what was
  missing

#### Scenario: Malformed clipboard data is refused

- **WHEN** the clipboard tool returns bytes that are not a valid PNG
- **THEN** nothing is written or sent, and the status message reports that the
  clipboard PNG is invalid

### Requirement: Image paste is explicit, size-capped, and never logged

thegn SHALL read the clipboard only within an explicit user paste action —
never on a timer, at startup, on focus, or from any background watcher — and
SHALL enforce `[clipboard] max_image_bytes` (default 10 MiB) **before** any
byte is written locally or leaves the machine, refusing over-limit images
with a status message stating the cap (and the size when the whole image was
read). The clipboard read itself SHALL be bounded: it stops and kills the
reader tool once the output exceeds the cap, and gives up on a reader that
does not finish within a fixed time budget. Image content MUST never
be logged or traced (byte counts and outcomes only), and `[clipboard]
image_paste = false` SHALL disable the feature entirely.

#### Scenario: Over-limit image is refused before transfer

- **WHEN** the clipboard image exceeds `max_image_bytes` at paste time
- **THEN** no file is created, nothing is streamed to any host, the reader
  tool is stopped without buffering the whole image, and the status line
  reports the configured cap

#### Scenario: No paste action, no clipboard read

- **WHEN** thegn runs without the user invoking a paste action
- **THEN** thegn never executes a clipboard-read tool

### Requirement: Dropped images are confined and reaped

Drop directories SHALL be created mode 0700 with files written 0600
(umask-guarded on the remote side), locally under thegn's runtime/state paste
directory and remotely under `[clipboard] remote_dir` (default
`~/.cache/thegn/paste`) in the target user's own account — never outside the
drop directory. On each image paste, files in the target drop directory older
than `[clipboard] keep_hours` SHALL be swept (delete confined to the drop
directory), with no background timer or reaper thread — the 0%-idle contract
is untouched. The remote drop script SHALL resolve the drop directory to an
absolute physical path before printing the dropped file's path, preserving the
same path traversal used by `mkdir` and `chmod`. Relative `remote_dir` values
are based at the remote command's working directory, which is the target
worktree for ssh and provider worktrees. If the remote drop directory cannot be made
owner-only, the paste SHALL fail before writing image bytes or reporting a path.
The receiving side MUST verify that the written file contains the full expected
byte count before returning its path. Sweep failures are best-effort.

#### Scenario: A relative remote_dir pastes an absolute path

- **WHEN** `[clipboard] remote_dir` is `paste` and an image is dropped remotely
- **THEN** the pasted path is the absolute path of `paste` under the remote
  worktree directory

#### Scenario: Stale drops are swept on the next paste

- **WHEN** an image paste targets a drop directory containing files older
  than `keep_hours`
- **THEN** those files are deleted as part of the same operation, and no
  path outside the drop directory is touched

#### Scenario: A remote drop directory cannot be made owner-only

- **WHEN** a remote paste cannot create or restrict its drop directory to mode
  0700
- **THEN** the action reports an error before writing image bytes or returning
  a path to paste

#### Scenario: Remote drop setup or delivery is incomplete

- **WHEN** the remote drop directory cannot be restricted to mode 0700 or the
  received image is shorter than the transmitted payload
- **THEN** no image path is returned or pasted, and the operation reports a
  failure

### Requirement: Copied text is not persisted by default

Yank registers SHALL be held in memory only unless `[clipboard]
persist_registers` is `true` (default `false`). When it is `false`, thegn SHALL
NOT write copied text to the state database and SHALL delete any registers
stored by an earlier build at startup. The `"+` clipboard register SHALL never
be persisted.

#### Scenario: Default copy leaves no database trace

- **WHEN** the user copies text from a pane with default config
- **THEN** the text is available to `paste-register` in this session and no
  row is written to the `registers` table
