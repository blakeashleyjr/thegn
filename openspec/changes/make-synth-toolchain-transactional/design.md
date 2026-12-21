# Design

## Current boundary and retained work

At the audited commit `299fc13`, `crates/thegn-core/src/toolchain.rs` rendered
configured strings directly into Nix syntax, used a truncated FNV identity,
and generated a best-effort shell script. The current branch has already
replaced those specific behaviors: `parse_nix_attr_path` and bounded package
limits are in `toolchain.rs`; `synth_hash` uses length-delimited SHA-256 over
the flake, policy, and invocation constants; `synth_dir_script` has a lease,
manifest/ready records, and nonzero failures. Current coverage is still
primarily source-level and shell-oriented.

The remaining acceptance gap is not closed by adding more shell checks. Shell
tests of `-L`, `mkdir`, `mv`, and `trap` cannot prove that a pathname component
was not replaced between check and use, that the directory belongs to the
expected principal, or that publication survives a crash. A new host-side
materializer is required. Keep the existing pure core package/rendering pieces
as migration inputs until all callers use the native contract; then remove the
script interface in a separate cleanup slice.

## Ownership and module boundary

- `thegn-core` owns package admission and canonicalization, bounded manifest
  data types, the identity schema, and a typed materialization result. It must
  remain free of OS filesystem and process APIs.
- `thegn-host` owns root verification, no-follow filesystem operations,
  process-shared leases, staging/publication, Nix invocation, closure
  collection, and retention. Platform-specific operations sit behind a small
  internal filesystem/lease interface with native Unix and Windows
  implementations; unsupported guarantees fail closed.
- The provisioning planner carries an admitted request and its required vs
  warm-only policy to the host materializer. It must not turn a typed failure
  into a successful provisioning step. Host-backed worktree entry must ask the
  same materializer for a verified generation rather than reconstruct a cache
  path from package strings.
- The shared process API from THE-251 is the only Nix execution path. Do not
  add another command runner or pass credentials through its environment.

## Admission and canonical identity

Represent a package as parsed path components, not an unchecked `String`.
Accept only the explicitly supported nixpkgs attribute grammar. Reject
whitespace, empty components, traversal-like components, interpolation,
comments, operators, delimiters, and values above the per-string limit.
Enforce per-language/list count, total count, and aggregate input byte limits
both at authoritative config admission (THE-505) and when constructing the
materializer request. This second check is a trust-boundary defense, not a
replacement for config admission.

Preserve the documented language/default/extra precedence while deduplicating
with a bounded set. Sort only the canonical identity representation if
ordering is not semantically meaningful; otherwise encode the preserved order
explicitly. Enforce a maximum rendered flake byte count before allocation or
process effects. Rejection is typed and includes bounded, redacted diagnostic
metadata rather than silently omitting/truncating entries.

The versioned identity is over a canonical, length-delimited encoding of:

1. exact generated flake bytes, including the explicit system matrix and
   pinned nixpkgs input identity;
2. canonical admitted package paths and package-admission policy version;
3. identity/manifest schema and materializer policy versions; and
4. selected Nix executable identity and feature/flag choices that affect
   locking or evaluation.

Resolve the nixpkgs revision before selecting the final generation digest, so
the generated flake and lock refer to one pinned input rather than the moving
`nixos-unstable` name. Use a full cryptographic digest as authority. The
human-readable directory prefix may include a schema version but must not
truncate the authoritative digest.

## Manifest, trusted root, and immutable generations

Open the cache root once and validate each component from that handle, without
following symlinks/reparse points. Require expected owner, restrictive mode or
ACL, directory type, and acceptable link count; reject replacement or
revalidation mismatch. Keep these checks in the host abstraction and test
them on every supported OS. Never use `$HOME` string checks as proof of root
ownership or containment.

Each generation directory is named by the full digest and is immutable after
publication. Its bounded manifest binds the full digest, canonical packages,
system/platform, nixpkgs identity, policy/schema versions, Nix executable
identity, and exact artifact hashes. Parse manifests with strict size and
field limits; unknown versions, duplicate fields, malformed values, and
mismatches are corruption, not cache misses.

Acquire a process-shared per-digest lease before inspecting an existing
generation or preparing a replacement. Lease waits have a deadline; ownership
is tied to an OS primitive or recoverable OS-held lock, not a stale directory
whose owner cannot be proven. A crashed owner releases the lock through the OS.
Do not steal a lease based only on age or delete files used by a live process.

Build into a unique, exclusive staging directory on the same filesystem.
Write flake, lock, manifest, and ready record through no-follow handles; flush
file data and containing directories before/after atomic publication. Publish
the entire generation under a previously unused final name. If a digest already
has a complete matching generation, verify and reuse it; if it has a mismatch,
quarantine it and return `Corrupt` rather than overwrite it. A failure or kill
leaves either the prior generation authoritative or an unreferenced staging
directory that recovery can safely quarantine.

## Nix execution and typed outcomes

Use the shared credential-free bounded process-tree API for input resolution,
`nix flake lock`, realization, and closure identity collection. Apply explicit
deadline, combined output, and environment limits. Never use shell interpolation
for paths or package data; pass paths as argv elements. Ensure the admitted
target and process environment do not expose broader provider/host authority.

Return the specified typed outcomes: `Ready`, `Cold`, `Rejected`,
`LockFailed`, `EvalFailed`, `TimedOut`, `OutputLimited`, and `Corrupt`. Include
bounded diagnostics and whether retry can help. A required toolchain step
completes only with `Ready`; optional warm-only policy may return `Cold` and
defer work, but the policy and deferral must be visible in provisioning state
and pane entry. Lock/eval/process errors remain failure outcomes; they must not
be represented as success or as an absent optional cache.

## Readiness and closure binding

Resolve and lock the pinned input before realization, then realize the exact
devShell for the selected platform. Collect a stable closure identity from the
realized derivation/output and its recursive store path metadata using Nix's
structured output, not a transient shell environment dump. Define the
canonical encoding and supported Nix versions in implementation tests.

The ready record is published last and binds the full manifest digest, flake
and lock hashes, platform/system, Nix executable identity, and closure
identity. Reuse requires all fields to agree and every referenced artifact to
be a regular no-follow file with expected ownership and size. Pane entry does
not evaluate a path based only on a ready marker or a directory name.

## Retention and legacy cache

Retention is bounded by both entry count and bytes. Only remove a generation
when no lease is held and no registered/current reference names it; take the
same digest lease while rechecking those facts and deleting. If liveness or
ownership is ambiguous, keep the entry. Existing short FNV-named directories
are legacy/untrusted: never adopt them as current generations. Move them to a
quarantine namespace only after no-follow ownership checks, or leave them
untouched and report them for operator cleanup when safe quarantine cannot be
proven. GC itself is best-effort and must never turn a valid materialization
into failure.

## Failure and recovery invariants

- Invalid or over-limit packages fail before filesystem or process effects.
- Two builders for one digest produce one complete authoritative generation;
  builders for different digests never share mutable artifacts.
- A crash at any stage cannot publish `Ready` without all matching artifacts
  and a realized closure identity.
- Root, component, leaf, manifest, lease, platform, or artifact ambiguity fails
  closed as `Corrupt` (or `Rejected` before effects).
- Cleanup and GC never follow links, cross the opened root, or remove a live or
  referenced generation.
- The old shell materializer is not a security-compatible fallback. Until the
  native path is available for a placement, required synthesis must fail
  visibly; only an explicitly configured warm-only path can defer.
