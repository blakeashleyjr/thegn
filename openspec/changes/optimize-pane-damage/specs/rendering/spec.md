### Requirement: Pane output composition follows emulator damage

An incremental pane-output frame SHALL snapshot and compose only the damaged
visible emulator rows, and MUST restrict the surface diff to those rows. Full
frames SHALL continue to compose the complete pane and preserve the snapshot
cursor with the cells it represents.

#### Scenario: A single-cell update arrives on a large pane

- **WHEN** one cell changes in a 200×60 pane
- **THEN** the incremental path copies, composes, and diffs only the damaged
  row or rows, rather than scanning all 12,000 cells
