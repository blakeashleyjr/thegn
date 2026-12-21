## ADDED Requirements

### Requirement: Sandbox backend hints are bounded advisory state

The owner-private state database SHALL store at most 64 advisory sandbox
backend hints, keyed by host identity, effective sandbox config fingerprint,
and runtime binary identity. A hint SHALL contain only those identities, the
backend label, a successful-proof timestamp, and a positive generation. It
MUST NOT contain commands, environment values, or secrets. A hint expires at
seven days. Reads treat absent, malformed, identity-mismatched, future-dated,
and expired rows as cache misses. Cache misses remain refreshable through an
atomic compare-and-update that rejects a concurrent valid replacement. Writes
reject proof timestamps that are future-dated or expired at the supplied
current time. Generations remain unique across eviction and reinsertion within
the database. Database I/O for these records runs off the host event loop. A
separate durable recheck epoch is shared by all processes. An explicit sandbox
availability recheck atomically deletes all durable hints, advances the epoch,
and advances the hint generation fence so writes begun before the recheck fail.
Each live process observes the epoch before its next backend use and clears its
process-local availability, probe-pass, user namespace, and sandbox-failure
memos before continuing.

#### Scenario: A valid hint survives a restart

- **WHEN** a successful backend hint is written and the state database is
  reopened
- **THEN** the matching host, config, and binary identities read the hint
  until its expiry

#### Scenario: Corrupt and stale rows can be refreshed

- **WHEN** a matching row is malformed, future-dated, or expired
- **THEN** lookup returns a cache miss and a new proof can replace that row
  only while it remains a cache miss

#### Scenario: A stale writer races with a newer proof

- **WHEN** a writer compares against an earlier generation after a newer
  generation has been stored
- **THEN** its update is rejected and the newer proof remains stored

#### Scenario: Eviction does not reuse a generation

- **WHEN** a key is evicted and later reinserted
- **THEN** its generation exceeds the durable fence, so an earlier writer
  cannot replace the reinsertion

#### Scenario: A recheck invalidates hints across database clients

- **WHEN** one client requests a sandbox availability recheck
- **THEN** all durable hints are deleted and another client observes the
  advanced shared epoch

#### Scenario: A pre-recheck writer cannot publish a hint

- **WHEN** a writer obtains a generation before another client advances the
  recheck epoch
- **THEN** its hint write is rejected after the recheck commits

#### Scenario: Ordinary hint use leaves the recheck epoch unchanged

- **WHEN** a backend hint is read or a new successful proof is stored without
  an explicit recheck
- **THEN** the shared recheck epoch does not advance as a side effect
