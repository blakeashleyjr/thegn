Verdict: done

## Fixed

- `crates/thegn-core/src/resource_alert.rs`: `f32::clamp` preserves NaN, so a direct caller supplying `clear_margin = f32::NAN` made every hysteresis clear comparison false and latched a standing alert forever; infinities were not themselves a latch because `clamp` maps positive/negative infinity to 0.9/0.0 (negative infinity merely removes hysteresis). Non-finite values now fall back to the default margin, and the comment describes that scope. Normal host startup uses admitted configuration (`crates/thegn-host/src/main.rs:2492`), where admission converts TOML floats through JSON (`crates/thegn-core/src/config_admission.rs:1092-1105`) and does not exempt either alert margin from the non-finite handling (`config_admission.rs:1234-1254`, `1275-1331`); an explicit `clear_margin = nan` therefore becomes `null`, which the typed `serde_json::from_value` at `crates/thegn-core/src/config.rs:6954` rejects for an `f32`, so it never reaches either alert state machine through that path. The fix guards the public state machine for direct callers. Test `non_finite_clear_margin_still_clears_a_standing_alert` proves a Warn alert clears after a sustained retreat with `clear_margin = f32::NAN`.
- `crates/thegn-core/src/retry.rs`: `ReconnectPolicy::backoff` clamped the shift at 20, so delays stopped doubling at `base * 2^20` even when `max_delay_ms` was higher; it now uses `checked_shl` + `saturating_mul` so the sequence doubles up to the configured ceiling. Test `backoff_keeps_growing_past_the_old_shift_clamp` pins attempts 21, 22, and 30 against `base = 1`, `max_delay_ms = u64::MAX`.
- `crates/thegn-core/src/review.rs`: truncation appended closing frame tags (and the marker) onto the last content line, producing malformed line-based data frames (`</remote-body>` was not its own line); `Feedback::finish` now emits each closer and the marker on their own lines, and `Feedback::line` reserves the extra newline bytes so the 32 KiB byte bound still holds. Test `truncated_feedback_closes_frames_on_their_own_lines` proves the marker is the last line and every closing tag appears only as an exact line.
- `crates/thegn-core/src/revtunnel.rs`: `FrameDecoder::sync_to` returned `Synced` when `SYNC_MAGIC` appeared after more than `max_skip` preamble bytes, violating the documented `MAX_RESYNC_SKIP` bound, and computed `max_skip + marker.len()` without overflow protection; a late marker now returns `Overflow` and the no-marker bound uses `saturating_add`. `SyncOutcome::Overflow` now documents that no marker was found within the accepted bound, since a marker can be present beyond it. Test `sync_to_rejects_a_marker_past_the_bound` proves 64 skipped bytes with `max_skip = 32` overflows while a marker at exactly 32 still syncs, and test `sync_to_saturates_the_bound_without_overflowing` proves 64 marker-free bytes with `max_skip = usize::MAX` return `NeedMore` instead of overflowing to a tiny bound.

## Findings

### Retry board note rounds sub-second backoff to whole seconds

- Severity: low
- File: `crates/thegn-core/src/retry.rs:172`
- How it goes wrong: `delay.as_secs_f32().round() as u64` formats a 500 ms backoff (e.g. `ReconnectPolicy::default()`'s base delay or a configured `retry_base_delay_ms = 500`) as `in 1s`, and a 400 ms delay as `in 0s`, while the loop sleeps the real duration. The provisioning-board line misreports the wait.
- Suggested fix: format milliseconds when the delay is below one second (or format fractional seconds) instead of rounding to a whole second.

### `encode` can emit Data frames its own decoder rejects

- Severity: low
- File: `crates/thegn-core/src/revtunnel.rs:81` (length written at line 90)
- How it goes wrong: `encode(&Frame::Data(id, payload))` does not enforce `MAX_FRAME_PAYLOAD` (and casts `payload.len()` to `u32` unchecked). A caller passing a payload over 1 MiB produces wire bytes that `FrameDecoder::next_frame` rejects with `PayloadTooLarge`, so sender and decoder disagree on the protocol bound.
- Suggested fix: document `encode` as control/small-frame only with a `debug_assert!(payload.len() <= MAX_FRAME_PAYLOAD)`, or make `encode` chunk/reject oversized payloads so only valid frames can be produced.

## Checked

- `resource_alert.rs`: threshold/breach direction for over and under metrics, sustain/repeat/hysteresis state machine, absent-reading rule, live-reload latch reset, backwards clock clamp, DiskEta/reclaim wiring, and event message formatting all read sound apart from the fixed non-finite margin (direct-caller NaN; infinities clamped to 0.9/0.0).
- `retry.rs`: attempt counting (`should_retry`/`with_retry` total tries), wall-clock budget check, saturating backoff arithmetic, and `note`/`between` ordering read sound apart from the fixed shift plateau and the low note-rounding finding.
- `review.rs`: exact new-side anchoring and ordering, resolved-thread sorting, frame-tag defanging, per-field and aggregate byte bounds, single-line metadata sanitization, and data-frame balancing read sound apart from the fixed closing newlines. Unicode format-control stripping for multi-line bodies is already implemented on sibling branch `tg/hunt2-sec-core-86` (commit `08baf318d9`), so it was not duplicated here.
- `revtunnel.rs`: frame header/type/length validation and non-consuming errors, `resync` offset scan and `<9`-byte tail rule, `parse_reverse_forward` forms and host validation, `encode_data_chunked`, and `sync_to` marker handling read sound apart from the fixed late-marker bound, the fixed saturated bound arithmetic, and the low `encode` finding.
- Config admission reachability: checked `crates/thegn-host/src/main.rs:2492`, `config_admission.rs:504-555`, `1092-1105`, `1227-1331`, and `config.rs:6933-6954`; explicit non-finite alert margins fail admission as schema-invalid, while the exempt display fields are the only non-finite values retained.
- Callers and tests read: `crates/thegn-host/src/alerts.rs`, the alert loop in `crates/thegn-host/src/run.rs`, `crates/thegn-svc/src/revtunnel/mod.rs` `read_loop`, `sandbox_backend::probe_with_retry`, `with_retry` sites in `host_flow.rs`/`deliver.rs`, `pr_review_tasks.rs`, `review_handoff.rs`.
- Docs/specs read: `openspec/specs/system-monitor/spec.md`, `openspec/specs/panel/spec.md`, `openspec/specs/sandbox/spec.md`, `openspec/specs/pr-queue/spec.md`, `docs/help/system-monitor.md`, `docs/help/review-a-pr.md`, `docs/help/share-and-forward.md`. The fixes restore documented behavior, so no OpenSpec or help edit was needed.

## Changes (file by file)

- `crates/thegn-core/src/resource_alert.rs`: non-finite `clear_margin` fallback in `AlertState::observe` with comment scoped to direct callers; one regression test.
- `crates/thegn-core/src/retry.rs`: `ReconnectPolicy::backoff` uses `checked_shl` instead of a 20-shift clamp; obsolete assertion label updated; one regression test.
- `crates/thegn-core/src/review.rs`: `Feedback::finish` newline-separates closing frames and the truncation marker; `Feedback::line` reserves `frame.len() + 4` closure bytes; one regression test.
- `crates/thegn-core/src/revtunnel.rs`: `FrameDecoder::sync_to` rejects markers past `max_skip` and uses `saturating_add` for the bound; `SyncOutcome::Overflow` documentation clarified; two regression tests.

## Tests added

- `resource_alert::tests::non_finite_clear_margin_still_clears_a_standing_alert` — proves a standing Warn alert clears after sustained retreat when `clear_margin` is NaN.
- `retry::tests::backoff_keeps_growing_past_the_old_shift_clamp` — proves backoff keeps doubling past attempt 21 until the ceiling.
- `review::tests::truncated_feedback_closes_frames_on_their_own_lines` — proves truncated feedback ends with a marker line and closes every open frame as its own exact line while staying within 32 KiB.
- `revtunnel::tests::sync_to_rejects_a_marker_past_the_bound` — proves a marker beyond `max_skip` overflows and a marker exactly at the bound still syncs.
- `revtunnel::tests::sync_to_saturates_the_bound_without_overflowing` — proves 64 marker-free bytes with `max_skip = usize::MAX` return `NeedMore` rather than overflowing.

## Uncertainties

- No `cargo`, `just`, `nix`, or test command was run per lane rules; tests and fixes were verified by reading signatures and call sites. `rustfmt` was not re-run after the small comment/doc/test edits, though the edits follow surrounding formatting.
- The `review` regression test relies on 10 threads with 8192-char bodies exceeding the 32 KiB budget mid-frame; the byte arithmetic was checked by hand, not executed.
- The lane ratchet script prints pre-existing errors from unresolved justfile template variables (stale entries across `api-bypass`, `frontend-db`, `frontend-git`, etc.) and base violations in `crates/thegn-proc/src/lib.rs`, `crates/thegn-svc/benches/plugin_framing.rs`, `crates/thegn-host/src/main.rs`, plus the tracked-ignore guard. None involve the four changed files; no allowlist was modified.

## Deliberately not done

- Did not touch `usage_alert.rs` (outside the four listed area files). It has the same direct-caller NaN clamp pattern at `usage_alert.rs:167`, but admitted config rejects a non-finite margin as schema-invalid, and a usage alert can also clear on a proved reset-period rollover (`usage_alert.rs:211-229`), so no host caller can deliver NaN; not reported as a finding.
- Did not touch `review.rs` multi-line Unicode format-control stripping; already owned by sibling branch `tg/hunt2-sec-core-86`.
- Did not change the retry note wording or add an `encode` payload guard; reported as low findings to avoid changing message/API behavior outside the proven fixes.
- No OpenSpec/help changes: all four fixes restore already-documented behavior.
