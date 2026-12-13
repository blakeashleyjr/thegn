## ADDED Requirements

### Requirement: Startup refusals and diagnostics describe what actually happened

A startup request that finds the previous operation positively not started
SHALL wait, bounded by its own deadline and a short settle limit, for that
operation's owner to finish disposal. If the owner does not finish in time, or
never ran, the request SHALL be refused as not started rather than as a held
unknown outcome. The nonzero-exit diagnostic SHALL show the exit code as an
integer, or say that the CLI was terminated by a signal. It SHALL keep at most
512 bytes of one stderr line: the last line that mentions "error", or else the
last non-blank line, with control characters and ANSI escape sequences removed.

#### Scenario: Retry during NotStarted disposal

- **WHEN** a startup returned not started and its owner is still dropping the provider
- **THEN** a second startup either begins afresh once the owner finishes, or is refused as not started, so the caller may use its fallback.

#### Scenario: A banner precedes the CLI error

- **WHEN** the CLI exits nonzero after printing a version banner and then an error line
- **THEN** the diagnostic shows the error line without escape sequences, and the exit code as an integer.
