# terminal-compat Specification

## Purpose

Detecting the outer terminal's capabilities (color depth, glyph level, undercurl, mouse) and degrading color and glyphs at the render edges while composing in truecolor+Unicode.

## Requirements

### Requirement: Capabilities are detected purely from the environment

The host SHALL resolve the outer terminal's capabilities — color depth (truecolor/256/16/none), glyph level (full/basic/ascii), and undercurl/mouse/osc52/sync flags — from a `TermEnv` snapshot via a pure function, so detection is unit-testable without a terminal, and `NO_COLOR` MUST force color off unless an explicit `[theme] color` overrides it.

#### Scenario: Modern emulator gets full fidelity

- **WHEN** `$TERM`/`$TERM_PROGRAM` names a modern emulator (kitty/wezterm/ghostty/…) in a UTF-8 locale
- **THEN** detection resolves truecolor + full Unicode + undercurl

#### Scenario: Bare terminal degrades

- **WHEN** `TERM=xterm` (no `COLORTERM`) in a non-UTF-8 locale
- **THEN** detection resolves 16-color + ASCII glyphs + no undercurl

#### Scenario: NO_COLOR forces monochrome

- **WHEN** `NO_COLOR` is set and `[theme] color` is `auto`
- **THEN** the resolved color depth is none and no color SGRs are emitted

### Requirement: Color is quantized at a single wire chokepoint

The frame SHALL always be composed in truecolor and quantized to the resolved depth at the one place colors reach the wire, mapping 24-bit to the nearest 256- or 16-color palette index and emitting no color at all under `none` — covering chrome and pane content identically, without per-cell allocation.

#### Scenario: Truecolor downsamples to a 256 index

- **WHEN** the terminal is 256-color and a cell carries a 24-bit color
- **THEN** the wire emits the nearest palette index, not a 24-bit SGR

#### Scenario: Monochrome emits no color

- **WHEN** the resolved depth is none
- **THEN** no foreground/background/underline-color SGRs are emitted, while non-color attributes (bold/italic) still are

### Requirement: Glyphs degrade to ASCII

Chrome glyphs (box drawing, status dots, arrows, the splash wordmark) SHALL be sourced from an active glyph set selected by the resolved glyph level, falling back to 7-bit ASCII (`+ - |`, `* o`, `^ v`, plain-text wordmark) when the terminal/locale lacks Unicode, with no glyph drawn that the set does not provide.

#### Scenario: Pane frame uses ASCII box

- **WHEN** the glyph level is ascii
- **THEN** pane frames render with `+ - |` and the logotype renders the text wordmark, never half-block glyphs

### Requirement: Chrome layout uses display width

Chrome layout and truncation SHALL measure text by display width (wide glyphs count as two cells), so a line that measures `w` paints exactly `w` columns and truncation never splits a wide glyph across the edge.

#### Scenario: Wide glyphs do not overflow

- **WHEN** a fixed-width row contains CJK/wide glyphs
- **THEN** the rendered row occupies exactly the allotted columns with no spill into the next cell/row

#### Scenario: Wide fill glyph pads an odd remainder

- **WHEN** a horizontal rule uses a two-cell glyph in an odd-width row
- **THEN** complete glyphs fill the available pairs of cells and the remaining cell is blank
- **AND** the fill does not draw beyond the row width

### Requirement: An optional startup probe refines detection without stalling launch

The host MAY query the outer terminal (Device Attributes + XTVERSION) before the input reader takes the tty, and SHALL fold a confirmed-modern reply into the env baseline by only upgrading `auto` fields; the probe MUST be tty-gated and time-bounded so a non-responding terminal never stalls launch, and MUST never feed response bytes into the event loop. CLI probes MUST write their query bytes to stderr so machine-readable stdout remains valid JSON when run interactively.

A Primary DA response MUST include a numeric device type. Only a complete XTVERSION response with its DCS introducer and BEL or ST terminator SHALL identify a terminal, and the reported name SHALL be sanitized before display.

#### Scenario: Modern terminal over ssh is upgraded

- **WHEN** `$TERM` is generic but the XTVERSION reply names a modern emulator and config is `auto`
- **THEN** color/glyphs/undercurl are upgraded to full for the first frame

#### Scenario: Non-tty skips the probe

- **WHEN** stdin or stdout is not a tty (pipe / CI / tests)
- **THEN** the probe is skipped and env detection stands

### Requirement: Capabilities are configurable and inspectable

`[theme] color` and `[theme] glyphs` (each `auto` or an explicit value, with matching `THEGN_THEME_*` env overrides) SHALL override detection, and `thegn doctor [--json]` SHALL report the raw environment, the effective config modes, and the resolved capabilities with an enabled-vs-degraded summary.

#### Scenario: Explicit config beats detection and probe

- **WHEN** `[theme] glyphs = "ascii"` on a modern terminal
- **THEN** chrome renders ASCII glyphs regardless of detection or probe

#### Scenario: Doctor reports the resolution

- **WHEN** `thegn doctor` runs
- **THEN** it prints the detected environment, the resolved capabilities, and which features are enabled vs degraded

### Requirement: Pane OSC 52 writes require configured consent

Pane OSC 52 reads SHALL never reach the outer terminal or return clipboard
data. Pane writes SHALL be denied by default and SHALL be admitted only when
`[clipboard] allow_pane_writes = true` explicitly opts in. Admitted writes
remain complete, bounded, validated sets; the existing generation barriers and
writer FIFO ownership rules still apply. Host copy actions retain their own
explicit user-gesture path.

#### Scenario: Pane clipboard query

- **WHEN** a pane emits an OSC 52 read query
- **THEN** the query SHALL receive no clipboard data and SHALL NOT reach the outer writer

#### Scenario: Pane clipboard write without configured consent

- **WHEN** `[clipboard] allow_pane_writes` is unset or `false` and a pane emits a valid OSC 52 write
- **THEN** no clipboard command SHALL reach the outer writer

#### Scenario: Explicitly consented pane clipboard write

- **WHEN** `[clipboard] allow_pane_writes = true` and a pane emits a complete valid bounded set
- **THEN** the set SHALL be admitted for writer submission

#### Scenario: Split input and writer backpressure

- **WHEN** an opted-in valid set spans arbitrary PTY reads or writer admission is refused
- **THEN** the pane SHALL retain bounded parser state and the latest validated write for wake-driven retry

#### Scenario: Session generation barrier

- **WHEN** reattach, fallback or exit ends a pane generation
- **THEN** partial and unadmitted pending clipboard state SHALL be cleared without joining queued old bytes to the new generation
- **AND** when an unadmitted pending clipboard set is discarded, the status line SHALL show a fixed, payload-free notice at most once
- **AND** fallback SHALL retain its fresh-session or relaunch status alongside the notice, while reattach or exit with no new status SHALL replace the old status with the notice

#### Scenario: Writer ownership

- **WHEN** an opted-in valid set is accepted by the bounded clipboard queue
- **THEN** it SHALL preserve FIFO ordering with previously accepted output and SHALL NOT be included in frame-completion metrics

#### Scenario: Host copy action

- **WHEN** the user invokes a host copy action
- **THEN** the host MAY send its own bounded OSC 52 clipboard write

### Requirement: Pane snapshots restore modifyOtherKeys state

The daemon SHALL track each pane's exact xterm modifyOtherKeys level on the
ordered PTY output path and include that level in snapshots at the same output
sequence point as the screen. Tracking SHALL retain partial control sequences
across reads, clear on an explicit level reset or RIS, remain pane-local, and
produce no PTY reply. During a DEC synchronized update, mode state SHALL become
visible to snapshots only when the emulator applies that update. Interactive
CLI attach SHALL preserve its own terminal's keyboard mode when replaying a pane
snapshot; native snapshot consumers SHALL continue receiving the pane level.

#### Scenario: Split modifyOtherKeys setting is snapshotted

- **WHEN** a pane emits a modifyOtherKeys setting split across PTY reads
- **THEN** the next snapshot SHALL restore its exact level at that snapshot's sequence

#### Scenario: Synchronized output is snapshotted at its applied boundary

- **WHEN** a pane changes modifyOtherKeys inside a DEC synchronized update
- **THEN** snapshots before the update ends SHALL pair the prior screen with the prior level
- **AND** snapshots after the update ends SHALL pair the applied screen with the new level

#### Scenario: One pane changes its level

- **WHEN** one pane changes its modifyOtherKeys level
- **THEN** snapshots for other panes SHALL retain their own levels

#### Scenario: CLI snapshot replay preserves its input decoder mode

- **WHEN** interactive CLI attach replays a pane snapshot
- **THEN** it SHALL omit the pane's modifyOtherKeys control from its outer terminal
- **AND** native snapshot consumers SHALL still receive the pane's exact level

### Requirement: Bounded linear corner APC framing

The corner relay SHALL examine newly received bytes in amortized linear time, retain at most 4 MiB for one APC, and emit completed pieces incrementally.

### Requirement: Corner kitty query and delete handling

The corner relay SHALL answer a supported kitty graphics query locally with `OK` when `q` is absent or `q=0`, and SHALL remain silent for `q=1` or `q=2`.
The corner relay SHALL treat deletion of an unmapped child image ID as a no-op that preserves any in-progress transfer.

#### Scenario: Query reply mode

- **WHEN** a corner child sends a supported `a=q` query with no `q` key or with `q=0`
- **THEN** the relay SHALL return a local `OK` reply to the child

#### Scenario: Quiet query modes

- **WHEN** a corner child sends a supported `a=q` query with `q=1` or `q=2`
- **THEN** the relay SHALL not send a reply

#### Scenario: Delete of an unmapped image

- **WHEN** a corner child deletes an image ID that has no relay mapping while a transfer is in progress
- **THEN** the relay SHALL ignore the delete and preserve the transfer for its remaining chunks

#### Scenario: Bytewise APC delivery

- **WHEN** an APC arrives one byte at a time with ST split between reads
- **THEN** the relay SHALL detect completion without rescanning or copying its retained prefix

#### Scenario: Oversized APC

- **WHEN** an APC exceeds the complete-sequence byte cap
- **THEN** the relay SHALL discard through its ST and SHALL NOT expose its suffix as emulator text or a graphics command

#### Scenario: Unterminated APC followed by another escape

- **WHEN** an APC within the byte cap contains ESC followed by any byte other than `\`
- **THEN** the relay SHALL abort that APC as a VT parser does, invalidate any logical transfer only when the aborted APC was a graphics chunk, and pass the new escape sequence and later text to the emulator

#### Scenario: Pane replacement

- **WHEN** the relay is reset for a replacement pane
- **THEN** partial and discard state SHALL be released

### Requirement: Terminal teardown never panics on failed cleanup

Terminal destruction MUST attempt mode restoration and owned signal cleanup
without panicking when output, terminal attributes or console handles fail.
It MUST remain safe during an existing panic unwind.

#### Scenario: The controlling PTY hangs up

- **WHEN** terminal cleanup runs after the PTY master is closed
- **THEN** failed writes and terminal-attribute restoration do not panic or abort

#### Scenario: A healthy terminal exits

- **WHEN** cleanup runs with a healthy terminal
- **THEN** saved terminal modes are restored and owned resources are released

### Requirement: Ctrl+Alt on legacy pane aliases keeps the Alt modifier

When forwarding Ctrl+Alt over the legacy pane aliases (`Ctrl+2` through
`Ctrl+8` and `Ctrl+/`), the host SHALL preserve the Alt modifier. A pane that
has not opted into extended keyboard keys SHALL receive ESC (`0x1b`) followed
by the alias's legacy xterm control byte. A pane that has opted in SHALL
receive the character and the full modifier set in CSI-u, including the Alt
bit.

#### Scenario: Ctrl+Alt alias reaches a legacy pane

- **WHEN** Ctrl+Alt+2 through Ctrl+Alt+8 or Ctrl+Alt+/ reaches a pane without
  extended-key opt-in
- **THEN** the pane receives `ESC` followed by that alias's legacy xterm
  control byte (for example, Ctrl+Alt+2 sends ESC followed by NUL), matching
  the meta prefix used for Ctrl+Alt letter chords

#### Scenario: Ctrl+Alt alias reaches an extended-key pane

- **WHEN** Ctrl+Alt+2 through Ctrl+Alt+8 or Ctrl+Alt+/ reaches a pane that has
  opted into extended keyboard keys
- **THEN** the pane receives the character and full modifier set encoded in
  CSI-u with the Alt bit set (for example, Ctrl+Alt+2 sends `ESC [ 50 ; 7 u`)
