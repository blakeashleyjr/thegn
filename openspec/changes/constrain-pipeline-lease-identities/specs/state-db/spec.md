## ADDED Requirements

### Requirement: Pipeline lease identities are bounded in durable storage

The state database SHALL constrain pipeline lease names and owners to non-empty
printable non-whitespace ASCII values of at most 128 bytes, including rejection
of embedded NUL bytes. A schema migration
SHALL preserve invalid legacy identity bytes in a quarantine table before
removing those rows from the active lease table. The active table SHALL retain
the expiry index used for bounded expired-row cleanup.

#### Scenario: Existing malformed lease identities are migrated

- **WHEN** the schema upgrades with an empty, oversized, non-ASCII, whitespace,
  embedded-NUL, or malformed-byte lease name or owner
- **THEN** the row's original identity bytes are quarantined and the row is
  removed from active leases
- **AND** well-formed lease rows and their fencing generations remain active

#### Scenario: A caller writes an invalid lease identity directly

- **WHEN** a caller inserts an empty, oversized, non-ASCII, whitespace,
  embedded-NUL, or malformed identity into the active lease table
- **THEN** SQLite rejects the write

### Requirement: Pipeline lease names bind repository and canonical scope

The core SHALL derive a bounded, printable lease name from the canonical Git
common-directory repository authority and either a canonical issue identity or
an opaque bounded run identity. Equivalent issue spellings SHALL produce the
same lease name. Repository path aliases within one Git repository SHALL share
the same authority, while distinct repository authorities SHALL produce
distinct names.

#### Scenario: Equivalent issue spellings address one repository lease

- **WHEN** a caller derives lease names from issue ids that differ only by
  provider case, issue-key ASCII case, or surrounding whitespace
- **THEN** the names are identical for the same repository authority
- **AND** the names differ for another repository authority

#### Scenario: An issue alias has no unique provider or account

- **WHEN** an unqualified id has no roster provider, multiple provider matches,
  or multiple account matches
- **THEN** lease admission refuses the scope before acquiring a row
- **AND** the caller must provide an unambiguous qualified issue id

#### Scenario: A live legacy lease remains during upgrade

- **WHEN** a canonical acquisition is attempted while a live legacy key exists
- **THEN** acquisition fails closed and reports the legacy holder
- **AND** acquisition may proceed after the legacy row expires

#### Scenario: Lease scope diagnostics are bounded

- **WHEN** an oversized Unicode issue or run scope is rejected
- **THEN** the diagnostic has a fixed bounded size and does not echo the input
