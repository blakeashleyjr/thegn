# Tasks

Each numbered implementation slice is intended to merge independently. Keep
each slice to a few hundred changed lines where practical; split platform
adapters rather than hiding a multi-platform rewrite in one task. Every slice
adds its listed acceptance tests. Tasks 1–2 can proceed while THE-505 and
THE-251 are in flight, but they do not declare those dependencies satisfied.

## 1. Typed canonical package admission

- [x] 1.1 Add bounded typed package paths and a fallible request constructor in
      `thegn-core`; preserve documented defaults/override/extra ordering and use
      bounded near-linear deduplication.
- [x] 1.2 Add boundary limits for count, per-value bytes, aggregate input bytes,
      and rendered flake bytes; reject before rendering allocation or effects.
- [ ] 1.3 Integrate authoritative config-admission rules from THE-505 when
      available; until then, label local checks as defense in depth.
- [ ] 1.4 Acceptance tests: valid dotted paths map to one attribute; injection,
      empty/traversal components, and every one-over limit produce `Rejected`;
      at-limit input completes with deterministic canonical output and preserved
      semantics.

## 2. Canonical identity and bounded manifest schema

- [ ] 2.1 Define versioned identity and manifest types with strict field, byte,
      and collection limits; encode each identity field with an unambiguous length.
- [ ] 2.2 Bind exact generated flake bytes, systems, pinned nixpkgs revision,
      canonical packages, policy/schema, and Nix executable/feature identity into
      a full cryptographic digest.
- [ ] 2.3 Acceptance tests: changing each identity field changes the digest;
      field-boundary ambiguities do not collide; malformed, oversized, duplicate,
      and unknown-version manifests are rejected.

## 3. Secure cache-root and generation filesystem primitives

- [ ] 3.1 Add a host-side opened-root abstraction with no-follow traversal and
      owner, type, mode/ACL, and link-count validation for each component and leaf.
- [ ] 3.2 Add isolated Unix and native Windows implementations; unsupported
      guarantees return a typed error rather than falling back to shell checks.
- [ ] 3.3 Acceptance tests: symlink/reparse components and leaves, wrong owner,
      mode, type, link count, root replacement, and out-of-root paths fail closed
      on Linux, macOS, and Windows runners.

## 4. Process-shared lease and durable immutable publication

- [ ] 4.1 Add deadline-bounded OS-backed per-digest leases with crash release;
      do not use age-only stale lease stealing.
- [ ] 4.2 Add unique exclusive same-filesystem staging, file and directory
      flushes, atomic whole-generation publication, and safe recovery/quarantine
      for incomplete staging.
- [ ] 4.3 Acceptance tests: two processes for one digest converge; different
      digests remain isolated; fault injection at create/write/flush/rename leaves
      either the prior generation or a non-authoritative stage; killed lease
      owners recover without deleting a live generation.

## 5. Bounded Nix execution and typed materialization outcomes

- [ ] 5.1 Integrate the shared credential-free bounded process-tree API from
      THE-251 for pin resolution, lock, evaluation/realization, and closure query.
- [ ] 5.2 Expose `Ready`, `Cold`, `Rejected`, `LockFailed`, `EvalFailed`,
      `TimedOut`, `OutputLimited`, and `Corrupt` with bounded diagnostics and
      retryability.
- [ ] 5.3 Acceptance tests: nonzero lock/eval, deadline, output limit, process
      tree cleanup, and credential stripping map to the exact outcome and leave
      no ready marker.

## 6. Closure-bound readiness and caller migration

- [ ] 6.1 Collect a canonical realized devShell closure identity and bind it,
      platform, lock, manifest, and executable identity into the ready record.
- [ ] 6.2 Migrate `envplan` provisioning, host provisioning, and pane-entry
      reuse to the native generation API; remove unconditional-success and
      path-only readiness behavior. Required steps accept only `Ready`; warm-only
      deferral is explicit and visible.
- [ ] 6.3 Acceptance tests: exact generation reuses; changed lock, platform,
      policy, closure, manifest, or executable fails reuse; required failures do
      not mark provisioning complete; optional `Cold` is visible and retryable.

## 7. Bounded retention and legacy FNV quarantine

- [ ] 7.1 Add byte- and count-bounded GC under the trusted root, using leases
      and reference checks before deletion.
- [ ] 7.2 Detect legacy short-FNV directories without adopting them; quarantine
      only after safe no-follow ownership checks, otherwise leave and report.
- [ ] 7.3 Acceptance tests: live/referenced entries survive, stale eligible
      generations are reclaimed within configured bounds, ambiguous entries are
      retained, and legacy directories cannot satisfy current readiness.

## 8. Cross-platform and authority-separation acceptance

- [ ] 8.1 Add native Linux, macOS, and Windows/provider tests for serialization,
      publication, interruption recovery, reuse, and retention; document any OS
      primitive that cannot meet the contract and keep that platform fail-closed.
- [ ] 8.2 Add an autonomous-worker two-worktree test proving one admitted
      authority cannot alter the generation consumed by another.
- [ ] 8.3 Run fault injection over every publication/eval boundary and verify
      the ready record is never authoritative for a partial generation.
