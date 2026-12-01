## ADDED Requirements

### Requirement: Durable attempt publication and usage

SQLite SHALL persist attempt epochs, pool/worker identity, per-attempt measured
usage and artifact references. It SHALL fence superseded workers and replay an
accepted receipt after restart without publishing artifacts again.

#### Scenario: Pool loss and acknowledged result recovery
- **WHEN** an expired attempt is reclaimed by another pool and its result is replayed after DB reopen
- **THEN** the old worker is fenced, one artifact result is selected, and usage remains attributed to both attempts
