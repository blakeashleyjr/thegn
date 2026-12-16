## ADDED Requirements

### Requirement: Synthesized toolchains use admitted immutable generations

Before filesystem or process effects, thegn SHALL parse every configured
synthesized package as a bounded Nix attribute path and reject invalid or
over-limit input. Admission SHALL enforce per-list, per-string, aggregate, and
rendered-source bounds both at authoritative configuration admission and at
the materialization boundary. Canonicalization SHALL use bounded near-linear
work and preserve the documented package ordering semantics.

The cache identity SHALL be a versioned full cryptographic digest over the
exact generated flake bytes, canonical package input, system/platform matrix,
pinned nixpkgs input identity, policy and schema versions, and relevant Nix
executable and feature choices. A generation manifest SHALL bind that full
identity and canonical input. A mismatched or malformed manifest SHALL be
treated as corruption, never as a cache hit.

Materialization SHALL run in a native host boundary beneath an opened,
owner-validated trusted root. Every path component and leaf SHALL be checked
without following symlinks or reparse points. Thegn SHALL serialize each digest
with a process-shared, deadline-bounded lease that records its owner and can
reclaim a dead or sufficiently old lease, then publish a complete immutable
generation from unique staging with durable atomic publication. It SHALL NOT
replace or delete a generation that may be live or referenced.

Nix lock, realization, and closure identity operations SHALL use the shared
credential-free bounded process-tree API. The materializer SHALL return typed
`Ready`, `Cold`, `Rejected`, `LockFailed`, `EvalFailed`, `TimedOut`,
`OutputLimited`, or `Corrupt` outcomes. Required provisioning SHALL complete
only on `Ready`; warm-only deferral SHALL be explicit, visible, and retryable.

A ready record SHALL bind the exact manifest, flake and lock, platform, Nix
executable identity, and realized devShell closure identity. Reuse SHALL
require exact agreement and verified regular files. Retention SHALL be bounded
and SHALL NOT delete live or referenced generations. Legacy short-FNV
directories SHALL never be adopted as current generations and SHALL be
quarantined only when ownership and no-follow checks are conclusive.

#### Scenario: Invalid input is rejected before effects

- **WHEN** package configuration contains Nix expression syntax, a forbidden
  path component, or a value above any admission limit
- **THEN** materialization returns `Rejected` before opening or creating cache
  state and before starting a process

#### Scenario: A generation is reused only when its full identity agrees

- **WHEN** a cache directory has a matching name but its manifest, pinned
  input, platform, policy, artifact hashes, or closure identity differs
- **THEN** thegn rejects it as `Corrupt` and never evaluates it as the requested
  toolchain

#### Scenario: Concurrent builders publish one complete generation

- **WHEN** separate processes materialize the same admitted digest concurrently
- **THEN** they serialize on the shared lease and observe one fully published
  immutable generation, while interruption leaves no partial ready generation

#### Scenario: An interrupted builder does not leave a permanent lease

- **WHEN** a process dies while holding a synthesized toolchain lease
- **THEN** a later builder can reclaim the stale lease and continue after
  verifying that its owner is gone or the lease has exceeded the stale bound

#### Scenario: Required Nix failure remains a provisioning failure

- **WHEN** lock, evaluation, realization, deadline, or output limits fail for a
  required synthesized toolchain
- **THEN** the typed failure remains visible and provisioning is not recorded as
  complete

#### Scenario: Warm-only policy defers explicitly

- **WHEN** an operator selected warm-only synthesis and the toolchain is cold
- **THEN** thegn returns visible `Cold` status and allows the documented
  deferred path without recording the generation as ready

#### Scenario: Retention cannot remove a live generation

- **WHEN** bounded retention considers an entry with a lease or active reference
- **THEN** the entry is preserved; an ambiguous legacy short-FNV entry is never
  used as a current generation
