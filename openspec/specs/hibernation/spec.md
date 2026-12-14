# Hibernation

## Requirements

### Requirement: Failed hibernation recovery is isolated per worktree

The host SHALL warn and apply the per-worktree failure backoff when a stale
`destroying` row cannot be completed because its environment, provider,
credentials, credential revocation, or provider destroy is unavailable. A row in
backoff SHALL NOT prevent recovery of another eligible row or selection of a
new hibernation candidate.

#### Scenario: A failed recovery does not block other worktrees

- **WHEN** one stale `destroying` row is in failure backoff and another
  worktree is eligible for hibernation
- **THEN** the host continues to select the eligible worktree
- **AND** the backed-off row is not retried until its backoff expires

#### Scenario: Recovery runs without a hibernation-enabled environment

- **WHEN** an old `destroying` row remains after its environment is removed or
  hibernation is disabled for every configured environment
- **THEN** the host still attempts recovery and reports unavailable environment
  or provider state
- **AND** a failed row enters per-worktree backoff
- **AND** the host skips new candidate selection only when no enabled
  environment can hibernate a worktree

### Requirement: Sidebar hibernation cache survives transient database errors

When refreshing the sidebar's hibernation set, the host SHALL log a database
read failure at debug level and return the cached set unchanged.

#### Scenario: A locked database does not clear hibernation badges

- **WHEN** a hibernation cache refresh cannot read the state database
- **THEN** the previous set of hibernated worktrees remains available to the
  sidebar
