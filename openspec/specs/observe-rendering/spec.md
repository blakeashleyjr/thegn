# Observe Rendering

## Purpose

Rendering turns frames into terminal charts within Observe's cost and responsiveness budget. Series are downsampled to the target width before plotting so cost is bounded regardless of cardinality; a capability-detected renderer picks the best available protocol with a braille/block fallback and truecolor→256→16→mono degradation; and query execution runs off the event loop, pulsing the `TerminalWaker` so rendering never blocks or polls.

## Requirements

### Requirement: Downsample before render bounds plot cost

[M] Charts SHALL downsample series to the target cell/pixel width (LTTB and/or min-max-per-bucket) before plotting, so plot cost is bounded regardless of series cardinality, with null-gap handling and common-time-axis alignment across series.

#### Scenario: High-cardinality result stays cheap

- **WHEN** a query returns far more points than the panel is wide
- **THEN** the series is downsampled to the panel width before rendering

### Requirement: Capability-detected renderer with graceful fallback

[M] At tile attach Observe SHALL detect terminal capabilities and select the best renderer, MUST always provide a braille/block fallback that works on any terminal, and MUST degrade truecolor → 256 → 16 → mono; [S] a graphics-protocol (sixel/kitty) renderer via `ratatui-image` is used when available.

#### Scenario: No graphics protocol available

- **WHEN** the terminal supports neither sixel nor kitty graphics
- **THEN** charts render via the braille/block fallback rather than failing

### Requirement: Rendering never blocks the event loop

[M] Query execution SHALL run off the event loop and deliver results over a channel that pulses the `TerminalWaker`; rendering MUST NOT block the loop on network I/O and MUST NOT introduce a polling timeout. [S] series colors are assigned by stable hashing of series identity.

#### Scenario: Slow query does not stall the UI

- **WHEN** a query is slow to return
- **THEN** the tile stays responsive and repaints when the result arrives

### Requirement: Chart unit labels preserve signs within the gutter budget

Chart unit formatting SHALL preserve the sign of negative readings and SHALL
keep axis gutter labels within five character cells, including values that
round across a mantissa-width boundary.

#### Scenario: A negative watts value rounds across the plain-label cutoff

- **WHEN** a chart formats `-999.5 W`
- **THEN** its label SHALL retain the negative sign and fit within five cells

### Requirement: Dashboard panels are keyboard navigable

The Observe dashboard SHALL expose its focused panel in the status line, move
focus through dashboard order with Tab/BackTab, arrows, and hjkl, and
show focus with the theme's focus border color. Home and End SHALL focus the
first and last panel.

#### Scenario: Move focus across dashboard panels

- **WHEN** the user presses Tab or a forward navigation key
- **THEN** focus advances to the next panel, wraps at the end, and is visible in
  both the status line and panel border

### Requirement: Dashboard panels share terminal boundaries

Dashboard panel grid edges that coincide SHALL map to the same terminal
boundary, so adjacent panels tile without a gap or overlap.

#### Scenario: Adjacent panels meet at a shared grid edge

- **WHEN** two dashboard panels share a horizontal or vertical grid edge
- **THEN** their terminal rectangles meet at the same column or row boundary
