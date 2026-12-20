## ADDED Requirements

### Requirement: Durable attempt publication and usage

The SQLite runtime queue SHALL persist attempt epochs, pool/worker identity,
per-attempt reported usage, artifact references and the publication receipt. It
SHALL fence superseded workers and replay an accepted receipt after restart
without publishing artifact references again. Artifact digests are metadata;
this requirement does not claim that their bytes survive loss of the SQLite
host or execution pool.

#### Scenario: Pool loss and acknowledged result recovery

- **WHEN** an expired attempt is reclaimed by another pool and its acknowledged publication is replayed after DB reopen
- **THEN** the old worker is fenced, one artifact reference set remains selected, and usage remains attributed to both attempts

#### Scenario: Publication waits beyond the lease deadline

- **WHEN** a first publication acquires the SQLite writer lock after its lease has expired
- **THEN** the authority fences it without storing a receipt or artifact references
- **AND** an identical replay of a previously accepted publication remains available after lease expiry

#### Scenario: Replay differs from an accepted publication

- **WHEN** a replay carries the accepted attempt identity, fingerprint and receipt but a different artifact reference set
- **THEN** the authority rejects it as a conflict and preserves the accepted artifact references
