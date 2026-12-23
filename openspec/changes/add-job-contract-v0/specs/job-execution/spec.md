## ADDED Requirements

### Requirement: Portable job inputs and results

The submission parser SHALL validate the version, reject unknown execution fields and ambiguous environments or commands, expose positive one-based shards and require one offering to satisfy all required features. It SHALL reject control characters in job names, labels, step and service names, image and flake references and cache keys and restore keys, and SHALL bound guest paths to 1024 bytes with components of at most 255 bytes. Result ingestion SHALL reject artifact paths that are not confined relative paths subject to the same byte, component, empty-component, dot-component and control-character rules. The result schema SHALL represent a terminal rejection with its reason and zero attempts.

#### Scenario: Runnable work and unsupported work

- **WHEN** a job requires an OCI image, shared memory, services and JUnit parsing
- **THEN** the authority derives the complete feature set and can reject each offering missing any required feature

#### Scenario: Unknown fields and malformed commands

- **WHEN** a job names an unknown execution field or supplies both a script and an argv vector for one step
- **THEN** submission fails before placement

#### Scenario: Out-of-policy limits and degenerate paths

- **WHEN** a job asks for a run or step timeout above 168 hours or more than 1024 shards, names a guest path that is blank, padded with whitespace, contains a control character, exceeds 1024 bytes (or a component above 255 bytes), or contains a blank, `.` or `..` component, gives a name, label, image, flake or cache key containing a control character, gives a cache restore key containing a `${` expression or a control character, gives a cache key whose `${hash(...)}` names a directory-marked path ending in `/`, or gives a cache key whose `${hash(...)}` file argument contains `$`, `{`, `}`, `(` or `)` (such as a nested `${` expression)
- **THEN** submission fails before placement

#### Scenario: Unsafe artifact paths in a result

- **WHEN** a received job result contains an artifact path that is absolute, traverses above its root, has an empty or dot component, contains a backslash, drive prefix or control character, or exceeds the path length limits
- **THEN** result ingestion rejects the result before artifact materialization

### Requirement: Canonical snapshot identity

The CAS library SHALL encode REAPI Directory objects with entries sorted within each kind, unique names across kinds, and SHA-256 digests including byte size.

#### Scenario: Different enumeration order

- **WHEN** two encoders receive the same files, executable bits, child directory references and symlinks in different orders
- **THEN** they produce identical bytes and the same root digest

### Requirement: Coherent local workspace capture

Local workspace capture SHALL establish one coherent workspace view across
the complete inventory, including file contents, file kinds, executable
modes, symlink identities, absent tracked inputs and directory membership.
The supported protected view is a Unix descriptor rooted at the canonical
worktree, with no-follow component traversal; capture validates file and
directory identities and repeats the Git inventory and directory view before
accepting the root. Platforms without this protected view SHALL fail closed.
Capture SHALL reject symlinked or otherwise unknown ancestry before reading
payload bytes, and SHALL return an error when the complete view cannot be
proven so callers can retry. Capture exclusions SHALL be applied to the
workspace-relative inventory before opening inputs. Tracked paths hidden by a
stable file/directory transition SHALL be represented as deletions, except
gitlinks and other unsupported index kinds, which SHALL be validation errors.

#### Scenario: An ancestor is replaced by an external symlink

- **WHEN** a tracked input's directory ancestor is replaced by a symlink
  before capture reads the input
- **THEN** capture rejects the input without following the symlink

#### Scenario: An editor replaces an input during capture

- **WHEN** an editor atomically replaces an input while capture is reading
- **THEN** capture returns an error for a changed input or captures a complete
  version of that input

#### Scenario: Multiple inputs change during capture

- **WHEN** tracked files, directory membership, or an absent tracked path
  changes while capture is reading the workspace
- **THEN** capture returns an error or the root represents one complete
  validated workspace view, including every input and deletion

#### Scenario: A tracked directory becomes a file

- **WHEN** a tracked directory is replaced by a regular file
- **THEN** hidden tracked descendants are treated as deleted and the file is
  captured at the directory path

#### Scenario: A tracked file becomes a directory

- **WHEN** a tracked file is replaced by a directory containing new inputs
- **THEN** the old file is treated as deleted and the new descendants are
  captured

### Requirement: Verified CAS object storage

The CAS library SHALL publish each object only after its full content is written,
deduplicate concurrent writes of identical bytes, and verify both digest and
size when reading. Adding bytes whose existing object has a confirmed size or
digest mismatch SHALL atomically replace that object with the verified bytes;
other read errors SHALL be returned without replacing the object. Initialization SHALL
sync every created directory boundary, including on retry, before returning
successfully; an ancestor above the store root that the process can traverse
but not open SHALL not prevent initialization. A public pin operation SHALL
walk the root directory and every reachable directory and file, verify digest
and byte size, reject duplicate or incomplete caller metadata, and durably
publish the canonical verified closure. A digest reached both as a file and as
a directory SHALL also be verified as a directory. Pin manifests SHALL be
written to a staging file and published atomically, so no partial manifest is
ever visible. A retry of an existing pin SHALL verify its manifest, replace a
manifest that does not match the verified closure, and sync the pin directory
before returning success. Pinning and
collection SHALL share a store lock from closure verification and live-pin
snapshot through publication or sweep. Garbage collection SHALL preserve all
objects reachable from every durable pin as well as caller-referenced digests,
and SHALL remove matching staging files only while holding the same
cross-process store lock used by publishers, so PID reuse or PID-namespace
ambiguity cannot unlink an active writer's file. Platforms without
directory-sync support SHALL reject durable store operations.

#### Scenario: Concurrent upload of identical content

- **WHEN** multiple writers add the same bytes at once
- **THEN** they receive the same digest and one complete object is readable

#### Scenario: Corruption and interrupted publication

- **WHEN** a stored object's bytes change or a writer has not finished publishing
- **THEN** reads reject corrupted content and no partial object is visible

#### Scenario: Existing object is truncated or corrupt

- **WHEN** a writer adds bytes whose stored object has a confirmed size or
  digest mismatch
- **THEN** the store replaces the object atomically and the put succeeds

#### Scenario: Existing object has a read error

- **WHEN** a writer adds bytes but reading the existing object returns an I/O
  error other than a confirmed size or digest mismatch
- **THEN** the put returns that error and leaves the existing object unchanged

#### Scenario: Interrupted new pin publication

- **WHEN** writing a new pin manifest fails part-way
- **THEN** the staging bytes are not visible in `pins/`, collection remains
  able to read the pin directory, and a retried pin publishes the verified
  manifest

#### Scenario: Recovery of a malformed legacy pin manifest

- **WHEN** collection encounters a malformed manifest left by the legacy
  non-atomic writer
- **THEN** collection fails with an invalid-manifest error until a successful
  re-pin replaces that manifest with the verified closure, after which
  collection succeeds

#### Scenario: Staging file left by a publisher

- **WHEN** collection finds a matching staging file
- **THEN** it waits for the shared publisher lock, removes the file after the
  active publisher releases that lock, and does not rely on PID visibility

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

#### Scenario: Duplicate artifact names in one publication

- **WHEN** an authenticated worker submits a publication containing the same artifact name more than once
- **THEN** the authority rejects it as invalid before writing any artifacts

### Requirement: SQLite command authority

The local command authority SHALL admit one logical invocation per submit key, reject a changed request under that key, and reject a fresh submit key that reuses an existing run ID with `QueueError::Conflict`. It SHALL issue bounded claims with monotonically increasing epochs, and serialize heartbeat, release, cancellation and publication against the current attempt. Only the current unexpired worker and epoch may release an attempt; a successful release makes the logical command eligible for another claim. A failed attempt MAY be retried only by its current live worker, with the attempt retained and the next claim delayed until its persisted backoff deadline. Cancellation of a queued or leased run SHALL close its active attempt; completed and cancelled runs SHALL remain terminal. The authority SHALL retain physical attempt rows and retry deadlines across reopen, commit the receipt and completion outbox event atomically, expose pending work to restart scans, and hold an attempt whose external effect has an unknown outcome. During an expiry sweep, a queued command at or past its deadline SHALL enter the terminal `timed_out` state and produce one `timed_out` outbox event in the same transaction, whether it was never claimed or returned to the queue by release or lease expiry. Acknowledging an outbox id the authority never issued SHALL fail as invalid; re-acknowledging a delivered event SHALL succeed.

#### Scenario: Admission replay after deadline

- **WHEN** the authority receives an identical admission replay after the stored deadline
- **THEN** it returns success, while a changed replay conflicts and a fresh admission with an expired deadline is rejected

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

- **WHEN** commit or fail waits for SQLite's writer lock until the attempt expires, or an expiry sweep waits until an attempt expires
- **THEN** commit and fail are fenced using the time after lock acquisition, while the sweep reaps the expired attempt and writes its `expired` outbox event

### Requirement: Bounded guest framing

The guest and host SHALL negotiate the newest common current or previous protocol version and a common spec version, report capability mismatches by field, and use a four-byte big-endian protobuf frame length bounded by both endpoints and their bootstrap limit. The assignment SHALL carry a durable attempt identity and epoch, authenticated independently of the transport connection. Assignment verification SHALL reject an assignment whose `lease_deadline_ms` is not after the verifier's clock. A writer SHALL build each frame's header and payload in one contiguous buffer and pass that buffer to one `write_all` call. An I/O error MAY leave a partial frame in the underlying writer. Sequenced output, heartbeat, cancellation, file/cache transfer, step execution, input/resize and result commit/acknowledgement messages SHALL carry the attempt identity needed to reject stale work. Repeating an accepted result commit SHALL return its original receipt.

#### Scenario: Expired assignment is replayed

- **WHEN** a correctly authenticated assignment is verified at or after its lease deadline
- **THEN** verification fails and the assignment is not accepted

#### Scenario: Writer accepts the first offered frame buffer

- **WHEN** a writer accepts its first offered buffer in full and would fail on subsequent writes
- **THEN** that first buffer contains the complete frame header and payload

#### Scenario: Excessive advertised frame

- **WHEN** a header announces a frame larger than the accepted maximum
- **THEN** the reader rejects it before allocating or reading the payload

#### Scenario: Compatible guest and field-specific mismatch

- **WHEN** peers advertise current and previous protocol versions and have one shared supported version
- **THEN** they select the newest common version, while unsupported protocol, spec and capability fields are reported separately

#### Scenario: Authenticated assignment and replayed result

- **WHEN** a guest receives an assignment with a valid authenticator and later resends a commit after losing its acknowledgement
- **THEN** the assignment remains bound to the same run, attempt and epoch, and the authority returns the same receipt
