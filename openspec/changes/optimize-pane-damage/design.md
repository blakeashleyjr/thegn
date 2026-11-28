# Design

The emulator damage state is read and reset under the same terminal lock as the
cursor and cell copies. Incremental composition copies only the damaged cell
spans, emits those spans into the reused surface, and limits `diff_region` to
one surface row per damaged row. Complete pane snapshots clear accumulated
damage because the full compose supersedes it. Emulators without damage-aware
snapshots retain the existing full-compose fallback.

For a framed 200×60 pane, the previous single-cell path copied 12,000 emulator
cells, composed 12,000 cells, and diffed a 202×62 frame (12,524 cells): about
36,524 cell visits. The new copy and compose visit at most 400 cells for two
full-width damaged rows. The frame diff scans at most 202 columns per changed
row (content plus its two frame columns), or 404 cells for two rows. The
combined upper bound is 1,204 cell visits. A one-row update is at most 602
visits. Narrow damage spans reduce the copy and compose counts further.
