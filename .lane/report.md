# THE-2923 gate fixes

## Clippy errors

- `crates/thegn-host/src/frame_write.rs`, `diff_flush_equals_full_render_after_tab_close`: `FrameModel::default()` was followed by assigning `tabs`, triggering `clippy::field_reassign_with_default`. Initialize `tabs` in the struct literal with `..Default::default()`.
- `crates/thegn-host/src/frame_write.rs`, `diff_flush_equals_full_render_after_overlay_dismiss`: same cause; initialize the single tab in the struct literal.
- `crates/thegn-host/src/frame_write.rs`, `diff_flush_equals_full_render_after_resize`: same cause; initialize the single tab in the struct literal.
- `crates/thegn-host/src/frame_write.rs`, `diff_flush_equals_full_render_after_sidebar_collapse`: same cause; initialize `sidebar_rail: false` in the struct literal.

## Failing tests

The supplied gate output contained no failing test names or panic messages, so there were no test failures to investigate or change.

## Verification and open questions

- `git diff --check` passed.
- No build, clippy, or test command was run, as requested. The central gate result after this fix is therefore unverified in this worktree.
- The thegn info/context commands could not read the state database because its schema lock is on a read-only filesystem. No issue handoff path was available, and AgentMemory was not exposed in this session.
- No behavior or renderer expectations were changed.
