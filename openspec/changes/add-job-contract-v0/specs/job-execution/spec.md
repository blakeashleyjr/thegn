## ADDED Requirements

### Requirement: Portable job inputs and results

The submission parser SHALL validate the version, reject unknown execution fields and ambiguous environments or commands, expose positive one-based shards and require one offering to satisfy all required features. The result schema SHALL represent a terminal rejection with its reason and zero attempts.

#### Scenario: Runnable work and unsupported work

- **WHEN** a job requires an OCI image, shared memory, services and JUnit parsing
- **THEN** the authority derives the complete feature set and can reject each offering missing any required feature

#### Scenario: Unknown fields and malformed commands

- **WHEN** a job names an unknown execution field or supplies both a script and an argv vector for one step
- **THEN** submission fails before placement

### Requirement: Canonical snapshot identity

The CAS library SHALL encode REAPI Directory objects with entries sorted within each kind, unique names across kinds, and SHA-256 digests including byte size.

#### Scenario: Different enumeration order

- **WHEN** two encoders receive the same files, executable bits, child directory references and symlinks in different orders
- **THEN** they produce identical bytes and the same root digest

### Requirement: Verified CAS object storage

The CAS library SHALL publish each object only after its full content is written,
deduplicate concurrent writes of identical bytes, and verify both digest and
size when reading. Initialization SHALL sync every created directory boundary,
including on retry, before returning successfully. A public pin operation SHALL
walk the root directory and every reachable directory and file, verify digest
and byte size, reject duplicate or incomplete caller metadata, and durably
publish the canonical verified closure. A retry of an existing pin SHALL verify
its manifest and sync the pin directory before returning success. Pinning and
collection SHALL share a store lock from closure verification and live-pin
snapshot through publication or sweep. Garbage collection SHALL preserve all
objects reachable from every durable pin as well as caller-referenced digests.
Platforms without directory-sync support SHALL reject durable store operations.

#### Scenario: Concurrent upload of identical content

- **WHEN** multiple writers add the same bytes at once
- **THEN** they receive the same digest and one complete object is readable

#### Scenario: Corruption and interrupted publication

- **WHEN** a stored object's bytes change or a writer has not finished publishing
- **THEN** reads reject corrupted content and no partial object is visible

#### Scenario: Collection with a live reference

- **WHEN** garbage collection receives a set of referenced digests
- **THEN** referenced objects remain readable and unreferenced objects are removed

#### Scenario: Pin verifies a complete closure

- **WHEN** a caller supplies duplicate, missing, extra, or incorrectly sized
  digest metadata for a reachable tree
- **THEN** pinning rejects the metadata and publishes no pin

#### Scenario: Pin retry after sync failure

- **WHEN** a pin entry is published but syncing the pin directory fails
- **THEN** the call returns an error, and retry returns success only after
  verifying the entry and syncing the pin directory

#### Scenario: Collection races with pin publication

- **WHEN** collection overlaps a pin operation
- **THEN** the operations serialize, and any acknowledged pin's root and all
  reachable objects remain readable after collection

### Requirement: Fenced publication

The authority SHALL require an exact worker, run and epoch match in the committing phase of a live lease for first publication. The authoritative store SHALL serialize a shard claim, renewal, revocation or publication against competing transitions. It SHALL return the receipt of a previously accepted identical publication on replay.

#### Scenario: Reassignment after expiry

- **WHEN** a worker misses renewal and another worker claims the shard at the next epoch
- **THEN** the old attempt cannot advance, renew or publish and the current attempt can publish once

#### Scenario: Acknowledgement is lost

- **WHEN** an authenticated worker resends its accepted commit after expiry
- **THEN** the same publication returns its stored receipt and a conflicting publication fails

### Requirement: SQLite command authority

The local command authority SHALL admit one logical invocation per submit key, reject a changed request under that key, issue bounded claims with monotonically increasing epochs, and serialize heartbeat, release, cancellation and publication against the current attempt. Only the current unexpired worker and epoch may release an attempt; a successful release makes the logical command eligible for another claim. A failed attempt MAY be retried only by its current live worker, with the attempt retained and the next claim delayed until its persisted backoff deadline. Cancellation of a queued or leased run SHALL close its active attempt; completed and cancelled runs SHALL remain terminal. The authority SHALL retain physical attempt rows and retry deadlines across reopen, commit the receipt and completion outbox event atomically, expose pending work to restart scans, and hold an attempt whose external effect has an unknown outcome. During an expiry sweep, a queued command at or past its deadline SHALL enter the terminal `timed_out` state and produce one `timed_out` outbox event in the same transaction, whether it was never claimed or returned to the queue by release or lease expiry. Acknowledging an outbox id the authority never issued SHALL fail as invalid; re-acknowledging a delivered event SHALL succeed.

#### Scenario: Durable claim and publication

- **WHEN** competing workers claim ready work and the winner commits
- **THEN** only one current epoch is issued and its receipt and completion event survive reopening the SQLite database

#### Scenario: Ambiguous external outcome

- **WHEN** a physical attempt reports an external side effect with an unknown outcome
- **THEN** the logical command enters a visible hold and cannot be claimed as fresh work

#### Scenario: Retry after a failed attempt

- **WHEN** the current live worker fails an attempt with a backoff interval
- **THEN** the attempt count advances on the next claim and the run cannot be claimed before the persisted backoff deadline

#### Scenario: Cancel a running job

- **WHEN** a controller cancels a leased run
- **THEN** the run and its active attempt become cancelled, and the worker cannot publish or reclaim it

#### Scenario: Terminal state survives reopen

- **WHEN** a run is completed or cancelled and the database is reopened
- **THEN** it remains terminal and cannot be claimed, retried or cancelled into another state

#### Scenario: Release is fenced to the current worker

- **WHEN** a worker releases its live attempt, or a different worker or stale epoch attempts the release
- **THEN** the live attempt is returned to the queue only for its current worker and epoch, and other releases are refused

#### Scenario: Queued command passes its deadline

- **WHEN** a queued command's deadline passes before any worker claims it, or after its lease expired or was released
- **THEN** the next claim, reap or wake scan marks it `timed_out`, emits one `timed_out` outbox event, and never offers it for claim again

#### Scenario: Unknown outbox acknowledgement

- **WHEN** a consumer acknowledges an outbox id that does not exist
- **THEN** the queue returns an invalid-request error and changes nothing

#### Scenario: Lease time is checked after writer-lock acquisition

- **WHEN** a claim, renewal or release waits for SQLite's writer lock while the lease expires
- **THEN** the authority checks liveness at the time it acquires the lock, and a renewal never shortens the stored expiry

### Requirement: Bounded guest framing

The guest and host SHALL negotiate the newest common current or previous protocol version and a common spec version, report capability mismatches by field, and use a four-byte big-endian protobuf frame length bounded by both endpoints and their bootstrap limit. The assignment SHALL carry a durable attempt identity and epoch, authenticated independently of the transport connection. Sequenced output, heartbeat, cancellation, file/cache transfer, step execution, input/resize and result commit/acknowledgement messages SHALL carry the attempt identity needed to reject stale work. Repeating an accepted result commit SHALL return its original receipt.

#### Scenario: Excessive advertised frame

- **WHEN** a header announces a frame larger than the accepted maximum
- **THEN** the reader rejects it before allocating or reading the payload

#### Scenario: Compatible guest and field-specific mismatch

- **WHEN** peers advertise current and previous protocol versions and have one shared supported version
- **THEN** they select the newest common version, while unsupported protocol, spec and capability fields are reported separately

#### Scenario: Authenticated assignment and replayed result

- **WHEN** a guest receives an assignment with a valid authenticator and later resends a commit after losing its acknowledgement
- **THEN** the assignment remains bound to the same run, attempt and epoch, and the authority returns the same receipt
