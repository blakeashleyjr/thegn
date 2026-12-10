# THE-2957 gate report

## Clippy

- No Clippy errors were reported in the supplied gate output.

## Failing tests

- `thegn-host::bin/thegn help::render::tests::help_golden_index`
  - Cause: this lane added `[[projects]]` between `[[workspaces-and-worktrees]]` and `[[keybindings]]` in the index's “Start here” list. The current integration version of `help_golden_index` expects the rendered titles for Getting started, Projects & worktrees, and Keybindings to appear consecutively and in that order. The renderer labels bare page links with their registered page titles, so the extra Projects row broke that expected sequence.
  - Fix: moved `[[projects]]` after `[[keybindings]]`, preserving the golden sequence and the new page's reachability.
  - Regression coverage: the existing `help_golden_index` was the failing test; the lane's reachability ratchet also verifies links from the index.

## Verification and uncertainty

- Did not run Cargo, just, nix, rustc, or any build/test command, as requested.
- `git diff --check` passed before commit.
- No unresolved behavior questions. The integration branch's current `render.rs` golden test was read directly to verify the expected sequence.

## Fix commit

- `fc3a541cbe` — `docs/help/index.md`
