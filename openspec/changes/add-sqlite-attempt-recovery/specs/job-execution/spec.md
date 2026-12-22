## ADDED Requirements

### Requirement: Durable attempt publication and usage

The SQLite runtime queue SHALL persist attempt epochs, pool/worker identity,
per-attempt reported usage, artifact references and the publication receipt. It
SHALL fence superseded workers and replay an accepted receipt after restart
without publishing artifact references again. It SHALL accept only confined
relative artifact names, require the same fingerprint, receipt and artifact
reference set for an identical replay, and on Unix refuse to open a database
through a symbolic link and restrict the database to the owning user so new
SQLite sidecars inherit that mode. Artifact digests are metadata; this
requirement does not claim that their bytes survive loss of the SQLite host or
execution pool.

#### Scenario: Pool loss and acknowledged result recovery

- **WHEN** an expired attempt is reclaimed by another pool and its acknowledged publication is replayed after DB reopen
- **THEN** the old worker is fenced, one artifact reference set remains selected, and usage remains attributed to both attempts

#### Scenario: Publication waits beyond the lease deadline

- **WHEN** a first publication acquires the SQLite writer lock after its lease has expired
- **THEN** the authority fences it without storing a receipt or artifact references
- **AND** an identical replay of a previously accepted publication remains available after lease expiry

#### Scenario: Publication replay changes artifact references

- **WHEN** a committed attempt replays the same fingerprint and receipt with a different artifact reference set
- **THEN** the authority rejects it as a conflict and retains the original artifact references

#### Scenario: Escaping artifact names

- **WHEN** a publication names an artifact with an absolute path or a blank, `.` or `..` component
- **THEN** the authority rejects it as invalid before writing any artifact references

#### Scenario: Database path is a symbolic link

- **WHEN** the queue opens or creates its database on Unix through a symbolic link at the database path
- **THEN** the queue refuses the path and does not create the link target

#### Scenario: Database permissions

- **WHEN** the queue opens or creates its database on Unix
- **THEN** the database is owner-only and newly created WAL and SHM sidecars inherit that mode
