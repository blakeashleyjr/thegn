# Make synthesized Nix toolchains transactional

Linear: THE-521

## Why

The synthesized Nix toolchain path has gained bounded package parsing, a
versioned SHA-256 identity, a per-digest shell lease, and surfaced provisioning
failures. Its materializer still runs as generated shell and treats one
mutable directory as both the cache entry and the active generation. Shell
pathname checks cannot establish a trusted root against replacement races,
and a lock or flake update can invalidate files while another consumer is
evaluating them. The manifest does not bind canonical package input or policy
and platform fields, readiness does not bind the realized closure, and the
callers cannot represent the required typed outcomes. There is no bounded
retention or safe handling for legacy FNV entries.

This change specifies a native, generation-based materialization boundary.
`thegn-core` remains responsible for pure admission, canonical identity inputs,
and result types. The host layer owns secure filesystem operations and Nix
process execution. Provisioning and pane entry consume only verified immutable
generations.

## What Changes

- Admit package inputs as bounded Nix attribute paths and reject invalid or
  over-limit input before any filesystem or process effect. Canonicalize and
  deduplicate in bounded near-linear work.
- Give each exact build plan a versioned cryptographic identity that covers
  generated flake bytes, canonical packages, supported systems, pinned nixpkgs
  identity, policy/schema, and Nix executable and feature choices.
- Store generations beneath a verified owner-only root. Bind each generation
  to a bounded manifest, serialize builders with a process-shared lease, and
  publish complete staged artifacts durably and atomically without mutating a
  generation that may be in use.
- Run lock, realization, and identity collection through the shared bounded,
  credential-free process-tree boundary. Return typed outcomes and make a
  required provisioning failure visible and retryable.
- Bind readiness to the manifest, platform, lock, and realized devShell
  closure. Reuse only an exact ready generation; make warm-only deferral an
  explicit policy.
- Add bounded retention and safely quarantine ambiguous legacy FNV entries.
- Cover interruption, concurrency, tampering, and platform-specific filesystem
  behavior, including autonomous worktree authority separation.

## Dependencies and sequencing

Authoritative global/profile configuration admission depends on THE-505.
Bounded Nix process-tree execution depends on THE-251. The early slices in this
change add boundary-local checks and contracts, but must not claim either
dependency is complete. The caller migration and full readiness guarantee land
only after their contracts are available. Each task is a separately mergeable
slice with its own acceptance evidence.

## Impact

- Spec delta: `sandbox` synthesized toolchain admission, identity, storage,
  publication, execution, readiness, and retention.
- Code expected by implementation slices: pure contracts in `thegn-core` and
  a native materializer in `thegn-host`; no filesystem or process substrate
  moves into core.
- No user-facing command or configuration key is added by this specification.
- Existing shell-script materialization is transitional and must not be
  described as satisfying the native filesystem, closure, or crash guarantees.
