## ADDED Requirements

### Requirement: Persisted diagnostic evidence carries exact scope

Every newly persisted diagnostic log or crash-ring record SHALL carry a
versioned scope envelope identifying it as process-global, repository-wide,
one exact repository/worktree generation, or unknown. Repository and worktree
identifiers SHALL be the complete canonical THE-516 values, including the
worktree generation. A bounded display label MAY accompany an identifier but
MUST NOT be used to construct, compare, filter, or recover identity. If
identity cannot be resolved or the envelope is invalid or unsupported, the
record SHALL be classified as unknown rather than assigned by path, basename,
slug, or digest prefix. Legacy records SHALL remain unknown unless their
original schema explicitly proves a narrower scope.

#### Scenario: Two checkouts have the same display name

- **WHEN** two worktrees in different repositories have the same basename or
  bounded display label
- **THEN** their persisted records SHALL retain distinct full canonical
  identities and SHALL NOT compare as the same scope

#### Scenario: A worktree is replaced at the same path

- **WHEN** a registered worktree generation changes while its path and
  presentation label remain the same
- **THEN** records from the prior generation SHALL NOT be attributed to the
  replacement generation

#### Scenario: A legacy or unsupported row is read

- **WHEN** a parser reads a legacy row or an unsupported/malformed envelope
- **THEN** it SHALL classify the row as unknown and preserve that
  classification through crash evidence and export

### Requirement: Diagnostic scope projections preserve provenance

The Logs view SHALL provide exact this-worktree, this-repo, and all projections
from the typed scope envelope. This-worktree mode SHALL include only the active
repository, worktree ID, and generation plus explicitly process-global rows.
This-repo mode SHALL include only rows for the exact repository plus explicitly
process-global rows, retaining worktree and repository classifications. All
mode SHALL include every row while visibly classifying global and
unknown/legacy evidence. If the active identity is unavailable, scoped modes
SHALL fail closed and explain the unavailable identity.

Rendering, visible/error counts, navigation and drilldown, copy, and export
SHALL consume one identical projection. Rendered rows SHALL expose a bounded
human label and truthful scope category. Copied/exported rows SHALL retain the
full canonical identity or explicit unknown/legacy classification. Parsers
MUST NOT strip identity metadata by interpreting ordinary message text.

#### Scenario: Worktree A is selected

- **WHEN** the user selects this-worktree mode for worktree A
- **THEN** rows for B, other generations of A, other repositories, and unknown
  legacy rows SHALL be excluded from every Logs surface
- **AND** exact A rows and explicitly process-global rows SHALL remain
  distinguishable in the view and copied/exported output

#### Scenario: Repository-wide scope is selected

- **WHEN** the user selects this-repo mode for repository A
- **THEN** rows for all worktree generations in repository A, repository-wide
  rows for A, and global rows SHALL be included
- **AND** rows for another repository and unknown rows SHALL be excluded

#### Scenario: All evidence is selected

- **WHEN** the user selects all mode
- **THEN** all rows SHALL be available and global, scoped, and unknown/legacy
  provenance SHALL be visible in render, copy, and export

### Requirement: Hook evidence is exclusive, bounded, and run-complete

Each newly persisted hook artifact SHALL have a unique run ID and a versioned
manifest containing its event, canonical scope envelope, start and end times,
final outcome, exit status when known, and output truncation status. Artifact
components SHALL be bounded and MUST NOT derive security identity from lossy
UTF-8 path conversion, worktree slugs, or shortened non-cryptographic hashes.
Creation SHALL be exclusive across processes under an owner-only opened
directory. Writes, finalization, and pruning SHALL remain relative to pinned
no-follow directory handles or equivalent platform primitives, and completed
artifacts SHALL be atomically finalized. Incomplete, legacy, or ambiguous
artifacts MUST NOT satisfy provenance checks. Retention SHALL bound artifact
count, age, individual size, and aggregate bytes without following symlinks or
pruning active reservations. Persistence failures SHALL be surfaced separately
from the hook command outcome.

#### Scenario: Concurrent hook processes persist the same event

- **WHEN** two Thegn processes concurrently run the same hook event for one
  canonical worktree generation
- **THEN** each SHALL create a separate complete artifact with a unique run ID
- **AND** neither artifact SHALL overwrite, interleave with, or be reused for
  the other run

#### Scenario: Hook path is deep or identity persistence is unsupported

- **WHEN** a worktree path is too deep or a platform cannot provide the
  required safe filesystem operations
- **THEN** thegn SHALL either persist to a bounded valid artifact path or
  return a typed, surfaced persistence error while preserving the hook outcome

#### Scenario: Legacy hook evidence is inspected

- **WHEN** a legacy hook file lacks a versioned canonical scope and run
  manifest
- **THEN** it SHALL be classified as unknown/ambiguous and SHALL NOT satisfy
  an automated provenance or evidence gate
