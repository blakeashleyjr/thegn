# Design

The emulator damage state is read and reset under the same terminal lock as the
cursor and cell copies. Incremental composition copies only the damaged cell
spans, emits those spans into the reused surface, and limits `diff_region` to
one surface row per damaged row. Complete pane snapshots clear accumulated
damage because the full compose supersedes it. Emulators without damage-aware
snapshots retain the existing full-compose fallback.

For a 200×60 pane, the previous single-cell path visited 12,000 cells when
copying the snapshot, composing, and diffing. The new copy and compose visit at
most 400 cells for two damaged rows. A framed pane's diff scans at most 202
columns per changed row (content plus its two frame columns), or 404 cells for
two rows. The combined upper bound is about 1,208 cell visits, down from
36,000. A one-row update is about 600 visits.
