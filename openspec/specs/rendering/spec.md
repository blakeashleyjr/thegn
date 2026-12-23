# Rendering

## Purpose

thegn composites its entire UI (PTY panes plus in-process chrome) to the
terminal through a damage-region compositor. Rendering must produce the cheapest
correct frame for any given change so that streaming pane output never forces a
full chrome recompose and an idle wake paints nothing. The frame decision is a
pure function so it can be exhaustively unit-tested and locked as a regression
gate.

## Requirements

### Requirement: Tiny terminal frame feedback

The full workspace renderer SHALL show a clipped `Terminal too small` message
when the terminal is narrower than 20 columns or shorter than 5 rows. At or
above those dimensions, full-frame layout SHALL keep every chrome and pane
rectangle within the terminal bounds, and text clipping SHALL preserve whole
wide glyphs. A pane's inset content rectangle SHALL remain within its frame,
including when pane padding collapses the content to zero width.

#### Scenario: Terminal is below the minimum frame size

- **WHEN** a full frame is rendered below 20 columns or 5 rows
- **THEN** the frame shows the clipped minimum-size message without attempting
  to render the workspace chrome or panes

#### Scenario: Large terminal frame stays within bounds

- **WHEN** a full frame is laid out at a common large terminal size
- **THEN** every chrome and pane rectangle remains within the terminal and text
  clipping does not split wide glyphs

### Requirement: Text cell measurement is shared UI-core data

Text layout used by chrome builders and fitters SHALL measure plain text with
the substrate-free UI-core cell-width contract. Frontends MAY use that measure
to allocate cells, but SHALL keep painting, glyph shaping, color resolution,
and renderer-specific cell handling in the frontend. A built and fitted
statusbar item list SHALL be the same list consumed by painting and hit testing.

#### Scenario: Statusbar fitting agrees with the TUI row measure

- **WHEN** a statusbar item contains wide or combining text
- **THEN** fitting uses the shared UI-core cell measure, and the terminal
  frontend paints the surviving rows within the same measured cell budget

#### Scenario: A badge followed by a widget keeps its spacer when fitting

- **WHEN** a statusbar badge is followed by a widget such as the update chip
- **THEN** fitting reserves the same one-cell separator that painting emits,
  and the widget's hit span begins after that separator

### Requirement: Chrome text clipping and label reservation use painted cells

Direct chrome text primitives and the worktree/issue-label layout SHALL
measure and clip text by the surface's painted-cell advance, reserving one cell
for a standalone zero-width grapheme, so clipped text cannot overwrite an
adjacent cell and reserved labels cannot overlap a neighboring badge or tab
chip.

#### Scenario: A leading combining mark is clipped beside a sentinel cell

- **WHEN** a chrome text primitive paints a string beginning with a standalone
  combining mark into a one-cell budget beside a sentinel cell
- **THEN** the combining mark occupies its reserved cell and the sentinel cell
  remains untouched

#### Scenario: A worktree label begins with a combining mark

- **WHEN** a worktree leaf begins with a standalone combining mark and an issue
  badge follows it
- **THEN** the full label and badge are painted without overlap, and the first
  tab chip starts after the reserved gap

### Requirement: Statusbar keeper chips fit together under width pressure

When key locking is active, the statusbar SHALL keep both the lock indication
and the daemon/status affordance visible whenever the row can hold their compact
forms. The compact lock chip SHALL retain its lock glyph and padding, and the
right-cluster hit spans SHALL cover only cells painted for each keeper. This
keeper pair takes priority over the left help chip and key hints at narrow
widths.

#### Scenario: Locked statusbar narrows to the keeper pair

- **WHEN** a locked statusbar is ten columns wide
- **THEN** the compact lock chip and daemon glyph are both painted, and their
  hit spans match the painted cells

### Requirement: Status ellipses do not preserve discarded padding

When a status widget is clipped, the statusbar SHALL remove spaces at the end
of the retained prefix before adding its ellipsis. Clipping SHALL preserve whole
wide glyphs and omit a glyph that straddles the cutoff.

#### Scenario: Status text clips at a wide-glyph boundary

- **WHEN** the retained status prefix ends at a wide glyph
- **THEN** the ellipsis immediately follows that glyph, or the whole glyph is
  omitted when it does not fit

### Requirement: The host cursor follows the focused pane at frame end

The host SHALL hide its hardware cursor while writing a frame, then position
and show it at the focused pane's snapshot cursor when that pane reports the
cursor visible. It SHALL preserve the pane's requested cursor shape and blink
mode when the pane owns the host cursor. It SHALL leave the cursor hidden when
the pane hides it or no pane owns focus. The final visibility, position, and
shape controls SHALL be serialized after cell and chrome changes so incremental
and overlay rendering cannot leave the cursor hidden or expose an intermediate
pane cursor position.

#### Scenario: A focused pane shows its cursor

- **WHEN** the focused pane's cursor is visible in the frame snapshot
- **THEN** the frame bytes end with the pane cursor position followed by cursor
  show, and preserve its requested shape and blink mode

#### Scenario: The pane hides its cursor or no pane is focused

- **WHEN** the pane reports its cursor hidden, or no pane owns focus
- **THEN** the frame ends with cursor hide and contains no cursor show

### Requirement: Pure render-decision function

The render decision SHALL be computed by a pure function (`render_plan::plan`) from the three damage channels (`full`, `chrome`, `dirty_panes`), MUST NOT perform I/O or mutate state, and MUST return exactly one of `Skip`, `Panes`, or `Full`.

#### Scenario: Idle wake paints nothing

- **WHEN** the loop wakes with no damage on any channel
- **THEN** `plan()` returns `Skip` and no frame is composed or flushed

#### Scenario: Pane output does not recompose chrome

- **WHEN** only `dirty_panes` is set (PTY content changed, no chrome/geometry change)
- **THEN** `plan()` returns `Panes`, recomposing and bounded-diffing only the
  changed panes (via `Surface::diff_region`) and never recomposing chrome

#### Scenario: Chrome or geometry change forces a full frame

- **WHEN** any of the `chrome`, overlay, or `full`/geometry channels is set
- **THEN** `plan()` returns `Full`, running `render_tab` and a whole-screen
  `diff_screens`

### Requirement: Separable chrome and panes composition

`render_tab` SHALL compose center panes (`render_panes`) and chrome (`draw_chrome`) separately so that either MUST be able to repaint without the other.

#### Scenario: Chrome repaint leaves panes intact

- **WHEN** a chrome-only change occurs (e.g. statusbar update)
- **THEN** chrome is recomposed without requiring a recomposition of pane content
  from the emulator

### Requirement: Render-decision invariants are CI-enforced

The Skip/Panes/Full work-shape SHALL be covered by exhaustive unit tests that run in `just ci`, and a change that reintroduces a full recompose on pane-only output MUST fail those tests.

#### Scenario: CI rejects a render-plan regression

- **WHEN** `just ci` runs the exhaustive render-plan tests
- **THEN** a changed Skip/Panes/Full mapping fails the gate

### Requirement: Pane output composition follows emulator damage

An incremental pane-output frame SHALL snapshot and compose only the damaged
visible emulator rows, and MUST restrict the surface diff to those rows. Full
frames SHALL continue to compose the complete pane and preserve the snapshot
cursor with the cells it represents.

#### Scenario: A single-cell update arrives on a large pane

- **WHEN** one cell changes in a 200×60 pane
- **THEN** the incremental path copies, composes, and diffs only the damaged
  row or rows, rather than scanning all 12,000 cells

#### Scenario: Regression gate

- **WHEN** `cargo test` runs as part of `just ci`
- **THEN** the render-plan invariant tests execute and a violation of the
  Skip/Panes/Full mapping causes CI to fail

### Requirement: Pane overlays stay within content cells

Prediction and selection overlays SHALL treat each painted grapheme as one
unit, use the same terminal cell-width accounting for paint and caret placement,
and SHALL NOT write outside a pane's content rectangle. Overlays SHALL do
nothing when the content rectangle has collapsed to zero width or height.

#### Scenario: Mixed-width predictions respect the pane edge

- **WHEN** a pane has four cells remaining and predicts a wide glyph, a
  separately written combining mark, and another wide glyph
- **THEN** only predictions whose termwiz writes fit are painted, the border
  cell remains untouched, and the caret advances by the width of the painted
  predictions

#### Scenario: Selecting a wide glyph preserves its text and highlight

- **WHEN** a selection covers both cells of a wide grapheme
- **THEN** the grapheme is repainted once as a unit and both occupied cells
  retain the selection highlight

#### Scenario: Collapsed content receives no overlay

- **WHEN** a pane's content rectangle has zero columns or zero rows
- **THEN** prediction and selection overlays leave neighboring cells unchanged

### Requirement: Chrome geometry is stable across tab and workspace switches

Chrome geometry SHALL be recomputed (`layout::compute`) only on startup, sidebar toggle, panel toggle, and terminal resize; tab/workspace switches, palette navigation, new/close tab, split/focus, and model hydration MUST reuse the current `ChromeLayout` so the panel width and tab-label region do not shift.

#### Scenario: Tab switch does not recompute geometry

- **WHEN** the user switches tabs or workspaces
- **THEN** the current `ChromeLayout` is reused and the right panel keeps its
  configured width

#### Scenario: Only toggles and resize recompute

- **WHEN** the sidebar or panel is toggled, or the terminal is resized
- **THEN** chrome geometry is recomputed

#### Scenario: Hidden Full panel restores an eligible sidebar

- **WHEN** a Full-width panel is hidden by toggle or auto-hidden after a resize
  below its visibility threshold, while the sidebar otherwise meets its
  visibility threshold
- **THEN** the sidebar is shown and the panel's remembered Full width is
  retained for when the panel is shown again

### Requirement: Tabbar background and label regions are separated

The tabbar SHALL fill its full width as background while drawing labels only within the center content rectangle (`tabbar_content()`, aligned to the center pane), so labels never flash in the sidebar-owned far-left columns.

#### Scenario: Labels align to center with sidebar visible

- **WHEN** the sidebar is visible
- **THEN** the tabbar background fills full width while tab labels draw within the
  center content region rather than the far-left columns

### Requirement: Dormant launch shows a splash without forking a PTY

On a genuine first launch or fresh workspace the center SHALL start dormant — a splash is drawn and no center PTY is forked until the first key or center click — and whenever no visible leaf has a live emulator the splash MUST replace the empty center while chrome still draws. Benchmark mode MAY bypass dormancy.

#### Scenario: Fresh launch is dormant

- **WHEN** thegn launches a fresh workspace
- **THEN** a splash is drawn and no center PTY is forked until the first input

#### Scenario: No live pane shows the splash

- **WHEN** no visible leaf has a live emulator
- **THEN** the splash replaces the empty center while chrome continues to draw

### Requirement: Loading progress remains bounded and signals omitted text

Compact loading progress SHALL clamp reported completion to 100%, matching
the full progress bar. Wrapped loading hints and details SHALL end the last
line permitted by the configured sub-line reserve with the active caps
ellipsis when the wrapper drops content beyond its `max_lines` limit.
Viewport clipping after wrapping does not imply that the retained line gains
an ellipsis.

#### Scenario: An underestimated total does not show over-completion

- **WHEN** a loading producer reports more completed work than its total
- **THEN** compact progress displays at most 100%

#### Scenario: A capped loading detail marks omitted content

- **WHEN** a loading hint or detail exceeds the configured wrapped-line limit
- **THEN** the last line permitted by that limit ends with the active caps ellipsis

### Requirement: Splash text stays inside its drawing rectangle

Every splash text row SHALL budget cells according to the surface painter's
grapheme advancement, including a standalone zero-width grapheme that occupies
one painted cell. Text and neighboring cells outside the supplied splash
rectangle MUST remain untouched.

#### Scenario: A combining mark begins a clipped Text splash label

- **WHEN** a Text splash label begins with a standalone combining mark and
  continues to the rectangle's right edge
- **THEN** the painted label stays inside the rectangle and the adjacent cell
  remains unchanged

### Requirement: No stale cells survive a geometry change

When computed geometry differs from the previous frame, or a terminal resize is observed, the host SHALL force a full repaint (explicit screen clear + front-buffer diff) so that no cell from the previous geometry survives.

#### Scenario: Resize forces a full repaint

- **WHEN** a resize is observed (even a coalesced A→B→A drag that lands on the
  prior size)
- **THEN** the frame is fully repainted rather than diffed against stale contents

### Requirement: Runtime schema refusal remains visible and preserves known state

The compositor SHALL propagate a typed shared-DB schema refusal from hydration,
retain its last successfully hydrated model, disable incompatible mutations, and
render a persistent actionable indicator naming the observed and build schema
versions plus the rebuild/reinstall and controller-restart remedy. It SHALL NOT
replace known state with an unlabeled empty/fallback model. With no prior model,
it SHALL render explicit unavailability rather than an apparently successful
empty state. Generic database failures SHALL remain distinguishable from schema
refusals. The indicator SHALL clear only after a successful compatible
hydration.

#### Scenario: The schema changes beneath a running compositor

- **WHEN** periodic hydration receives a schema-policy or compatibility refusal
- **THEN** the previous model remains visible and a sticky indicator names the mismatch and recovery action

#### Scenario: A controller restores compatibility

- **WHEN** a later hydration opens the DB compatibly and rebuilds the model
- **THEN** the compositor applies the new model, re-enables valid mutations, and clears the indicator

#### Scenario: Startup has no last-known model

- **WHEN** the first hydration returns a typed schema refusal
- **THEN** the view labels state as unavailable and shows the persistent schema remedy instead of presenting an unexplained empty sidebar

### Requirement: Network chrome does not claim an unobserved transport

In automatic mode, the network status element SHALL select Ethernet or Wi-Fi
only from bounded active-interface/default-route facts. A known physical
default route SHALL win; without route data, a sole active known physical
interface MAY select its medium. VPN/tunnel/other default routes, multiple
remaining candidates, missing permissions, unsupported providers, and unknown
medium SHALL use a generic network glyph rather than guessing. Current traffic
volume SHALL NOT determine the medium. The adjacent RX/TX SHALL remain aggregate
non-loopback throughput and SHALL remain visible when classification is unknown
or traffic is zero.

#### Scenario: Ethernet is the default route while Wi-Fi is also up

- **WHEN** both interfaces are active and the default route uses Ethernet
- **THEN** the icon is Ethernet while RX/TX remains aggregate across non-loopback interfaces

#### Scenario: Wi-Fi is the default route while Ethernet is also up

- **WHEN** both interfaces are active and the default route uses Wi-Fi
- **THEN** the icon is Wi-Fi rather than whichever interface currently has more traffic

#### Scenario: A VPN owns the default route

- **WHEN** the observed default route is a VPN, tunnel, or unknown medium and no authoritative underlying physical path is available
- **THEN** the icon is generic rather than an inferred Ethernet or Wi-Fi icon

#### Scenario: A quiet default route stays authoritative

- **WHEN** a known physical default-route interface is connected but its current byte delta is zero
- **THEN** its Ethernet or Wi-Fi icon remains selected and the zero-valued aggregate rate may still render

#### Scenario: Transport classification is unsupported

- **WHEN** sampling cannot determine the active transport on the current platform
- **THEN** the statusbar uses the generic glyph and continues to show bounded aggregate traffic

#### Scenario: A fixed literal override is configured

- **WHEN** the user configures a literal legacy `net_icon` value instead of automatic mode
- **THEN** the renderer uses that fixed icon regardless of detected medium while preserving the existing rate format

### Requirement: Resync cost is independently identifiable

Performance accounting SHALL identify full-screen resync independently from
incremental or full composition, without changing the render decision.

#### Scenario: An incremental composition needs a drift resync

- **WHEN** an incremental frame performs the periodic full-screen resync
- **THEN** telemetry identifies that extra work without classifying it as a
  chrome recompose or asserting a cause for a slow-frame warning

### Requirement: Summoned menus keep their active choice visible

When a menu has more selectable rows than its clamped layer can display, the
rendered window SHALL include the selected row. Custom command hotkeys that
conflict with menu navigation or cancellation (`j`, `k`, or `q`, case
insensitively) SHALL be omitted while their commands remain selectable by
navigation and Enter.

#### Scenario: The selected choice moves beyond the visible menu rows

- **WHEN** the user navigates beyond the rows that fit in a short terminal
- **THEN** the menu scrolls to display the selected row before Enter can pick it

#### Scenario: A configured custom command uses a menu-owned key

- **WHEN** a custom command is configured with `j`, `k`, or `q` in either case
- **THEN** its hotkey is omitted and the command remains reachable by selection
  and Enter

#### Scenario: The owl's first splash frame has open eyes

- **WHEN** the splash owl is sampled for the first time
- **THEN** its eyes are open, because the blink window closes each cycle instead of opening it
- **AND** an idle splash never holds the eyes shut

#### Scenario: A blink schedules no wake

- **WHEN** the owl blinks
- **THEN** the blink only changes the frame drawn on a wake that already happens
- **AND** it never schedules a wake of its own
