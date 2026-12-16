# THE-3630 fix-pass handoff

Base implementation commit: `fe62699c839cbf848df9f435b5f0b533c73d241c` (`fix(panel): show unavailable CPU and approval cues in Full view`). The fix pass is left uncommitted for primary review.

## Decisions and changes

- Fixed the telemetry regression fixture to mutate `PanelUi.width`; `PanelUi` has no `Clone` implementation.
- Changed Normal and Half notification `a` hints to `clear all`, matching Full and the status-bar label. The earlier report's claim that this mismatch was intentionally left alone was incorrect.
- Moved the Full Approvals heading outside the cursor-windowed notification list. The scrolled list therefore retains original visible-item hit indices and computes overflow using notification rows only.
- Put Full approval hints first in the footer so `y` and `n` remain visible when a 40-column row is clipped.
- Kept the three original dropped findings: remote health is appended after the local sampling placeholder; disk mount strings are sanitized before measuring width and the control-character case has coverage; Symbols notes are sanitized by `seg` on the rendered path.

## Regression coverage

- `half_and_full_views_do_not_render_missing_cpu_as_zero` remains in place with a repaired fixture.
- `full_view_labels_approval_group_and_shows_approval_hints` remains in place.
- `full_scrolled_approval_window_keeps_heading_and_original_hits` checks a 30-approval list at cursor 20 and a 20-row body: heading placement, `hit == None`, hit index 20, 14 above, and 3 more.
- `full_narrow_footer_paints_approval_shortcuts_before_clipping` checks the 40-column footer after `seg::draw_line` paints and clips it.

## Verification and open items

- The required lint-ratchet script printed `ratchets-done` without any `ERROR` lines.
- Builds and tests, including the `thegn-host` crate suite, were not run because the lane prohibits build/test commands. Results are pending central verification.
- No source-level compile concern remained after checking the changed API signatures and existing call patterns. The change is not compiled in this lane.
- The designated state handoff directory `/home/blake/.local/state/thegn/worktrees/d3f607007f766e136eb65ed7503146a961c20030b9617ac3b771959f8fb759b2/pipeline/THE-3630/` could not be created because the state filesystem is read-only. This repository handoff is the writable fallback.
- AgentMemory is not exposed as a write tool, and the installed `agentmemory` CLI has no save command. After committing, the primary should record the final commit and source paths under `project=thegn`.
- Final commit hash and crate-suite results remain open.
