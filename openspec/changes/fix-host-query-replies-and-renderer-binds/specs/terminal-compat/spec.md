## ADDED Requirements

### Requirement: Pane query replies honour client reply modes

The host's pane query responder SHALL NOT write a kitty graphics probe error
reply into the PTY when the probe's control keys request error suppression
(`q=2` or higher). A cursor position report (`CSI 6 n`) SHALL report the row
relative to the top of the scroll region (DECSTBM) while origin mode (DECOM)
is set, and the absolute row otherwise. A terminal reset (RIS) SHALL clear
origin mode and the region. A resize in either dimension and a DECCOLM set or
reset SHALL reset the region to the full screen while preserving DECOM when the
pane emulator does.

#### Scenario: Quiet kitty probe gets no error reply

- **WHEN** a pane sends `ESC _ G i=31,a=q,q=2 ESC \`
- **THEN** no reply is written into the pane's PTY

#### Scenario: Cursor report under origin mode

- **WHEN** a pane sets the scroll region to rows 5 through 20, enables DECOM,
  moves the cursor to row 3 and sends `CSI 6 n`
- **THEN** the reply reports row 3, not the absolute row 7

#### Scenario: Width-only resize resets the mirrored region

- **WHEN** a pane sets rows 5 through 20 and enables DECOM, then its width
  changes while its height stays fixed
- **THEN** CPR reports the cursor row relative to the full screen

#### Scenario: Height resize does not revive an old region offset

- **WHEN** a pane sets rows 5 through 20 and enables DECOM, then its height
  changes and later returns to its original value
- **THEN** CPR reports the cursor row relative to the full screen after both
  observed sizes

#### Scenario: DECCOLM resets the mirrored region

- **WHEN** a pane sets rows 5 through 20 and enables DECOM, then sends either
  `CSI ? 3 h` or `CSI ? 3 l`
- **THEN** CPR reports the cursor row relative to the full screen
