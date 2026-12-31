# state-upgrade Specification

## Purpose

TBD - created by archiving change add-safe-upgrade. Update Purpose after archive.

## Requirements

### Requirement: A stale daemon blocking a migration is explained and offered a restart

When a schema migration is refused because another thegn process still holds the old schema, thegn SHALL explain in plain words that an older daemon is running and SHALL name `thegn daemon stop`. On a terminal it SHALL ask before stopping (stopping ends that instance's panes); non-interactively it SHALL print the exact command and change nothing. A running host SHALL show a persistent banner.

#### Scenario: Non-interactive

- **WHEN** stdin is not a terminal and the refusal occurs
- **THEN** the command `thegn daemon stop` is printed and nothing is stopped

#### Scenario: Declined

- **WHEN** the user answers anything but `y` or `yes`
- **THEN** no process is stopped

### Requirement: Forward migrations are preceded by a rotated backup

Before migrating an existing database to a newer schema, thegn SHALL write a verified copy named `thegn.db.pre-migrate-<UTC stamp>-v<old>.bak` beside it. Automatic rotation SHALL keep the just-published copy plus the two newest remaining copies by stamp. If the backup cannot be written and verified, thegn SHALL refuse the migration before the first schema change, with an error that names the database, the cause and the next step. `THEGN_MIGRATE_WITHOUT_BACKUP=1` SHALL allow the migration to continue with a warning. Creating a new or in-memory database SHALL NOT require a backup.

#### Scenario: Backup fails

- **WHEN** the backup of an existing database fails and the override is not set
- **THEN** the open returns an error, and the schema and `user_version` are unchanged

#### Scenario: Backup fails with the override set

- **WHEN** the backup fails and `THEGN_MIGRATE_WITHOUT_BACKUP=1` is set
- **THEN** a warning is logged and the migration completes

#### Scenario: Rotation

- **WHEN** a fourth backup is written
- **THEN** the just-published copy and the two newest remaining backups by stamp are kept, and files that are not backups are untouched
