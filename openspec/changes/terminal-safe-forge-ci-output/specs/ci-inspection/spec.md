## MODIFIED Requirements

### Requirement: Terminal-facing provider text uses the shared sanitizer

CI run names, branch names, titles, errors, job names, and detail metadata SHALL
use the shared terminal text sanitizer before terminal output. Metadata shown
in tabular output SHALL be sanitized as a single line and clipped/padded by
display cells. Log line breaks and tabs remain intact; existing caret and
Unicode escape spellings for terminal controls remain stable, and
bidi/invisible format controls are removed.

#### Scenario: Hostile CI metadata attempts to alter row layout

- **WHEN** CI metadata contains line separators, bidi controls, or wide text
- **THEN** output remains one row per run and each fixed-width field occupies
  its configured number of display cells

#### Scenario: A CI log contains controls and bidi formatting

- **WHEN** a CI log contains terminal controls or bidi formatting controls
- **THEN** control characters retain the established visible escapes, ordinary
  line breaks remain intact, and bidi formatting controls are removed
