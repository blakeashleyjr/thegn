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

### Requirement: An optional startup probe refines detection without stalling launch

The host MAY query the outer terminal (Device Attributes + XTVERSION) before the input reader takes the tty, and SHALL fold a confirmed-modern reply into the env baseline by only upgrading `auto` fields; the probe MUST be tty-gated and time-bounded so a non-responding terminal never stalls launch, and MUST never feed response bytes into the event loop.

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

### Requirement: Pane output cannot access the outer clipboard

Pane OSC 52 output SHALL neither read nor write the outer clipboard. Clipboard
writes emitted by a pane require an explicit user gesture; host copy actions may
still send their own OSC 52 writes.

#### Scenario: Pane clipboard query

- **WHEN** a pane emits an OSC 52 read query
- **THEN** the query SHALL receive no clipboard data and SHALL NOT reach the outer writer

#### Scenario: Pane clipboard write without user gesture

- **WHEN** a pane emits a valid or malformed OSC 52 write
- **THEN** no clipboard command SHALL reach the outer writer

#### Scenario: Host copy action

- **WHEN** the user invokes a host copy action
- **THEN** the host MAY send its own bounded OSC 52 clipboard write

### Requirement: Bounded linear corner APC framing

The corner relay SHALL examine newly received bytes in amortized linear time, retain at most 4 MiB for one APC, and emit completed pieces incrementally.

#### Scenario: Bytewise APC delivery

- **WHEN** an APC arrives one byte at a time with ST split between reads
- **THEN** the relay SHALL detect completion without rescanning or copying its retained prefix

#### Scenario: Oversized APC

- **WHEN** an APC exceeds the complete-sequence byte cap
- **THEN** the relay SHALL discard through its ST and SHALL NOT expose its suffix as emulator text or a graphics command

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
