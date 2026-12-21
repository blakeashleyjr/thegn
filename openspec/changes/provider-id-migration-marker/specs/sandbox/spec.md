# Sandbox Specification Delta

## ADDED Requirements

### Requirement: Generated provider identities are durably reserved

Before a generated or token-expanded provider identity is used, the host SHALL
resolve it through a durable marker keyed by the exact worktree, provider kind,
credential-free account authority, derivation version, and identity template.
The marker and reservation of its canonical ID MUST publish atomically under a
serialized no-follow update. A canonical ID reserved for another key, or
missing, malformed, unreadable, or conflicting ownership evidence, MUST be
rejected before provider I/O.

Generated identities SHALL derive non-UTF-8 worktree paths from their native
path bytes behind a NUL-prefixed stable digest. The `{slug}`, `{worktree}`, and
`{repo}-{worktree}` expansions SHALL include that digest when a path is not
valid UTF-8. UTF-8 worktrees SHALL retain their existing provider IDs.

When no marker exists, a pre-fix lossy ID MAY be adopted only when the local
lifecycle record proves ownership by the exact native worktree, provider kind,
and account authority. A lossy spelling shared by another native path SHALL
not authorize adoption.

#### Scenario: Existing marker is stable

- **WHEN** the same exact identity is resolved after the candidate derivation
  changes
- **THEN** the previously published provider ID is returned unchanged

#### Scenario: Legacy generated ID has verified lifecycle ownership

- **WHEN** no marker exists and the six-character legacy ID has a local
  lifecycle record matching the provider, worktree owner, and account
- **THEN** the legacy ID is reserved under the new derivation key and returned
  unchanged

#### Scenario: Legacy lossy ID belongs to a different native worktree

- **WHEN** two non-UTF-8 worktree paths share a lossy spelling and only one
  worktree has matching lifecycle ownership evidence for the pre-fix ID
- **THEN** the owned worktree keeps the legacy ID and the other worktree
  receives its native-path-derived ID

#### Scenario: Supported short templates distinguish native paths

- **WHEN** non-UTF-8 worktrees share the same lossy basename under
  `{worktree}` or `{repo}-{worktree}`
- **THEN** each generated ID includes a digest of its native path bytes

#### Scenario: Legacy generated ID has no ownership evidence

- **WHEN** no marker exists and the legacy ID has no matching local lifecycle
  record
- **THEN** the widened candidate is reserved, unless the legacy record conflicts
  with the expected owner or account, in which case resolution fails locally

#### Scenario: Canonical allocation collides

- **WHEN** a different identity key attempts to reserve an already-reserved ID
- **THEN** resolution fails locally and leaves the existing marker unchanged

#### Scenario: Marker authority is unavailable

- **WHEN** the marker or local ownership evidence is malformed, unreadable, or
  unavailable
- **THEN** provider construction and billable lifecycle calls are refused

#### Scenario: Explicit static IDs remain shared

- **WHEN** a configured ID has no expansion token
- **THEN** it bypasses the per-worktree marker; IDs up to 50 bytes retain the
  configured name, and longer token-free literals resolve to a deterministic
  DNS-safe ID derived from the literal, shared by new placements across
  worktrees

#### Scenario: Existing long static IDs are not migrated by generated markers

- **WHEN** a worktree already provisioned a sandbox from a token-free literal
  longer than 50 bytes using the prior worktree-hash clamping
- **THEN** the generated-identity marker does not preserve that old sandbox
  binding; resolving the new placement uses the shared ID derived from the
  literal, and upgrade migration requires separate verified local ownership
  handling
