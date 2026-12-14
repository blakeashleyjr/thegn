## Delta for terminal-safe dispatch roster text

### Requirement: Pipeline roster text is bounded and safe at output boundaries

Dispatch identities SHALL be bounded, NFC, and free of terminal controls and
Unicode format controls at every roster writer. Legacy rows SHALL remain
unchanged as authorization keys and SHALL be inspected before migration writes.
Reports SHALL preserve LF as their only line break; notes SHALL be single-line.
Both SHALL reject non-NFC input and visibly encode disallowed controls.

Human list, status, wait, notification, and diagnostic output SHALL sanitize
before layout and bound every hostile field. Reports SHALL quote each rendered
line within a 40-cell physical row, cap line count, and distinguish trusted
omission metadata from quoted report text. Legacy notes SHALL appear as bounded
single-line entries. JSON SHALL preserve canonical fields and include an
additive display projection with truthful shown-cell and clipping metadata,
including for nested notes.

#### Scenario: A legacy row is inspected before migration

- **WHEN** an imported dispatch identity is over limit, non-NFC, or contains a
  control or format scalar
- **THEN** migration reports the invalid field before target writes and leaves
  the source authorization key unchanged

#### Scenario: A legacy report cannot forge a trusted row

- **WHEN** a report contains long lines, forged omission text, controls, or
  excess lines
- **THEN** each displayed report row is bounded and quoted, and the trusted
  omission row remains visibly distinct

#### Scenario: JSON has canonical and safe display values

- **WHEN** list or status JSON contains hostile identities or nested notes
- **THEN** parsing preserves canonical values and exposes safe clipped display
  text with accurate per-field metadata
