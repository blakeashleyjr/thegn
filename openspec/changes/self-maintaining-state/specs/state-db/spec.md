# State DB

## MODIFIED Requirements

### Requirement: Single versioned SQLite store

The state database SHALL maintain itself. A UI process and the daemon SHALL each run a maintenance pass at most every 10 minutes, the first at least 120 seconds after the UI's first frame or the start of the daemon's server maintenance, off the event loop. At most one process SHALL maintain at a time, enforced by `locks/db-maintain.lock`. A pass SHALL sweep state files, apply bounded database row retention, including marking unread `process_failed`, `agent_failed`, and `test_failed` notifications older than the seven-day attention TTL read before pruning read rows older than 30 days, then take one step: convert a legacy database of at most 256 MiB live with a full `VACUUM` (after checking free space, at most 3 attempts per process); toast once for a larger legacy database; or free pages incrementally (2,048 per step, at most 16 steps, stopping when a step exceeds 250 ms) when at least `max(8 MiB, 10% of the file)` is free. Each pass SHALL delete up to 1,024 capability rows whose dispatch no longer exists; deleting an expired dispatch SHALL delete its capabilities in the same transaction. The vacuum report's expired-notification count SHALL be treated as an estimate from a read-only pre-count, since another process may delete eligible rows before the writable maintenance pass. A pass that freed pages SHALL truncate the write-ahead log. Every read-write connection SHALL set `journal_size_limit` to 64 MiB.

#### Scenario: Legacy database converts

- **WHEN** a legacy database of at most 256 MiB live is open in a UI with enough free space
- **THEN** it is converted within one pass, with a toast before and one after

#### Scenario: Another process maintains

- **WHEN** another process holds the maintenance lock
- **THEN** the pass does nothing and `thegn db vacuum` waits at most 30 seconds

#### Scenario: A server with no UI maintains itself

- **WHEN** a daemon has run for 120 seconds with no UI attached
- **THEN** its next disk scan round runs a pass that applies row retention

#### Scenario: Not enough space

- **WHEN** the database filesystem lacks `2 * live + 64 MiB` or the temp directory lacks `live`
- **THEN** no conversion is attempted and one toast is shown per process

## ADDED Requirements

### Requirement: State-file retention

Each maintenance pass SHALL bound the files kept in state directories, including `pty-shutdown/`, and every retention rule SHALL be bounded per pass and run only inside the maintenance pass. The PTY note count target SHALL be 500 for a complete directory listing; a shared budget SHALL limit all state-file deletions to 256 per pass. A truncated listing SHALL still apply the age rule to its scanned subset but SHALL NOT apply the count target. The sweep SHALL consider at most 4,096 directory entries per store and MAY inspect one additional entry to detect truncation.

#### Scenario: Excess shutdown captures

- **WHEN** `pty-shutdown/` holds 1,024 fresh notes and each pass has a complete listing
- **THEN** the shared deletion budget leaves 768 after one pass and 512 after two, with later passes working toward the 500-note target
