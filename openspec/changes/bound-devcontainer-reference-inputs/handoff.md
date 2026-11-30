# THE-520 slice handoff

## Scope and evidence

Base branch `main` was checked at `2a7f8d358534213e17a7938502a36d99b483837f`;
the worktree's audited devcontainer paths matched `main`. Main already contains
bounded discovery and parser inputs, v2 byte-preserving SHA-256 devcontainer
IDs, in-repository symlink containment, Compose-internal closure hashing, and
bounded build-context hashing (`crates/thegn-core/src/sandbox_build.rs` and
`devcontainer_overlay.rs`).

This slice adds a 1 MiB config read cap, an 8 MiB per-reference cap, and a
64 MiB aggregate cap in `crates/thegn-host/src/devcontainer_provider.rs`.
The focused regressions accept an exactly-at-limit Dockerfile and aggregate
closure, and refuse one-byte-over reference and config inputs. OpenSpec
captures these limits in `specs/devcontainer/spec.md`.

## Verification

- `rustfmt --edition 2024 crates/thegn-host/src/devcontainer_provider.rs`:
  passed.
- `git diff --check`: passed after review fixes.
- Mac bridge `cargo check -p thegn-host`, `cargo clippy -p thegn-host
  --all-targets -- -D warnings`, and focused nextest: each exited 3 before
  shipping or compilation because SSH rejected `/home/blake/.ssh/config` for
  bad owner or permissions.
- Delivery index registers this verification-gated slice. THE-520 remains
  outside the reviewed active issue inventory; its tracker lookup failed
  because the local daemon was unavailable, so the index records that
  ownership-reconciliation blocker rather than guessing a project.

## Remaining THE-520 work

- Bind source identity to canonical repository/worktree generation from
  THE-516, and include that identity in the effective trust snapshot.
- Pin and revalidate the exact inode/topology of configs and referenced files
  across approval and immediately before provider effects; current closure
  digests detect content changes but do not eliminate replacement races.
- Carry typed root-relative path authority through Dockerfile, context,
  Compose, mount, and workspace lowering, including effective substitutions.
- Persist an exclusive owner record for every ID-derived volume/resource,
  require exact owner/policy/image agreement on reuse, generation-fence
  deletion, and define safe migration for legacy IDs.
- Complete cross-platform concurrent edit/approval/launch, crash/restart,
  migration, and container-volume isolation tests.

The tracker daemon reports THE-520 outside the reviewed active inventory, and
`issues_get` could not reach the daemon. AgentMemory is not exposed in this
session, so this handoff records the source paths, base commit, decisions, and
verification blocker locally.
