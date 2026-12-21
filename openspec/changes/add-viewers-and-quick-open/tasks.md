# Tasks

## 1. Document viewers (AF 775)

- [x] 1.1 Content-type detection that maps a previewed file to a route
      (Mermaid / PDF / CSV / Jupyter / text / image) — **unit tests** for the
      pure extension/sniff → route mapping, including ambiguous/unknown fallback.
      (`thegn_core::preview::route_for`.)
- [x] 1.2 CSV → bounded scrollable table model (pure parse + cell layout) —
      **unit tests** for parsing, column sizing, and row/column bounds.
      (`thegn_core::preview::CsvTable`; rendered by `preview_render::csv_lines`.)
- [x] 1.3 Jupyter `.ipynb` → ordered cell model (code via 396, markdown text,
      image outputs via 399) — **unit tests** for cell ordering and cell-type
      classification. (`thegn_core::preview::Notebook`;
      rendered by `preview_render::notebook_lines`.)
- [x] 1.4 Off-loop Mermaid / PDF / image rasterization handed to the graphics
      path (kitty; `src/rasterize.rs` → `src/graphics.rs` → `src/preview_gfx.rs`)
      with text fallback (Mermaid source / PDF `pdftotext`) when graphics are
      unsupported; delivered over a channel + waker (no loop blocking).
      Note: kitty is the implemented graphics protocol (iTerm/sixel degrade to
      text); pixels need a live kitty/ghostty/wezterm terminal to confirm.

## 2. Drag-drop affordances (AF 776)

- [x] 2.1 Mouse-seam drag model: press-on-tree-row → drag, release-over-target →
      action (terminal path-insert vs markdown-link insert) — **unit tests** for
      the pure target-resolution + payload-formatting logic. (`src/dragdrop.rs`.)
- [x] 2.2 Wire the drag model into the existing TUI mouse event handling
      (in-process panes only; TUI-limited). Shipped b150 for terminal panes:
      `run.rs` arms a file-row drag, hit-tests displayed center panes, resolves
      the release-time editor path, and inserts shell-safe paths or relative
      Markdown links through bracketed paste. The inline Files preview remains
      read-only and rejects drops.
      `release_surface_routes_terminal_markdown_preview_and_missed_click`
      exercises release routing;
      `files_preview_routes_docx_archive_and_unknown_binary_fixtures` exercises
      the three Files-preview routes. Live TUI/e2e execution remains open
      because this lane forbids builds and the local runner is unavailable.
      Payload tests include
      `terminal_drop_quotes_paths_with_spaces_and_quotes`,
      `terminal_drop_refuses_control_characters`, and
      `markdown_drop_escapes_label_and_encodes_destination`,
      `markdown_drop_is_relative_to_nested_receiving_document`,
      `markdown_drop_preserves_backslash_in_unix_basename`, and
      `markdown_drop_escapes_emphasis_and_inline_html_in_label`.

## 3. Quick-Open two-pass ranking (M 777)

- [x] 3.1 Split the candidate set into tracked (pass one) and gitignored/
      untracked (pass two) and concatenate so tracked outranks gitignored at
      equal score — **unit tests** for ordering, equal-score tie-break, and the
      empty-second-pass case. (`fff_backend::merge_two_pass`.)
- [x] 3.2 Wire the two-pass candidate ordering into the palette's fuzzy file
      open mode. (`fff_backend::file_search` now does both passes; the palette
      already calls it via `search_everywhere::spawn_file_search`.)

## Validate

- [ ] Run `just ci`
