Verdict: done

## Fixed

- `crates/thegn-host/src/loading/ticker.rs`: `SplashTicker` had no `Drop`, and its thread holds its own `Arc` clones of `active`/`running`. Dropping the owner while a splash was visible left the thread ticking every 250 ms for the rest of the process, sending on a dead channel and pulsing a dead waker. Added `Drop` that stores `active = false`, so the thread exits within one period. Test: `loading::ticker::tests::dropping_a_visible_ticker_stops_its_thread`.
- `crates/thegn-host/src/logotype.rs`: `splash_variant` picks Large at 11 rows, but header (6) plus idle body (`IDLE_BODY_ROWS` = 6) needs 12. `draw_idle_body` did not clip rows, so its bottom rule was painted one row below the splash rect, into whatever chrome sits under the center. This breaks the rendering spec rule "Splash text stays inside its drawing rectangle". Rows at or past `rect.y + rect.rows` are now skipped. Test: `logotype::tests::idle_splash_at_the_large_row_threshold_stays_inside_the_rect`.
- `crates/thegn-host/src/loading/screen.rs`: `reserved_rows` measured a failed step's error by wrapping it at a hard-coded 6 columns, while `draw_body` wraps it at `sub_w` (up to 60). Any error over a few words therefore grew the reservation when the step failed, which moved the wordmark ("no-bounce" contract) and left blank rows, even though the drawn error fit the fixed 6-line reserve. A very long error reserved far more rows than the screen has and pinned the splash to the top. The horizontal layout is now one shared helper (`Columns`), and `reserved_rows(rect, steps, ctx)` measures at the drawn width. The only caller, in logotype.rs, passes `rect`. Tests: `loading::screen::tests::an_error_that_fits_the_reserve_does_not_move_the_anchor` (fails before the fix) and `an_error_longer_than_the_reserve_reserves_its_drawn_rows` (pins the long-error case at the drawn width).

## Findings

### Idle splash: a long rebound chord is overwritten by its label
- Severity: low
- File: `crates/thegn-host/src/logotype.rs` (`draw_idle_body`, chord/label `draw_text` calls)
- How it goes wrong: the chord is drawn at `hx` with a budget that runs to the rect's right edge, then the label is drawn at `hx + key_w + 2` (`key_w` = 10). A chord wider than 10 columns, for example `palette = "Ctrl Alt Shift p"` shown as `Ctrl-Alt-Shift-p` (16 cols), is overwritten in the middle and renders as `Ctrl-Alt-Shcommand palette`.
- Suggested fix: size `key_w` to the widest resolved chord (capped so the block still fits the rect), or clip the chord to `key_w` with the caps ellipsis.

### `SpawnTicker` has the same missing-`Drop` thread leak
- Severity: low
- File: `crates/thegn-host/src/spawn_progress.rs:513` (`SpawnTicker`, `set_visible` at :558)
- How it goes wrong: this is the same pattern as `SplashTicker` before this lane's fix. The spawned thread owns clones of `active`/`running`, so dropping the ticker while a pane is waiting for its first prompt leaves the thread running `sampler.sample_all()` (procfs walks), a channel send and a waker pulse every period, indefinitely.
- Suggested fix: add `impl Drop for SpawnTicker` that stores `active = false`, mirroring `SplashTicker`. Note that `with_period`-style struct-update constructors must then be rewritten, because a type with `Drop` cannot be moved out of with `..`.

### Elapsed column formatting overruns its fixed width and rounds up across the format boundary
- Severity: low
- File: `crates/thegn-host/src/loading/plan.rs:102` (`fmt_elapsed`), consumer `crates/thegn-host/src/loading/screen.rs` (`ELAPSED_W` = 6)
- How it goes wrong: at 100 hours or more, `fmt_elapsed` returns `100h00m` (7 cols), and the splash clips it to `100h00`, which reads as 100 h 0 min with no unit. Separately, 9.96 s formats as `10.0s` (the `{:.1}` branch rounds up) while 10.0 s formats as `10s`, so the text changes width across the boundary.
- Suggested fix: choose the branch from the rounded tenths (or truncate instead of rounding) and switch to a day unit (`4d04h`) at 100 h or more, so every output fits 6 columns.

## Checked

Read in full: loading/plan.rs (glyph/colour vocabulary, spinner, bar math, `from_cursor`, `fmt_elapsed`), loading/track.rs (stamp carrying in `set`, `matching`, `rename`/`remove`/`on_tab_closed` rekeying, ctx memo bounds, `advance_to_shell`, `fail_active`, `loading_context`), loading/ticker.rs (spawn/exit/reclaim handshake), loading/screen.rs (wrap/ellipsize/truncate, gauge, sublines, compact line), loc_scan.rs (submodule pruning, non-UTF-8 roots, inaccurate-language handling, pool sizing) and logotype.rs (glyph tables, measure/draw clipping, variant thresholds, `centered_parts` clipping). Also checked against the run.rs ticker wiring, the provision.rs callers of `advance_to_shell`/`fail_active`, observe.rs (keeps a single Active step) and openspec rendering/sandbox splash requirements. Apart from the items above, these were sound.
