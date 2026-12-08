# THE-2932 gate fix report

## Clippy errors

- None were reported by the central gate.

## Failing tests

- `thegn-host::bin/thegn chrome::tests::panel_width_chip_click_expands_and_tab_click_stays_a_tab`
  - Cause: the lane added a paint assertion that rejected every whitespace cell inside the width chip's hit span. The Normal width label can contain intentional spaces (for example, the `e more` hint), and `tab_bar_row` defines `ColHit.cols` over the complete rendered label width, including those cells.
  - Fix: compare the painted cells for the full hit span to the text assembled from the same `PanelFrame` row used by the renderer. Keep the per-cell assertions that every column in that span hits `Expand` and never a tab.
  - Verification: not run, per instruction not to run cargo, just, nix, rustc, or build/test commands. The central report identifies the single failing test; the other listed test passed.

## Other notes

- `just agent-context THE-2932` and `thegn info` could not open the thegn state database because `/home/blake/.local/state/thegn/thegn.db.schema.lock` is on a read-only filesystem. No per-worktree handoff directory was available from that command.
- No AgentMemory tool is exposed in this session, so this report is the available local record.
- No remaining questions.

## Source and commit

- Source: `crates/thegn-host/src/chrome_tests.rs` (`panel_width_chip_click_expands_and_tab_click_stays_a_tab`).
- Commit: `5b0aa1d16c` (`fix(THE-2932): gate panel width chip paint assertion`).
