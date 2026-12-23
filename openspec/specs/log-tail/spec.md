# Log Tail

## Purpose

The log follower reads live files across rotation, truncation, and temporary absence.

## Requirements

### Requirement: Live log following recovers across file generations

The log follower SHALL skip pre-existing history on initial attachment, read a
replacement file from its start, and restart at zero on detected truncation.
Partial records MUST NOT combine across generations. Missing paths SHALL be
retried, and retired-file draining SHALL be bounded so replacement progress is
not starved by a writer that continues appending to the retired file. The
follower SHALL attach only to a regular file whose final path component is not
a symbolic link: a FIFO, device, directory, symbolic link or other non-regular
leaf at the path MUST NOT be followed or read and MUST NOT block the follower,
and SHALL be retried like a missing path. A failure initializing the cursor
after the initial poll has successfully opened the file and obtained its handle
SHALL preserve the initial-history skip for its retry.

#### Scenario: Initial attachment fails and retries

- **WHEN** cursor initialization fails after the initial poll opens an existing
  file and obtains its handle
- **THEN** the retry skips the file's pre-existing history and reads later
  complete appends

#### Scenario: Rename and recreate rotation

- **WHEN** the active path is replaced while the reader owns the old descriptor
- **THEN** the reader drains a bounded amount of old content and follows the new
  file without replaying already delivered complete records

#### Scenario: A record is written in parts

- **WHEN** a record is incomplete at EOF and the same file later completes it
- **THEN** the completed record is emitted once with its original prefix

#### Scenario: A file disappears and returns

- **WHEN** the active path is temporarily absent
- **THEN** the follower remains available and resumes when it can open the path

#### Scenario: A non-regular file or leaf symlink occupies the path

- **WHEN** the active path names a FIFO or a device such as an endless
  character device, or is a symbolic link
- **THEN** the follower neither blocks opening it nor reads from it or its
  target, reports no pending input when it has no unread retired regular-file
  data, and follows a regular file that later appears at the path
