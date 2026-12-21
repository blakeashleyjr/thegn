## ADDED Requirements

### Requirement: Lane status report

The core SHALL aggregate durable lane rows into a read-only status report with
`schema: 1`, a snapshot timestamp, lifecycle counts, and one row per lane.
Optional runner, verdict, verification, landed, and report fields SHALL be
omitted when their source is unavailable. Adding fields to schema 1 SHALL be
additive.

#### Scenario: Status works without runner projections

- **WHEN** lane rows exist but runner, verdict, and verification sources are
  not configured
- **THEN** the report includes durable row data and lifecycle counts while
  omitting those unavailable projections

### Requirement: Human lane status width

The `fleet lanes status` human output SHALL cap each line at 120 display
columns, including when identifiers or notes exceed that width.

#### Scenario: Long lane values are bounded

- **WHEN** a lane has a long id or report note
- **THEN** its human status line does not exceed 120 display columns
