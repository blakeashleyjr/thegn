# THE-327 gate follow-up

This pass used source and Git inspection only. Per request, it did not run `cargo`, `just`, `nix`, `rustc`, or any build/test command. The Thegn CLI context commands could not run because the local configuration reported that stored hosts are unavailable.

## Reviewer findings

1. **Share-state ownership across startup and cleanup — still open.** The lane creates and verifies an owner manifest, and cleanup compares against the manifest it read at startup. However, production callers still pass a `PathBuf`; startup snapshots the manifest instead of carrying the identity and directory handle from preparation. A missing manifest can still be accepted as the expected `None`, and path-based operations can race a directory replacement. This needs an API change to carry a prepared state handle through both production startup paths and cleanup, plus the requested missing/foreign-manifest and directory-replacement regressions. I did not make a partial change because it would leave the path-replacement race in place.

2. **Concurrent publication — fixed and deterministic regression added.** `share_state_dir_at` stages a complete owner manifest in a temporary directory and publishes the directory by rename, removing the old fixed polling windows. Added `concurrent_share_state_creation_waits_out_a_staged_publisher`, which pauses the first creator after its manifest is written and lets a contender publish before resuming the first creator. Both must resolve to the same complete manifest-owned directory.

3. **Linked-worktree repository identity — already resolved in this lane.** The current implementation reads `.git` and `commondir` through bounded regular-file reads and preserves native path bytes. `linked_worktree_repository_identity_preserves_non_utf8_common_dir` verifies the resolved common-directory component independently of the worktree path.

4. **CLI and lifecycle worktree keys — left unchanged as integration-base code.** The lane commits do not modify `crates/thegn-host/src/cmd/share.rs` or `crates/thegn-host/src/share.rs`. The CLI still uses lossy strings for its persisted key, and the supervisor receives text before state lookup. These entry-point alias/non-UTF-8 cases remain open; they were not introduced by the lane's service-only changes.

5. **Missing worktree identity — already resolved in this lane.** `canonical_worktree_identity` canonicalizes the longest existing prefix and appends the missing suffix. The identity test compares a missing worktree addressed through a real parent and its symlink alias.

6. **Long path component bound — already resolved in this lane.** The identity test creates a valid nested worktree with an encoded path longer than 255 bytes, verifies state creation succeeds, and checks the resulting component remains under 100 characters.

## Uncertainty and verification

- Findings 1 and 4 remain open; this report does not claim the lane passes the full review.
- No build or tests were run by explicit instruction. `git diff --check` is the only verification performed for this follow-up.
