Verdict: done

## Fixed

- `crates/thegn-core/src/builder_image.rs:387`: `input_digest_anchored_after_open` called the removed `RootedDir::open_regular_nofollow`; it now reads through `read_regular_entry` and hashes the returned bytes. The existing `synthesized_input_hashes_through_held_parent_after_swap` test covers hashing a pinned parent after a path swap.
- `crates/thegn-core/src/builder_image.rs:404`: `file_digest_anchored` called the same removed API; it now uses `read_regular_entry` while retaining no-follow metadata handling. The existing symlink and anchored-parent tests cover the relevant behavior.

## Findings

None.

## Checked

Read `builder_image.rs` and its anchored-path tests, and checked the merged `RootedDir::read_regular_entry` implementation in `fsperm.rs`; no further gate errors were provided. Build and test commands were not run as instructed.
