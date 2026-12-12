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

### Requirement: Durable command deadline and outbox acknowledgement

The SQLite runtime queue SHALL move a command still `queued` at or past its
deadline, whether never claimed or returned to the queue by release or lease
expiry, to the terminal `timed_out` state during its expiry sweep, and SHALL
emit one `timed_out` outbox event in the same transaction. Acknowledging an
outbox id the queue never issued SHALL fail as invalid; acknowledging a
delivered event again SHALL succeed.

#### Scenario: Queued command passes its deadline

- **WHEN** a queued command's deadline passes before any worker claims it, or after its lease expired or was released
- **THEN** the next claim, reap or wake scan marks it `timed_out`, emits one `timed_out` outbox event, and never offers it for claim again

#### Scenario: Unknown outbox acknowledgement

- **WHEN** a consumer acknowledges an outbox id that does not exist
- **THEN** the queue returns an invalid-request error and changes nothing
