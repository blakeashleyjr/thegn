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

### Requirement: Source installer upgrades verify recorded ownership

The source installer SHALL replace an existing regular-file artifact only when
the current versioned install manifest records the exact destination path and
the artifact's current content hash matches that record. A copied generated
marker or stale manifest entry SHALL NOT authorize replacement. Upgrade
backups SHALL be created on the target artifact's filesystem so rollback does
not depend on cross-filesystem rename behavior.

#### Scenario: Existing file only copies an installer marker

- **WHEN** a destination contains generated marker text but no matching
  manifest entry with the current content hash
- **THEN** preflight refuses the install without changing that file
