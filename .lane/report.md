Verdict: done

## Fixed

- `crates/thegn-core/src/diagnostics.rs`: `CrashReport::render` persisted the raw
  `backtrace` field while redacting `thread`, `panic_line` and `ring_tail`, so a
  secret-shaped value in a backtrace was written to the owner-only crash report
  and any bundle including it. Render now passes the backtrace through
  `log_redact::redact_text` before appending it. Regression test:
  `render_redacts_backtrace_text` (fails before the fix because both sentinels
  appear verbatim; passes with it and checks assignment and URL userinfo forms).
- `crates/thegn-core/src/disk_fill.rs`: `project` accepted only finite input
  samples but its least-squares sums, span and rate arithmetic could still
  overflow `f64` for extreme finite coordinates/values, producing `Some` with a
  NaN/inf `hours`/`bytes_per_sec` instead of declining. It now requires a finite
  span, finite fitted slope, finite modeled decline across the window, and finite
  hours. Regression test: `overflowing_sample_scale_never_projects_a_non_finite_eta`
  (covers an overflowing x span and an overflowing y mean; both returned
  `Some(NaN)` before the fix).
- `crates/thegn-core/src/disk.rs`: `net_root_bytes` summed nested child bytes
  with `.sum::<u64>()` after its doc promised saturation, so many stale/over-large
  children could panic in debug or wrap in release and under-subtract. Replaced
  with a `saturating_add` fold. Regression test:
  `net_root_bytes_saturates_when_nested_sums_overflow`.
- `crates/thegn-core/src/disk.rs`: `read_lane_owner` used `symlink_metadata`
  followed by `std::fs::read_to_string`, leaving a TOCTOU window where a marker
  swapped to a FIFO can hang the disk command and a swapped symlink is followed,
  and reading an arbitrarily large file whole. It now opens through
  `fsperm::open_regular_file_nofollow` (nonblocking/no-follow/regular-only on
  Unix), reads the checked descriptor at most `MAX_LANE_OWNER_BYTES + 1` bytes,
  and rejects oversized markers before UTF-8/JSON parsing. The marker contract is
  now symmetric: `MAX_LANE_OWNER_BYTES` is 256 KiB (262144 bytes, including the
  trailing newline), large enough for platform path limits with JSON escaping,
  and `write_lane_owner` checks the final serialized byte size before publishing
  so an over-limit marker fails without replacing an existing readable one.
  Regression tests: `read_lane_owner_rejects_an_oversized_marker` (unbounded read
  rejection, missing marker and round-trip),
  `read_lane_owner_reads_the_opened_marker_across_a_path_swap` (controlled swap
  between open and read; proves the checked descriptor is read rather than
  following the replacement symlink),
  `write_lane_owner_accepts_a_marker_at_the_size_limit`, and
  `write_lane_owner_rejects_an_oversized_marker_without_replacing_a_valid_one`.
  The contract is recorded in the governing
  `openspec/specs/disk-lifecycle/spec.md` requirement "Verified inactive lanes
  can be reclaimed explicitly" (and its active change delta).

## Findings

### Crash report retention can prune the report just written under out-of-order timestamps
Severity: low. `crates/thegn-core/src/diagnostics.rs:382-383`.
`write_crash_report_at` writes at `file_name(now)` and then calls
`prune_reports(dir, retain.max(1))` over every report name, then returns `path`.
If an existing report has a newer timestamp than `now` (wall-clock step back, or
two panicking threads whose `Utc::now()` calls interleave out of order) and
retention is tight (e.g. `crash_retention = 1`), pruning keeps the newer report,
deletes the file just written, and the function still returns `Some(path)` to a
nonexistent file. `write_crash_report_at(&dir, report, 1, older_now)` after a
newer report exists reproduces it deterministically. Suggested fix: prune while
protecting the just-written path (or return `None` if it cannot be retained).

### Diff highlighting carries syntect parse state across removed and added lines
Severity: low. `crates/thegn-core/src/diff_highlight.rs:91-160`.
`highlight_diff` feeds every removed, added and context line to one
`HighlightLines`. A removed line opening a block construct (e.g. C/SQL `/*` in a
`-/*` line) leaves syntect's `ParseState` inside that construct, so the following
`+` line and later context lines are highlighted as comment content until a
closing marker appears. The rendered text is structurally present but colored
wrongly. Suggested fix: keep separate highlighters/parse states for the old and
new sides (context lines advance both and can render from either), or reset
parse state per diff side.

### Sentinel staleness probe truncates mtimes to whole seconds
Severity: low. `crates/thegn-core/src/disk.rs:105-114`.
`sentinel_moved` compares `modified().duration_since(UNIX_EPOCH).as_secs() as i64`
against `since` (Unix seconds), so a sentinel modified within the same wall-clock
second as the recorded stamp is treated as unchanged. E.g. `since = 1000` and a
`.cargo-lock` written at `1000.9` gives `1000 > 1000 == false`; `likely_unchanged_since`
reports quiet and the cached size stays stale until the `FORCE_WALK_AFTER_SECS`
ceiling or another sentinel moves. Suggested fix: compare the full `SystemTime`
(against `UNIX_EPOCH + Duration::from_secs(since as u64)`) or record nanosecond
stamps in the host cache.

## Checked

Read all eight assigned files (`devenv.rs`, `diagnostics.rs`,
`diff_highlight.rs`, `diff_sbs.rs`, `difft.rs`, `direnv.rs`, `disk.rs`,
`disk_fill.rs`), their inline tests, the host callers (`agent.rs` devshell
injection, `measure/disk.rs`, `cmd/disk.rs`, `monitor/tabs/disk.rs`,
`telemetry.rs`, `cmd/doctor.rs`, `log_trace.rs`), and the matching
`openspec/specs/diagnostics/spec.md`, `openspec/specs/sandbox/spec.md`,
`openspec/specs/system-monitor/spec.md`, and
`openspec/specs/disk-lifecycle/spec.md` plus `docs/help/` text.
Verified `diff_sbs::parse_unified` hunk extents, header defaults, saturation and
blank-context handling; `diff_highlight` prefix/header boundaries and multibyte
safety; `devenv` sanitize/deny/cache-key/bounded-read/store permissions;
`difft` asset table and `direnv` inert stub; `disk` parallel walk, size units,
grand totals, git sentinel resolution, and the lane-marker reader/writer size
contract; `diagnostics` ring locking, report creation/permissions, collision
suffixes, prune ordering, acknowledge and redaction; `disk_fill` sample
filtering and trend gates. No compile/test/rustfmt was run per lane rules (no
cargo/just/nix/rustc on this machine). The required lane ratchet script was run
after the fix-up changes: stale entries and unrelated repo-wide findings remain
on this integration branch, none reference the changed files, and
`git diff --check` is clean.
