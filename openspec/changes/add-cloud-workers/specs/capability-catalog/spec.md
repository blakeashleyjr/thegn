# Capability Catalog

## ADDED Requirements

### Requirement: Worker operations use the capability catalog

Worker spawn, status, cancellation, result retrieval, message sending, bundle
input, and branch output SHALL be represented as independent capabilities
with typed requests and results. Provider adapters MUST advertise only
operations supported by their `WorkerCaps`; unsupported
operations return a stable typed error and MUST NOT fall back to shell exec.

#### Scenario: Worker operation is unsupported

- **WHEN** a caller requests an operation absent from the provider's caps
- **THEN** the catalog operation returns a stable unsupported-capability error
  without invoking shell transport

### Requirement: Worker results land without forcing the worktree branch

The host-side worker result collector SHALL verify a bundle's recorded base or
fetch only the named remote branch into `refs/thegn/workers/<id>`. It SHALL
advance the checked-out branch only when the worktree is clean and the result
descends from its current `HEAD`. Dirty or diverged results remain in that ref
for later collection. Validation failures after fetch SHALL move fetched objects
to `refs/thegn/workers-rejected/<id>` with a typed reason. Fetch and merge SHALL
disable hooks and SHALL never force a branch update. Bundle artifacts use the
`application/vnd.thegn.git-bundle` media type and a locally staged path URI;
branch artifacts use `application/vnd.thegn.git-branch` with a URI containing
`<remote>#<branch>`.

#### Scenario: A clean descendant result is collected

- **WHEN** a worker result verifies against its recorded base and descends from
  the clean worktree's `HEAD`
- **THEN** the worktree branch is fast-forwarded and the temporary worker ref is
  removed

#### Scenario: A dirty or diverged result is retained

- **WHEN** the worktree is dirty or the result cannot fast-forward its `HEAD`
- **THEN** the branch is unchanged and the result remains in
  `refs/thegn/workers/<id>`

#### Scenario: A worker with an uncollected result is archived

- **WHEN** a worker result ref exists and archival is requested without discard
- **THEN** archival is refused until the result is collected or explicitly
  discarded
