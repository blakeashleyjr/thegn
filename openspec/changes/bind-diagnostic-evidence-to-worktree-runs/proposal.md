# Bind diagnostic evidence to canonical worktree runs

Linear: THE-518

## Why

The diagnostic path has improved since the original finding: worktree log tags
now use bounded, full SHA-256 digests of normalized native path bytes, and hook
allocation uses owner-only exclusive creation with cross-process collision
retry. Those are useful safeguards, but the path digest is still not THE-516's
repository/worktree identity or generation. Log and ring evidence cannot prove
which registered Git worktree instance produced it. Hook manifests still bind
to a digest of the worktree string, and completion reopens the artifact through
a path after allocation. Existing projection and test coverage also do not
prove a three-mode worktree/repository/all view or a genuinely separate artifact
from two processes.

This change defines a versioned evidence contract and divides implementation
into small, reviewable slices. Scoped evidence carries exact canonical IDs and
generation, while bounded labels are presentation only. Logs, crash-ring
records, copy/export, and hook artifacts use the same scope vocabulary. Legacy
evidence stays explicitly ambiguous.

## What Changes

- Add a versioned diagnostic scope record for process-global, repository-wide,
  exact worktree generation, and unknown/legacy evidence.
- Resolve scope from THE-516's canonical identity APIs; never infer identity
  from a basename, slug, lossy UTF-8 conversion, or shortened digest.
- Give the Logs panel exact “this worktree,” “this repo,” and “all” projections
  that are shared by rendering, counts, navigation, copy, and export. Preserve
  visible provenance in rendered and copied rows.
- Round-trip the versioned identity through text/JSON logs and crash-ring
  evidence without putting authority tokens in, or stripping them from, the
  user message body.
- Give every hook artifact a unique run ID and a bounded manifest containing
  event, canonical scope, start/end time, final outcome, and bounded output.
  Complete allocation, writing, finalization, and pruning relative to an
  owner-only opened directory, with no-follow operations and cross-process
  exclusive creation.
- Classify legacy log/ring/hook evidence as unknown; bound retained artifact
  count, age, component size, and aggregate bytes.

## Non-goals

- Changing hook trust policy, command execution, timeout behavior, or lifecycle
  ordering.
- Changing THE-516's identity semantics or deriving identities from remotes.
- Changing log redaction rules, terminal escaping, or support-bundle content
  beyond preserving the new evidence metadata and provenance.
- Implementing THE-119's external e2e artifact collector. This change provides
  deterministic bounded evidence and tests the in-repository export seam; the
  Muse-owned collector remains a separate dependency.

## Impact

- OpenSpec: adds requirements to `diagnostics` for persisted evidence scope,
  exact projection, and hook-run artifacts. It does not change the `workspace`
  spec.
- Code slices: `thegn-core` identity/evidence codecs and log/ring parsers;
  `thegn-host` attribution, panel projections, and hook artifact lifecycle.
- No config key, CLI verb, database schema, or help page is introduced by the
  contract. If implementation adds a user-facing scope selector, it must reuse
  the existing Logs control and update its existing help/tests rather than add
  a new command surface.
- THE-516's identity primitives are present in this branch
  (`RepositoryId`, `WorktreeId`, `WorktreeGeneration`, and registered-worktree
  inspection). The diagnostic integration must use those primitives. If the
  inspector cannot produce a canonical `WorktreeId` for a supported registered
  worktree state (including detached HEAD), the first slice adds the smallest
  typed constructor/accessor needed; it must not fall back to a path tag.
- This change blocks truthful completion of THE-119's deterministic crash and
  e2e evidence requirement until THE-119's runner-side collector copies the
  retained files before cleanup.
