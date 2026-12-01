- [x] Add bounded, exact-path committed image blob lookup pinned to commit and blob.
- [x] Cover tracked edits, missing/renamed paths, worktree identity, path safety,
      size bounds, and refresh after HEAD advances.
- [ ] Wire a deliberate compare action from a tracked image preview and display
      worktree and baseline labels, including added-image and unavailable-history
      states.
- [ ] Decode both sides off the event loop and show decode failures explicitly.
- [ ] Add a side-by-side viewer with shared fit, zoom, and pan across mismatched
      dimensions; live updates must refresh only the worktree side.
- [ ] Verify the UI lifecycle and end-to-end behavior on a graphics-capable
      terminal.
