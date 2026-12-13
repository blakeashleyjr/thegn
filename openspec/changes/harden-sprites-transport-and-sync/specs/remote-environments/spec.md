## ADDED Requirements

### Requirement: Sprites transport errors never echo the endpoint

A Sprites request that fails before an HTTP response arrives SHALL be reported
by provider, operation and failure category only. The error, in any rendering,
MUST NOT contain the request URL, its host or its query.

#### Scenario: A refused connection on an fs read

- **WHEN** a Sprites fs read cannot connect
- **THEN** the error names the operation and "could not connect" and contains
  no URL and no `path=` value

### Requirement: Sprites destroy retries a transient transport failure

The Sprites destroy DELETE SHALL treat a timed-out or refused connection like a
transient 5xx, 429 or 408 status: it records the failure and retries within the
same bounded attempt budget.

#### Scenario: The first DELETE is refused

- **WHEN** the first DELETE fails to connect and a later attempt succeeds
- **THEN** destroy succeeds and the ledger record is retired

### Requirement: The sync upload never drops or renames a file silently

The `data = "sync"` upload SHALL fail, naming the path, when the worktree walk
reports an error or a selected file's path is not valid UTF-8. It MUST NOT skip
such a file or upload it under a lossy name. The walk and file reads SHALL run
off the async runtime.

#### Scenario: A non-UTF-8 file name

- **WHEN** the worktree holds a file whose name is not valid UTF-8
- **THEN** the upload fails before any write and names that file
