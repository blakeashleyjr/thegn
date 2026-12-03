# Doctor launch preflight

## Requirements

### Requirement: Strict doctor checks launch preconditions

`thegn doctor --strict` SHALL exit nonzero only when a configured launch
precondition is false: no usable sandbox backend for the configured isolation,
the effective sandbox below its configured isolation floor, a reachable daemon
with a version different from the client, or a configured SSH target with
neither `dtach` nor `mosh-server`.

#### Scenario: Optional diagnostics do not fail strict mode

- **WHEN** replay or usage is off, an update is available, or an optional tool
  is absent
- **THEN** those conditions remain informational and do not fail strict mode

#### Scenario: Strict JSON describes failures

- **WHEN** `thegn doctor --strict --json` reports a failed precondition
- **THEN** its `strict` object has `ok: false` and a `violations` array whose
  entries contain `check`, `detail`, and `next_step`

#### Scenario: Strict text leads with actionable failures

- **WHEN** `thegn doctor --strict` reports a failed precondition
- **THEN** each failing check and its next step is printed before the other
  diagnostic sections

### Requirement: Doctor reports replay and usage configuration safely

Doctor JSON SHALL report whether replay is enabled and its configured byte and
duration caps. It SHALL report whether the usage gauge is enabled without
reading credentials when the gauge is off.

#### Scenario: Usage gauge is disabled

- **WHEN** doctor reports a disabled usage gauge
- **THEN** it reports the opt-in state from configuration and does not read
  provider credentials
