# THE-2434 handoff

Base checked first: `HEAD == origin/main == 51f84e5d2a502e623eb67be2fef4f3d5c99a8629`; branch-only diff was empty. Source and archived OpenSpec review found no existing worktree-vs-HEAD image comparison implementation.

## Delivered slice

- Added `crates/thegn-host/src/image_baseline.rs` and registered it from `crates/thegn-host/src/main.rs`.
- `read_head_image` resolves the supplied worktree's `HEAD` once, looks up only the exact literal relative image path, accepts only regular blobs, and returns commit id + blob id + bytes together.
- Uses `git --no-replace-objects --no-lazy-fetch` through `preview_jobs::bounded_capture`, with 3-second per-command deadline and 32 MiB + 1-byte capture bound. Rejects unsafe/non-image paths. Missing tracked path returns `None`; it does not modify checkout/index.
- Added tests for committed vs edited bytes, added/missing and renamed paths, independent worktrees with same path but different HEADs, refresh after HEAD advances, unsafe paths/non-image paths, unavailable repo, and size limit.
- Added OpenSpec delta under `openspec/changes/compare-worktree-image/` with behavior and follow-ups.

## Verification

- `git diff --check`: passed.
- Required Mac bridge commands attempted:
  - `cargo check -p thegn-host`
  - `cargo nextest run -p thegn-host image_baseline::tests`
  - `cargo clippy -p thegn-host --all-targets -- -D warnings`
- All three were blocked before source shipment: `ssh: Could not resolve hostname the Mac build host: Temporary failure in name resolution`. No local Cargo/Just/Nix build was run, per task instruction. Compilation and tests remain unverified until the bridge resolves.

## Precise follow-ups

1. Connect the tracked-image preview action to this reader using the active authorized worktree root and the existing off-loop preview worker.
2. Add the viewer labels and explicit added-image, unavailable-history, and baseline-decode-failure states; expose deliberate refresh when HEAD changes.
3. Decode both images off-loop and implement side-by-side placement with synchronized fit/zoom/pan for different dimensions; live refresh must replace only the worktree image.
4. Exercise end-to-end behavior, including mismatched dimensions, unavailable history, and baseline decode failure, on a graphics-capable terminal.

AgentMemory: saved project=`thegn` memory `mem_mx4f713b_90f0fd541d75`, citing base commit `51f84e5d2a502e623eb67be2fef4f3d5c99a8629` and source paths.

The configured per-worktree state directory printed by `just agent-context THE-2434` is currently on a read-only filesystem, so this handoff is stored beside the OpenSpec change instead.

## Review pass

- Base `51f84e5d2a502e623eb67be2fef4f3d5c99a8629` is `origin/main`; it has no image-comparison implementation.
- Review changed `trim_line` to use an explicit character predicate and added a test for a repository with no commits (unavailable history).
- Added the active OpenSpec delivery entry. `delivery_state.py validate` now reports only the pre-existing expired `add-egress-policy-core` archive window.
- Required Mac bridge check, clippy, and targeted nextest were each attempted; each failed before shipment because `the Mac build host` did not resolve. Compilation and tests remain unverified.
- The delivered reader is still unconnected to a comparison action. Follow-ups above remain required for full acceptance.
