## ADDED Requirements

### Requirement: Source install desktop launchers preserve executable arguments

The source installer SHALL encode the installed executable path in `Exec` using
Desktop Entry argument quoting, and SHALL encode `TryExec` as a Desktop Entry
string path. A literal percent sign in `Exec` SHALL be escaped as `%%`. Paths
containing control characters or `=`, and bindirs containing literal `%`, SHALL
be rejected during preflight, before build or mutation. The staged desktop file
SHALL be validated by a real desktop-entry parser before publication.

#### Scenario: Executable paths contain desktop syntax characters

- **WHEN** a freedesktop source install uses a path containing spaces, quotes,
  or backslashes
- **THEN** `Exec` encodes the path as one executable argument, preserves the
  separate `--standalone` argument, and does not introduce field codes, while
  `TryExec` preserves the path as one string value

#### Scenario: Executable path cannot be represented

- **WHEN** the executable path contains a control character or `=`
- **THEN** preflight rejects the install before building or changing files

#### Scenario: Literal percent path cannot be discovered reliably

- **WHEN** a freedesktop source install uses a bindir containing a literal `%`
- **THEN** preflight rejects the install before building or changing files
- **AND** the rejection explains that supported desktop launchers cannot
  reliably discover the escaped executable path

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

#### Scenario: Manifest has only a version header

- **WHEN** the manifest destination contains only the version header and no
  verified artifact records
- **THEN** preflight refuses to replace the manifest or publish artifacts

#### Scenario: Installed artifact bytes have changed

- **WHEN** an installed artifact no longer matches its recorded content hash
- **THEN** upgrade and uninstall refuse ownership of that artifact and preserve
  its current bytes
