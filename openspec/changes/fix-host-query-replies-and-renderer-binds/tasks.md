- [x] Skip the kitty graphics probe error reply when `q>=2`.
- [x] Report CPR relative to the scroll-region top while DECOM is set.
- [x] Bind only the renderer's own directory and its prefix library dirs.
- [x] Cover each with a regression test that fails without the fix.
- [x] Reject prefix library bind sources that resolve through symlinks outside
      their intended directory and cover production bind selection on disk.
- [x] Invalidate mirrored DECSTBM state on width and height changes, including
      a return to an earlier height, with real-emulator coverage.
- [x] Reset mirrored DECSTBM state in order when DECCOLM mode 3 is set or reset,
      with real-emulator coverage.
- [x] Register the change and THE-3517 in the delivery inventories.
