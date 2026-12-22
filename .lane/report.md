Verdict: done

## Fixed

- `crates/thegn-core/src/builder_image.rs`: switched both anchored image digest reads to `RootedDir::read_regular`, the current merged API; `synthesized_input_hashes_through_held_parent_after_swap` covers the anchored read behavior.

## Findings

None.

## Checked

- Read `AGENTS.md`, the builder image source and its tests, `fsperm::RootedDir` on `tg/lanes-trial`, and `docs/help/builders.md`; the current rooted read API is `read_regular`, which preserves no-follow regular-file reads, and the lane's parent-swap regression test exercises the relevant behavior.
- No matching builder image OpenSpec document was present.
- Build and tests were not run, as instructed.
