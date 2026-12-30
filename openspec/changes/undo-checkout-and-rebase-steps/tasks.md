# Tasks

- [x] Tag undo/redo checkouts in the reflog and classify them as marks.
- [x] Group a finished rebase into one undo/redo step.
- [x] Refuse ambiguous todo shas; move editor rows by index.
- [x] Regression tests in `thegn-core` (reflog, rebase_todo), `thegn-svc`
      (git::undo) and `thegn-host` (panel::gitui).
- [x] Cover checkout/reset mark polarity, non-transitive todo prefixes, and
      truncated finished-rebase undo/redo sequences.
- [ ] Run central compile and targeted regression verification after the lane
      changes are integrated.
