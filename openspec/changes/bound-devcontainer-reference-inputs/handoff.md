# THE-520 slice handoff

## Scope and evidence

Base branch `main` was checked at `2a7f8d358534213e17a7938502a36d99b483837f`;
the worktree's audited devcontainer paths matched `main`. Main already contains
bounded discovery and parser inputs, v2 byte-preserving SHA-256 devcontainer
IDs, in-repository symlink containment, Compose-internal closure hashing, and
bounded build-context hashing (`crates/thegn-core/src/sandbox_build.rs` and
`devcontainer_overlay.rs`).

The slice adds 1 MiB config, 8 MiB per-reference, and 64 MiB aggregate read
caps in `crates/thegn-host/src/devcontainer_provider.rs`. It also upgrades
`${devcontainerId}` to hash the canonical repository root in
`crates/thegn-core/src/devcontainer.rs`. `devcontainer_select.rs` captures the
selected config's Unix device/inode chain while reading the approved bytes;
`handlers/repo_trust.rs`, `devcontainer_startup.rs`, and
`devcontainer_provider.rs` carry and revalidate that identity before provider
preparation and session reuse. This rejects same-byte replacement and parent
directory swaps before provider snapshot creation.

Regression coverage includes exact/over read budgets, canonical root aliases,
selected identity replacement, provider refusal before snapshot creation, and
a same-content replacement at the startup pre-spawn barrier in
`crates/thegn-core/src/devcontainer.rs`, `devcontainer_select.rs`,
`crates/thegn-host/src/devcontainer_provider.rs`, and
`platform/devcontainer_startup_tests.rs`. OpenSpec documents the bound identity
behavior in the in-flight devcontainer change.

## Verification

- `rustfmt --edition 2024` on changed Rust files: passed.
- `git diff --check`: passed after review fixes.
- Mac bridge `cargo check -p thegn-core`: exited 3 before shipping or
  compilation because SSH rejected `/home/blake/.ssh/config` for bad owner or
  permissions. Check, clippy, and focused nextest for both changed crates remain
  required and could not be completed through the bridge.
- Delivery index registers this verification-gated slice. THE-520 remains
  outside the reviewed active issue inventory; its tracker lookup failed
  because the local daemon was unavailable, so the index records that
  ownership-reconciliation blocker rather than guessing a project.

## Remaining THE-520 work

- Bind source identity to the canonical repository/worktree generation from
  THE-516 and include that identity in the effective trust snapshot. This slice
  canonicalizes the ID root but does not yet bind Git worktree generation.
- Pin and revalidate exact inode/topology for referenced Dockerfile, Compose,
  and context inputs. This slice fences the selected config and its path chain;
  referenced closure members remain content-digest checked.
- Carry typed root-relative path authority through Dockerfile, context,
  Compose, mount, and workspace lowering, including effective substitutions.
- Persist an exclusive owner record for every ID-derived volume/resource,
  require exact owner/policy/image agreement on reuse, generation-fence
  deletion, and define safe migration for legacy IDs. This needs a coordinated
  DB schema migration and provider cleanup/reuse contract beyond this slice;
  no migration was added without the full ownership protocol.
- Add concurrent edit/approval/launch, crash/restart, migration, and
  container-volume isolation tests. The bridge was unavailable for compile and
  runtime evidence.

The tracker daemon reports THE-520 outside the reviewed active inventory, and
`issues_get` could not reach the daemon. AgentMemory is not exposed in this
session, so this handoff records the source paths, base commit, decisions, and
verification blocker locally.
