# Tasks — complete localization surfaces (THE-51)

## Delivered substrate

- [x] Embed en-US and ja-JP Fluent resources with per-key en-US fallback.
- [x] Resolve locale once at startup with deterministic precedence.
- [x] Pin `THEGN_E2E` to en-US and implement a pure pseudolocale generator.
- [x] Enforce exact embedded-locale key parity.
- [x] Provide pure integer/date/plural formatting primitives.
- [x] Migrate bounded statusbar and palette proof surfaces.
- [x] Route help-overlay chrome labels through the embedded catalogs with
      en-US output preserved.
- [x] Add a shrink-only raw-literal debt inventory for remaining chrome.

## Milestone 1 — native chrome

- [ ] Migrate all user-visible native chrome strings to stable Fluent keys and
      shrink the debt inventory to zero or documented non-user-facing cases.
- [ ] Report resolved locale and exact bundle parity/coverage in `thegn doctor`.
- [ ] Add pseudolocale render tests for truncation, flex, popup, and narrow-width
      behavior across representative chrome zones.
- [ ] Update help/configuration guidance for selection, fallback, and restart.

## Milestone 2 — time and date

- [ ] Complete the shared relative-age/duration/month/weekday formatter with
      locale plural selection and name tables.
- [ ] Route panel/detail/calendar/statusbar chrome through it and remove private
      English formatter duplicates.
- [ ] Preserve configured format structure and byte-stable en-US output.

## Milestone 3 — bidi and RTL safety

- [ ] Neutralize bidi controls in user data at the chrome composition edge,
      leaving pane content untouched.
- [ ] Test branch/path/host interpolation and document the LTR-only stance.

## Milestone 4 — localized help

- [ ] Add per-locale page lookup with page-by-page canonical fallback.
- [ ] Prove translated trees cannot satisfy or break canonical help ratchets.
- [ ] Keep generated config reference English; localize eligible keybinding
      chrome only after its native labels are migrated.

## Milestone 5 — CLI stability

- [ ] Prove JSON, exit codes, doctor result words, and `keys list` are invariant
      under en-US, ja-JP, pseudolocale, and host-locale changes.
- [ ] Document that human CLI prose remains English for this phase.

## Milestone 6 — plugin strings

- [x] Decide and document API 0.6's plain-text plugin localization behavior;
      add runtime and projection fixtures proving supplied text remains
      literal, with existing API negotiation/schema coverage.
- [x] Document the versioning, fallback, size, and compatibility requirements
      for any future locale-keyed plugin contract.
- [ ] Implement a future locale-keyed contract only under a separately
      negotiated API version; API 0.6 continues to carry plain text.

## Validation

- [ ] Run focused core/host tests, literal/help ratchets, schema checks, and
      the full repository gate for each milestone.
- [x] Run strict OpenSpec validation for this change.

## Handoff — 2026-11-30

- Decision and source: API 0.6 carries plugin-selected plain text without host
  locale negotiation or catalog lookup; see `docs/extending/plugin.md` and the
  API 0.6 requirement above. Future locale bundles require a negotiated API
  version.
- Added runtime and host projection fixtures:
  `api_06_plugin_localized_row_text_survives_runtime_update` in
  `crates/thegn-host/src/handlers/plugins.rs` exercises the plugin update
  handler and confirms the plugin's Japanese text is retained;
  `api_06_plugin_text_is_preserved_verbatim_by_the_host_projection` in
  `crates/thegn-host/src/plugin_row_sync.rs`. Existing API schema and version
  negotiation coverage remains in `thegn_core::plugin_api` tests
  `api_version_schema_matches_unchanged_string_wire_format` and
  `negotiation_rejects_extensions_newer_than_the_manifest_api`.
- `rustfmt --edition 2024 --check`, `git diff --check`, and
  `openspec validate extend-localization-surfaces --strict` passed. Targeted
  nextest and host clippy were attempted through `macrun.sh`, but could not
  start: SSH rejected `~/.ssh/config` for bad owner/permissions
  while shipping the base commit. Both checks remain unverified until the Mac
  bridge can connect.
- Remaining: full native chrome catalog coverage and ratchet cleanup, shared
  locale-aware time/date, RTL/restart guidance and end-to-end coverage,
  localized help pages, remaining dialogs and status/detail strings, CLI locale
  invariance, future locale-bundle schema and negotiation coverage if that
  contract is pursued, pseudolocale visual e2e, and full workspace CI.
- THE-51B slice: `HelpText` in `crates/thegn-host/src/i18n_surface.rs` routes
  help-overlay chrome through en-US and ja-JP catalogs; overlay call sites are
  in `crates/thegn-host/src/help/{overlay,render}.rs`. The help TOC overflow
  count and generated backlink label are included, preserving their English
  output. Review reran host check, clippy, and focused adapter/backlink tests
  with `macrun.sh`; none reached compilation because SSH rejected
  `~/.ssh/config` for bad owner/permissions while shipping base
  `7e96777df945ea6b1573e0c9b7195ef30ce8a66d`. Results remain unverified until
  the Mac bridge can connect. Strict OpenSpec validation, rustfmt, and
  `git diff --check` passed locally.

## Handoff — 2026-12-10

- Added catalog-backed month and short weekday labels to the calendar popup,
  forecast rows, and clock rows. The English catalog values preserve the
  previous labels; the Japanese catalog uses localized month and weekday
  names. `calendar_name_catalog_entries_cover_english_and_japanese` pins the
  resource values.
- Documented that locale selection takes effect after restart and that the
  current interface is partial and left-to-right. The bidi draw-boundary tests
  already present in `chrome_tests.rs` remain evidence for control
  neutralization. An end-to-end ordinary RTL text case remains open.
- The required lint ratchet script completed without an `ERROR` line. No
  builds or tests were run under the lane's machine constraint. Remaining
  milestone tasks are still open, including broad chrome coverage, shared
  relative-time/configured-date formatting, localized help lookup, CLI locale
  invariance, and pseudolocale visual coverage.

## Review fix pass — 2026-12-10 (source `acbe3a8cac`)

- The calendar header now hides the right label unless the complete navigation
  group and separator fit. `header_chip_never_overlaps_the_navigation_target`
  covers the reported 25-cell left group and 20-cell chip;
  `header_render_widths_and_hit_rects_share_the_same_geometry` covers narrow,
  threshold, and wide next-month/today targets. Rendering and hit testing call
  the same width calculation; these are geometry unit tests, not a frozen-time
  pseudolocale render test.
- Border titles pass through `neutralize_bidi_controls` before measurement and
  painting. `card_neutralizes_bidi_controls_and_preserves_ordinary_rtl_text`
  covers hostile controls and ordinary Hebrew text at the card painter.
- Updated `docs/help/known-limitations.md` to describe boundary neutralization,
  unchanged pane content, left-to-right layout, and restart-to-change-locale.
- The calendar lookup/render path, remaining native prose migration, shared
  relative-time and strftime-name formatting, localized page trees, and
  cross-locale machine-output acceptance tests remain open. Their reviewer
  cases have not been verified by this pass.
- No build, test, or full workspace CI was run because the lane forbids local
  build/test commands. The prior Mac bridge SSH permission failure remains the
  last recorded remote validation result; no platform exclusions or successful
  full-CI receipt are available. Keep this change active and do not archive it.
- The required lane ratchet script completed without an `ERROR` line, and
  `git diff --check` passed. Neither result substitutes for the still-open
  render, host-test, or full-CI acceptance gates above.
