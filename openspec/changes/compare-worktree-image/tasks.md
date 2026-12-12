- [x] Add bounded, exact-path committed image blob lookup pinned to commit and blob.
- [x] Bind Git discovery to the authorized worktree and reject enclosing-repo
      fallback.
- [x] Cover tracked edits, added/renamed paths, independent roots, linked
      worktrees, path safety, unavailable history, and size-limit boundaries.
- [ ] Wire a deliberate compare action from a tracked image preview and display
      worktree and baseline labels, including added-image and unavailable-history
      states.
- [ ] Decode both sides off the event loop and show decode failures explicitly.
- [ ] Add a side-by-side viewer with shared fit, zoom, and pan across mismatched
      dimensions; live updates must refresh only the worktree side.
- [ ] Bind completions to worktree, path, and comparison request; make baseline
      refresh explicit and discard stale completions.
- [ ] Verify the UI lifecycle and end-to-end behavior on a graphics-capable
      terminal.
