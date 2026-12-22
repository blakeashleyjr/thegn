Verdict: implementation-ready

## Fixed

- `crates/thegn-core/src/resource_alert.rs`: a non-finite `clear_margin` (`nan`/`inf` from TOML) passed through `f32::clamp`, made every hysteresis clear comparison false, and latched a standing alert forever; non-finite values now fall back to the default margin. Test `non_finite_clear_margin_still_clears_a_standing_alert` proves a Warn alert clears after a sustained retreat with `clear_margin = f32::NAN`.
- `crates/thegn-core/src/retry.rs`: `ReconnectPolicy::backoff` clamped the shift at 20, so delays stopped doubling at `base * 2^20` even when `max_delay_ms` was higher; it now uses `checked_shl` + `saturating_mul` so the sequence doubles up to the configured ceiling. Test `backoff_keeps_growing_past_the_old_shift_clamp` pins attempts 21, 22, and 30 against `base = 1`, `max_delay_ms = u64::MAX`.
- `crates/thegn-core/src/review.rs`: truncation appended closing frame tags (and the marker) onto the last content line, producing malformed line-based data frames (`</remote-body>` was not its own line); `Feedback::finish` now emits each closer and the marker on their own lines, and `Feedback::line` reserves the extra newline bytes so the 32 KiB byte bound still holds. Test `truncated_feedback_closes_frames_on_their_own_lines` proves the marker is the last line and every closing tag appears only as an exact line.
- `crates/thegn-core/src/revtunnel.rs`: `FrameDecoder::sync_to` returned `Synced` when `SYNC_MAGIC` appeared after more than `max_skip` preamble bytes, violating the documented `MAX_RESYNC_SKIP` bound; a late marker now returns `Overflow`, and the no-marker bound uses `saturating_add`. Test `sync_to_rejects_a_marker_past_the_bound` proves 64 skipped bytes with `max_skip = 32` overflows while a marker at exactly 32 still syncs.

## Findings

### `usage_alert.rs` shares the non-finite `clear_margin` latch bug

- Severity: medium
- File: `crates/thegn-core/src/usage_alert.rs:167`
- How it goes wrong: `[usage.alerts] clear_margin = nan` is accepted by TOML and reaches `cfg.clear_margin.clamp(0.0, 0.9)`. `f32::clamp` returns NaN unchanged, so the clear comparisons are always false and a standing usage alert never clears even when usage falls to zero (same mechanism fixed in `resource_alert.rs`).
- Suggested fix: fall back to `UsageAlertsConfig::default().clear_margin` when `!cfg.clear_margin.is_finite()` before clamping, as done in `resource_alert.rs` and `StripConfig::clamped_ratio`.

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

- `resource_alert.rs`: threshold/breach direction for over and under metrics, sustain/repeat/hysteresis state machine, absent-reading rule, live-reload latch reset, backwards clock clamp, DiskEta/reclaim wiring, and event message formatting all read sound apart from the fixed non-finite margin.
- `retry.rs`: attempt counting (`should_retry`/`with_retry` total tries), wall-clock budget check, saturating backoff arithmetic, and `note`/`between` ordering read sound apart from the fixed shift clamp and the low note-rounding finding.
- `review.rs`: exact new-side anchoring and ordering, resolved-thread sorting, frame-tag defanging, per-field and aggregate byte bounds, single-line metadata sanitization, and data-frame balancing read sound apart from the fixed closing newlines. Unicode format-control stripping for multi-line bodies is already implemented on sibling branch `tg/hunt2-sec-core-86` (commit `08baf318d9`), so it was not duplicated here.
- `revtunnel.rs`: frame header/type/length validation and non-consuming errors, `resync` offset scan and `<9`-byte tail rule, `parse_reverse_forward` forms and host validation, `encode_data_chunked`, and `sync_to` marker handling read sound apart from the fixed late-marker bound and the low `encode` finding.
- Callers and tests read: `crates/thegn-host/src/alerts.rs`, the alert loop in `crates/thegn-host/src/run.rs`, `crates/thegn-svc/src/revtunnel/mod.rs` `read_loop`, `sandbox_backend::probe_with_retry`, `with_retry` sites in `host_flow.rs`/`deliver.rs`, `pr_review_tasks.rs`, `review_handoff.rs`.
- Docs/specs read: `openspec/specs/system-monitor/spec.md`, `openspec/specs/panel/spec.md`, `openspec/specs/sandbox/spec.md`, `openspec/specs/pr-queue/spec.md`, `docs/help/system-monitor.md`, `docs/help/review-a-pr.md`, `docs/help/share-and-forward.md`. The fixes restore documented behavior, so no OpenSpec or help edit was needed.

## Changes (file by file)

- `crates/thegn-core/src/resource_alert.rs`: non-finite `clear_margin` fallback in `AlertState::observe`; one regression test.
- `crates/thegn-core/src/retry.rs`: `ReconnectPolicy::backoff` uses `checked_shl` instead of a 20-shift clamp; one regression test.
- `crates/thegn-core/src/review.rs`: `Feedback::finish` newline-separates closing frames and the truncation marker; `Feedback::line` reserves `frame.len() + 4` closure bytes; one regression test.
- `crates/thegn-core/src/revtunnel.rs`: `FrameDecoder::sync_to` rejects markers past `max_skip` and uses `saturating_add` for the bound; one regression test.

## Tests added

- `resource_alert::tests::non_finite_clear_margin_still_clears_a_standing_alert` — proves a standing Warn alert clears after sustained retreat when `clear_margin` is NaN.
- `retry::tests::backoff_keeps_growing_past_the_old_shift_clamp` — proves backoff keeps doubling past attempt 21 until the ceiling.
- `review::tests::truncated_feedback_closes_frames_on_their_own_lines` — proves truncated feedback ends with a marker line and closes every open frame as its own exact line while staying within 32 KiB.
- `revtunnel::tests::sync_to_rejects_a_marker_past_the_bound` — proves a marker beyond `max_skip` overflows and a marker exactly at the bound still syncs.

## Uncertainties

- No `cargo`, `just`, `nix`, or test command was run per lane rules; tests and fixes were verified by reading signatures and call sites. `rustfmt --edition 2021 --check` and `git diff --check` passed on the four files.
- The `review` regression test relies on 10 threads with 8192-char bodies exceeding the 32 KiB budget mid-frame; the byte arithmetic was checked by hand, not executed.
- The lane ratchet script prints pre-existing errors from unresolved justfile template variables (stale entries across `api-bypass`, `frontend-db`, `frontend-git`, etc.) and base violations in `crates/thegn-proc/src/lib.rs`, `crates/thegn-svc/benches/plugin_framing.rs`, `crates/thegn-host/src/main.rs`, plus the tracked-ignore guard. None involve the four changed files; no allowlist was modified.

## Deliberately not done

- Did not touch `usage_alert.rs` (outside the four listed area files); reported as a finding.
- Did not touch `review.rs` multi-line Unicode format-control stripping; already owned by sibling branch `tg/hunt2-sec-core-86`.
- Did not change the retry note wording or add an `encode` payload guard; reported as low findings to avoid changing message/API behavior outside the proven fixes.
- No OpenSpec/help changes: all four fixes restore already-documented behavior.
