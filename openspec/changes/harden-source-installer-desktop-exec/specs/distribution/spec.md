## ADDED Requirements

### Requirement: Source install desktop launchers preserve executable arguments

The source installer SHALL encode the installed executable path in `Exec` using
Desktop Entry argument quoting, and SHALL encode `TryExec` as a Desktop Entry
string path. A literal percent sign in `Exec` SHALL be escaped as `%%`. Paths
containing control characters or `=` SHALL be rejected during preflight, before
build or mutation. The staged desktop file SHALL be validated before
publication.

#### Scenario: Executable paths contain desktop syntax characters

- **WHEN** a freedesktop source install uses a path containing spaces, quotes,
  backslashes, or percent signs
- **THEN** `Exec` encodes the path as one executable argument, preserves the
  separate `--standalone` argument, and does not introduce field codes, while
  `TryExec` preserves the path as one string value

#### Scenario: Executable path cannot be represented

- **WHEN** the executable path contains a control character or `=`
- **THEN** preflight rejects the install before building or changing files
