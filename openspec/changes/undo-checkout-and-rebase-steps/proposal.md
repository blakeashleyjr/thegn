# Undo checkouts and rebases as single, walkable steps

Linear: THE-3529 (HUNT-core-83 follow-ups)

## Problem

- Undoing a checkout ran `git checkout <from>` with no provenance, so its
  reflog entry read as a fresh user checkout: a second `z` toggled back to the
  branch instead of undoing the action before the checkout, and redo after a
  checkout undo found nothing.
- Every `rebase (start|pick|…)` reflog entry counted as its own user action,
  so undoing a rebase of N commits took N+1 presses, each landing on a
  half-rebased branch.
- The rebase todo mutators resolved a sha by mutual prefix and acted on the
  first match, so a prefix shared by two commits, or a commit listed twice,
  moved or fixed up the wrong row.

## Shipped behavior

- Undo and redo checkouts run with `GIT_REFLOG_ACTION` set to
  `checkout (thegn undo|redo): moving to <branch>`; the planner classifies
  those entries as our undo/redo marks with explicit polarity. Sha+branch
  marks were rejected: a redo replays the user's original checkout entry
  verbatim (same sha, same branch), so a stored pair would also match the
  user's own entry. Checkout marks stay on the open undo stack but cannot
  establish reset polarity by sha, even when a later reset has the same target.
- A `rebase … (finish)` entry and every entry down to its matching
  `rebase … (start)` are one user action: undo resets to the entry just older
  than the start, redo resets to the finish sha. Spans containing one of our
  marks, or whose start is outside the 100-entry window, do not expose their
  individual picks as undo steps. If the start remains but the pre-rebase row
  is truncated, redo still targets the finish sha and undo returns no plan
  rather than falling back to a pick.
- `move_entry`/`place_fixup` return `TodoError::Ambiguous` when a sha matches
  more than one todo row; `retag` does so when the matches are distinct
  commits, checking all hits against the longest match to avoid non-transitive
  prefix comparisons. The rebase editor moves the cursor row by index
  (`move_entry_at`).
