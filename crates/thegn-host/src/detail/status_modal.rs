//! The expanded `thegn status` dashboard opened by the far-right daemon chip: a
//! stacked-sections popup covering daemon identity + health + policy, the
//! daemon's live session table, both processes' memory/CPU trends, and the full
//! event-loop rollup. A child module of `detail` (like `ci_drill` / `usage_dash`)
//! so it reaches the private `DetailOverlay` fields.
//!
//! **Where the session numbers come from.** Not the lease table — that records
//! only *detached* sessions (`kind = "relay"`, deleted again on attach), so a
//! daemon busy serving panes used to report `sessions 0 (0 attached)`. The
//! daemon's in-memory registry is the source of truth; the compositor receives
//! it from the shared sessions view stream and parks the latest body in
//! [`DaemonSessions`]. The stream pump wakes the loop only when a view frame
//! arrives, so an open modal adds no polling timer.

use super::{
    Cell, DetailOverlay, GraphSection, Placement, RowActs, Section, SectionsCursor, SectionsDetail,
    TableSection, fmt_eta, plot_cols, spacer, trunc,
};
use crate::chrome::{FrameModel, S};
use crate::seg::Tok;
use thegn_core::theme::Hue;
use thegn_svc::control::SessionInfo;

/// The overlay title — also the marker `refresh_open` uses to recognise a
/// still-open status modal when fresh data lands.
pub(crate) const TITLE: &str = "thegn status";

/// Requested content width. The popup clamps this to the screen (see
/// `super::sections`), and every derived size reads the CLAMPED width back —
/// feeding a sample count derived from 88 into a plot the layer shrank to 68
/// cells would silently drop the newest samples, because `viz::braille_graph`
/// truncates rather than resamples.
const WANT_COLS: usize = 88;

/// Floor for the requested width, so a narrow terminal still gets the old
/// single-column reading rather than an unusably squeezed grid.
const MIN_COLS: usize = 44;

/// Below this width the key/value grids collapse to one column and the session
/// table sheds its optional columns.
const WIDE_AT: usize = 70;

/// Body rows the session table shows before collapsing the tail into `+N more`.
const MAX_SESSION_ROWS: usize = 6;

/// The daemon's live session list, carried by the shared view stream.
/// The states are distinct on purpose: "no roster yet" must not render the
/// same as "the daemon owns nothing".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum DaemonSessions {
    /// Not asked yet (or the daemon answered `/health` but not `/v1/sessions`).
    #[default]
    Unknown,
    /// The daemon's own registry, newest last (the daemon sorts by open time).
    Live(Vec<SessionInfo>),
}

/// Human-readable byte size (RSS): "180.0M", "1.4G", "42B".
pub(crate) fn human_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b}B")
    } else {
        format!("{v:.1}{}", UNITS[i])
    }
}

/// Coarse duration, largest two units: "2d 3h", "4h 12m", "5m 9s", "8s".
pub(crate) fn fmt_uptime(secs: u64) -> String {
    let (d, h, m, s) = (
        secs / 86400,
        (secs % 86400) / 3600,
        (secs % 3600) / 60,
        secs % 60,
    );
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m {s}s")
    } else {
        format!("{s}s")
    }
}

/// Microsecond duration as the tightest readable unit: "88µs", "1.2ms", "3.4s".
fn fmt_us(us: u64) -> String {
    if us < 1_000 {
        format!("{us}µs")
    } else if us < 1_000_000 {
        format!("{:.1}ms", us as f64 / 1_000.0)
    } else {
        format!("{:.1}s", us as f64 / 1_000_000.0)
    }
}

/// A `p50 … · p99 …` latency pair. Renders `—` when the interval saw no samples
/// (the profiler reports 0 for "never happened", which would read as "instant").
fn pair(p50: u64, p99: u64) -> String {
    if p50 == 0 && p99 == 0 {
        "—".into()
    } else {
        format!("p50 {} · p99 {}", fmt_us(p50), fmt_us(p99))
    }
}

/// Uses the sample count, never a zero percentile, to decide whether the window
/// has samples; zero is also the histogram's 0–1 µs bucket.
fn tail_cell(samples: u64, p50: u64, p95: u64, p99: u64) -> String {
    if samples == 0 {
        "no samples".into()
    } else if samples < crate::perf::TAIL_MIN_SAMPLES {
        format!("p50 {} · n={samples} (sparse)", fmt_us(p50))
    } else {
        format!(
            "p50 {} · p95 {} · p99 {}",
            fmt_us(p50),
            fmt_us(p95),
            fmt_us(p99)
        )
    }
}

/// Uses the sample count, never a zero percentile, to decide whether the window
/// has samples; zero is also the histogram's 0–1 µs bucket.
fn tail_only(samples: u64, p95: u64, p99: u64) -> String {
    if samples == 0 {
        "no samples".into()
    } else if samples < crate::perf::TAIL_MIN_SAMPLES {
        format!("p99 {} · n={samples} (sparse)", fmt_us(p99))
    } else {
        format!("p95 {} · p99 {}", fmt_us(p95), fmt_us(p99))
    }
}

/// One-word summary of the chip state for the modal's role line.
pub(crate) fn role_word(state: crate::chrome::DaemonChipState) -> &'static str {
    use crate::chrome::DaemonChipState::{Client, Error, NonPersist, Persist, Server};
    match state {
        NonPersist => "non-persistent (inline pane)",
        Persist => "persistent (daemon-backed)",
        Server => "server (serving remote clients)",
        Client => "client (remote daemon)",
        Error => "ERROR (daemon crashed or wedged — heartbeat stale)",
    }
}

/// Liveness from the registry heartbeat: `healthy` while within the discovery
/// TTL, `stale …` past it (a daemon whose heartbeat lapsed is one clients can no
/// longer discover, even if its process is still up).
fn health_note(status: &crate::chrome::DaemonStatus, now_ms: i64) -> (String, Tok) {
    use thegn_svc::control::client::DAEMON_HEARTBEAT_TTL_MS;
    // A stale registry row (crashed/wedged daemon): distinguish it from a
    // never-registered "no daemon" — the probe on activation says whether the
    // socket is unreachable or the daemon is alive but wedged.
    if status.stale {
        let age = now_ms.saturating_sub(status.heartbeat_at).max(0);
        let ago = fmt_uptime((age / 1000) as u64);
        return (
            format!("crashed/wedged · heartbeat {ago} ago (stale)"),
            Tok::Hue(Hue::Red),
        );
    }
    if !status.present {
        return ("no daemon".into(), Tok::Slot(S::Ghost));
    }
    let age = now_ms.saturating_sub(status.heartbeat_at).max(0);
    let ago = fmt_uptime((age / 1000) as u64);
    if age <= DAEMON_HEARTBEAT_TTL_MS {
        (
            format!("healthy · heartbeat {ago} ago"),
            Tok::Hue(Hue::Green),
        )
    } else {
        (format!("stale · heartbeat {ago} ago"), Tok::Hue(Hue::Amber))
    }
}

/// Shorten a path for display, collapsing `$HOME` to `~`.
fn tilde(p: &str) -> String {
    tilde_with(p, std::env::var("HOME").ok().as_deref())
}

/// `tilde` with `$HOME` injected. Collapses only on a whole-component match:
/// `HOME=/home/bob` must leave `/home/bobby/x` alone rather than render it as
/// `~by/x`. A trailing `/` on `$HOME` is ignored.
fn tilde_with(p: &str, home: Option<&str>) -> String {
    let Some(h) = home
        .map(|h| h.trim_end_matches('/'))
        .filter(|h| !h.is_empty())
    else {
        return p.to_string();
    };
    match p.strip_prefix(h) {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("~{rest}"),
        _ => p.to_string(),
    }
}

/// The `[daemon]` policy cells: how long a detached PTY stays warm, when an idle
/// daemon exits, and whether new panes route through it at all. Zero means
/// "never" for both knobs, and `idle_exit_secs` is ignored in serve mode — the
/// TCP listener must outlive "no sessions yet" (`daemon::idle_exit_window`).
fn policy_cells(
    cfg: &thegn_core::config::DaemonConfig,
    status: &crate::chrome::DaemonStatus,
) -> Vec<(String, String, Tok)> {
    // Policy knobs are coarse durations, so `fmt_eta` ("30m", "1h 0m") reads
    // better here than `fmt_uptime`'s second-precision "30m 0s".
    let grace = if cfg.lease_grace_secs == 0 {
        "never reap".to_string()
    } else {
        fmt_policy(cfg.lease_grace_secs)
    };
    let idle = if !status.tcp_addr.is_empty() {
        "n/a (serve mode)".to_string()
    } else if cfg.idle_exit_secs == 0 {
        "never".to_string()
    } else {
        fmt_policy(cfg.idle_exit_secs)
    };
    let route = if cfg.enabled {
        ("panes route to daemon".to_string(), Tok::Hue(Hue::Green))
    } else {
        ("inline ([daemon] off)".to_string(), Tok::Slot(S::Ghost))
    };
    vec![
        ("lease grace".into(), grace, Tok::Slot(S::Text)),
        ("idle exit".into(), idle, Tok::Slot(S::Text)),
        ("routing".into(), route.0, route.1),
    ]
}

/// A non-zero policy duration: `fmt_eta`'s coarse minutes, except below one
/// minute, where `fmt_eta` would print `0m` for a valid `lease_grace_secs = 30`.
fn fmt_policy(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else {
        fmt_eta(secs)
    }
}

/// Daemon identity + endpoint, as key/value pairs for the wide grid.
fn identity_cells(
    model: &FrameModel,
    ctx: &super::StatusCtx,
    wide: bool,
) -> Vec<(String, String, Tok)> {
    let d = ctx.daemon;
    let mut kv: Vec<(String, String, Tok)> = vec![(
        "role".into(),
        role_word(model.daemon_state).into(),
        Tok::Slot(S::Text),
    )];
    if !d.present {
        kv.push((
            "daemon".into(),
            "none (inline panes only)".into(),
            Tok::Slot(S::Ghost),
        ));
        return kv;
    }
    kv.push((
        "pid".into(),
        d.pid.map_or("—".into(), |p| p.to_string()),
        Tok::Slot(S::Dim),
    ));
    if !d.version.is_empty() {
        kv.push(("version".into(), d.version.clone(), Tok::Slot(S::Dim)));
    }
    if !d.hostname.is_empty() {
        kv.push(("host".into(), d.hostname.clone(), Tok::Slot(S::Dim)));
    }
    let uptime = ctx.now_ms.saturating_sub(d.started_at_ms).max(0) as u64 / 1000;
    kv.push(("uptime".into(), fmt_uptime(uptime), Tok::Slot(S::Text)));
    if !d.daemon_id.is_empty() {
        // The registry handle is long; its leading bytes are enough to match
        // against a log line or `thegn session list`.
        kv.push((
            "daemon id".into(),
            trunc(d.daemon_id.clone(), 12),
            Tok::Slot(S::Dim),
        ));
    }
    kv.push((
        "transport".into(),
        if d.remote {
            "remote".into()
        } else if cfg!(windows) {
            "named pipe".into()
        } else {
            "unix socket".into()
        },
        Tok::Slot(S::Dim),
    ));
    kv.push((
        "TCP listener".into(),
        if d.tcp_addr.is_empty() {
            "—".into()
        } else {
            d.tcp_addr.clone()
        },
        if d.tcp_addr.is_empty() {
            Tok::Slot(S::Ghost)
        } else {
            Tok::Hue(Hue::Blue)
        },
    ));
    if !d.control_origin.is_empty() {
        kv.push((
            "public origin".into(),
            d.control_origin.clone(),
            Tok::Hue(Hue::Blue),
        ));
    }
    // The endpoint and scope are long paths; at narrow widths they'd swallow a
    // grid column, so give them a generous budget only when there is room.
    let path_w = if wide { 46 } else { 30 };
    if !d.scope.is_empty() {
        kv.push((
            "scope".into(),
            trunc(tilde(&d.scope), path_w),
            Tok::Slot(S::Ghost),
        ));
    }
    if !d.endpoint.is_empty() {
        kv.push((
            "endpoint".into(),
            trunc(tilde(&d.endpoint), path_w),
            Tok::Slot(S::Ghost),
        ));
    }
    kv
}

/// The session table's heading note: `N live · N attached · N warm`, or the
/// probe state when there is no list to summarise.
/// `age_secs` is how old the live list is (the probe is re-run while the modal
/// is open, so this normally reads "just now"); past `SESSIONS_STALE_SECS`
/// the note says so in amber rather than letting an old table look live.
fn sessions_note(s: &DaemonSessions, age_secs: Option<u64>) -> (String, Tok) {
    match s {
        DaemonSessions::Unknown => ("unavailable".into(), Tok::Slot(S::Ghost)),
        DaemonSessions::Live(all) => {
            let v = live_only(all);
            if v.is_empty() {
                return match age_secs {
                    Some(a) if a >= SESSIONS_STALE_SECS => (
                        format!("none · as of {} ago", fmt_uptime(a)),
                        Tok::Hue(Hue::Amber),
                    ),
                    _ => ("none".into(), Tok::Slot(S::Ghost)),
                };
            }
            let attached: u64 = v.iter().map(|s| u64::from(s.attached_clients)).sum();
            let warm = v.iter().filter(|s| s.attached_clients == 0).count();
            let base = format!("{} live · {attached} attached · {warm} warm", v.len());
            match age_secs {
                Some(a) if a >= SESSIONS_STALE_SECS => (
                    format!("{base} · as of {} ago", fmt_uptime(a)),
                    Tok::Hue(Hue::Amber),
                ),
                _ => (base, Tok::Slot(S::Text)),
            }
        }
    }
}

/// The sessions still running. The daemon's roster also carries recently
/// finished sessions (tombstones, `exited_at_ms` set) so supervisors can see
/// which workers are done; those are neither live nor warm.
fn live_only(v: &[SessionInfo]) -> Vec<&SessionInfo> {
    v.iter().filter(|s| s.exited_at_ms.is_none()).collect()
}

/// Age past which the live session table is flagged as stale.
const SESSIONS_STALE_SECS: u64 = 15;

/// Whether `slot` currently holds the status modal (for the loop's
/// re-probe-while-open cadence).
pub(crate) fn is_open(slot: Option<&DetailOverlay>) -> bool {
    slot.is_some_and(|ov| ov.title == TITLE)
}

/// One row per daemon session. `att` is the real attached-client count the
/// daemon maintains (`LiveMeta.attached`), not a lease-table guess.
/// The footprint breakdown: the compositor, the daemon, then one row per
/// registered child group, then the total.
///
/// Rows rather than a graph because the set is open: a group appears when the
/// first language server starts and disappears when the last one stops, which a
/// fixed set of plotted series cannot represent.
fn child_rows(
    self_rss: u64,
    daemon_rss: Option<u64>,
    kids: &[thegn_metrics::ChildGroup],
) -> TableSection {
    let header = vec![
        "component".into(),
        "procs".into(),
        "memory".into(),
        "cpu".into(),
    ];
    let mut rows: Vec<Vec<Cell>> = Vec::with_capacity(kids.len() + 3);
    let row = |label: String, n: String, rss: u64, cpu: Option<f32>, tone: Tok| {
        vec![
            Cell::Text(label, tone),
            Cell::Text(n, Tok::Slot(S::Dim)),
            Cell::Text(human_bytes(rss), Tok::Slot(S::Text)),
            Cell::Text(
                cpu.map(|c| format!("{c:.0}%"))
                    .unwrap_or_else(|| "—".into()),
                Tok::Slot(S::Dim),
            ),
        ]
    };
    let mut total = self_rss;
    rows.push(row(
        "compositor".into(),
        "1".into(),
        self_rss,
        None,
        Tok::Hue(Hue::Green),
    ));
    if let Some(d) = daemon_rss {
        total = total.saturating_add(d);
        // Blue for the daemon, matching the memory graph's second series and the
        // monitor's process tab.
        rows.push(row(
            "daemon".into(),
            "1".into(),
            d,
            None,
            Tok::Hue(Hue::Blue),
        ));
    }
    for g in kids {
        total = total.saturating_add(g.rss_bytes);
        rows.push(row(
            g.group.clone(),
            g.count.to_string(),
            g.rss_bytes,
            g.cpu_pct,
            Tok::Slot(S::Text),
        ));
    }
    let procs: usize =
        1 + usize::from(daemon_rss.is_some()) + kids.iter().map(|g| g.count).sum::<usize>();
    rows.push(row(
        "total".into(),
        procs.to_string(),
        total,
        None,
        Tok::Slot(S::Text),
    ));
    TableSection {
        header,
        rows,
        sel: None,
    }
}

fn session_rows(v: &[&SessionInfo], now_ms: i64, wide: bool) -> TableSection {
    let mut header: Vec<String> = vec!["id".into(), "program".into()];
    if wide {
        header.push("worktree".into());
        header.push("size".into());
    }
    header.extend(["att".into(), "age".into(), "lease".into()]);

    let shown = v.len().min(MAX_SESSION_ROWS);
    let mut rows: Vec<Vec<Cell>> = v
        .iter()
        .take(shown)
        .map(|s| {
            let age = (now_ms.saturating_sub(s.created_at_ms).max(0) / 1000) as u64;
            let att_tone = if s.attached_clients > 0 {
                Tok::Hue(Hue::Green)
            } else {
                Tok::Slot(S::Ghost)
            };
            // A detached session either counts down its relay grace or, with
            // `lease_grace_secs = 0`, stays warm indefinitely.
            let lease = match (s.attached_clients, s.lease_expires_at) {
                (n, _) if n > 0 => "—".to_string(),
                (_, Some(at)) => format!(
                    "warm {}",
                    fmt_eta((at.saturating_sub(now_ms).max(0) / 1000) as u64)
                ),
                (_, None) => "warm".to_string(),
            };
            let mut row = vec![
                Cell::Text(trunc(s.id.clone(), 10), Tok::Slot(S::Text)),
                Cell::Text(trunc(s.program.clone(), 12), Tok::Slot(S::Text)),
            ];
            if wide {
                row.push(Cell::Text(
                    s.worktree
                        .as_deref()
                        .map(|w| trunc(w.rsplit('/').next().unwrap_or(w).to_string(), 18))
                        .unwrap_or_else(|| "—".into()),
                    Tok::Slot(S::Dim),
                ));
                row.push(Cell::Text(
                    format!("{}×{}", s.cols, s.rows),
                    Tok::Slot(S::Dim),
                ));
            }
            row.push(Cell::Text(s.attached_clients.to_string(), att_tone));
            row.push(Cell::Text(fmt_uptime(age), Tok::Slot(S::Dim)));
            row.push(Cell::Text(lease, Tok::Slot(S::Ghost)));
            row
        })
        .collect();
    if v.len() > shown {
        let mut more = vec![Cell::Text(
            format!("+{} more", v.len() - shown),
            Tok::Slot(S::Ghost),
        )];
        more.resize_with(header.len(), || {
            Cell::Text(String::new(), Tok::Slot(S::Ghost))
        });
        rows.push(more);
    }
    TableSection {
        header,
        rows,
        sel: None,
    }
}

fn plugin_rows_table(rows: &[crate::plugin_stats::PluginCounters]) -> TableSection {
    let header = [
        "plugin", "busy", "refused", "timeout", "lost", "drops", "bridge",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let rows = rows
        .iter()
        .map(|row| {
            let count = |value: u64| {
                Cell::Text(
                    count_cell(value),
                    if value > 0 {
                        Tok::Hue(Hue::Amber)
                    } else {
                        Tok::Slot(S::Dim)
                    },
                )
            };
            let bridge = row.bridge;
            let bridge_has_counts = bridge.timed_out > 0
                || bridge.cancelled > 0
                || bridge.late_replies > 0
                || bridge.malformed > 0
                || bridge.closed_wakeups > 0;
            let bridge_text = format!(
                "{}/{}/{}/{}/{}",
                count_cell(bridge.timed_out),
                count_cell(bridge.cancelled),
                count_cell(bridge.late_replies),
                count_cell(bridge.malformed),
                count_cell(bridge.closed_wakeups),
            );
            vec![
                Cell::Text(row.plugin.clone(), Tok::Slot(S::Text)),
                Cell::Text(row.in_flight.to_string(), Tok::Slot(S::Dim)),
                count(row.rejected),
                count(row.timed_out),
                count(row.lost),
                count(row.queue_drops),
                Cell::Text(
                    bridge_text,
                    if bridge_has_counts {
                        Tok::Hue(Hue::Amber)
                    } else {
                        Tok::Slot(S::Dim)
                    },
                ),
            ]
        })
        .collect();
    TableSection {
        header,
        rows,
        sel: None,
    }
}

fn count_cell(count: u64) -> String {
    if count > 9999 {
        "9999+".into()
    } else {
        count.to_string()
    }
}

fn plugin_sections(rows: &[crate::plugin_stats::PluginCounters]) -> Vec<Section> {
    if rows.is_empty() {
        Vec::new()
    } else {
        vec![
            spacer(),
            Section::Heading {
                label: "plugins".into(),
                note: Some(format!("{} with host.call activity", rows.len())),
            },
            Section::Table(plugin_rows_table(rows)),
        ]
    }
}

/// The event-loop rollup, as grid cells. Every one of these is already measured
/// by `crate::perf` each interval and was previously discarded.
fn loop_cells(p: &crate::perf::PerfSnapshot) -> Vec<(String, String, Tok)> {
    let dim = Tok::Slot(S::Dim);
    let idle_tone = if p.idle_ratio >= 0.9 {
        Tok::Hue(Hue::Green)
    } else if p.idle_ratio >= 0.5 {
        Tok::Hue(Hue::Amber)
    } else {
        Tok::Hue(Hue::Red)
    };
    let over = p.render_p50_over_budget;
    vec![
        (
            "render".into(),
            tail_cell(
                p.frame_samples,
                p.render_p50_us,
                p.render_p95_us,
                p.render_p99_us,
            ),
            if over { Tok::Hue(Hue::Red) } else { dim },
        ),
        (
            "input→submit".into(),
            tail_cell(
                p.input_samples,
                p.input_p50_us,
                p.input_p95_us,
                p.input_p99_us,
            ),
            dim,
        ),
        (
            "encode/submit".into(),
            pair(p.flush_p50_us, p.flush_p99_us),
            dim,
        ),
        (
            "sink write p99".into(),
            if p.writer_frames == 0 {
                "no samples".into()
            } else {
                fmt_us(p.writer_write_p99_us)
            },
            dim,
        ),
        (
            "input→sink".into(),
            tail_only(
                p.writer_input_samples,
                p.writer_input_p95_us,
                p.writer_input_p99_us,
            ),
            dim,
        ),
        (
            "submit→sink".into(),
            tail_only(
                p.writer_frames,
                p.writer_completion_p95_us,
                p.writer_completion_p99_us,
            ),
            dim,
        ),
        ("drain".into(), pair(p.drain_p50_us, p.drain_p99_us), dim),
        ("switch".into(), pair(p.switch_p50_us, p.switch_p99_us), dim),
        (
            "frames".into(),
            format!(
                "{:.0}/s ({:.0} pane · {:.0} full)",
                p.renders_per_s, p.pane_frames_per_s, p.full_frames_per_s
            ),
            Tok::Slot(S::Text),
        ),
        (
            "skips".into(),
            format!("{:.0}/s", p.render_skips_per_s),
            dim,
        ),
        (
            "pty".into(),
            format!(
                "{}/s · {:.0} chunks/s",
                thegn_metrics::fmt_rate(p.pty_bytes_per_s as u64).trim(),
                p.pty_chunks_per_s
            ),
            dim,
        ),
        (
            "loop idle".into(),
            format!("{:.1}%", p.idle_ratio * 100.0),
            idle_tone,
        ),
        (
            "render busy".into(),
            format!("{:.1}%", p.render_busy_ratio * 100.0),
            dim,
        ),
        (
            "budget".into(),
            fmt_us(crate::perf::frame_budget_us()),
            Tok::Slot(S::Ghost),
        ),
        (
            "hot source".into(),
            format!("{} · {:.0}/s", p.hot_source, p.hot_items_per_s),
            dim,
        ),
    ]
}

/// Build the expanded status dashboard. Anchored upward from the statusbar chip
/// like the other bottom-bar detail popups, and scrollable when it outgrows the
/// screen (`sections` clamps `rows` to what the layer will actually draw).
pub(super) fn status_detail(
    model: &FrameModel,
    ctx: &super::StatusCtx,
    near: Placement,
) -> DetailOverlay {
    let detail = build_sections(model, ctx);
    super::sections_detail(TITLE, WANT_COLS, detail, near, ctx.screen)
}

/// Rebuild the status modal in place, iff the user still has it open. Called
/// whenever fresh data lands (the sessions view, the daemon snapshot, a stats
/// sample), so the table fills and the graphs animate without a new wake source
/// — every caller rides a drain that already happens. Returns `true` when it
/// repainted.
pub(crate) fn refresh_open(
    slot: &mut Option<DetailOverlay>,
    model: &FrameModel,
    ctx: &super::StatusCtx,
) -> bool {
    let Some(ov) = slot.as_mut() else {
        return false;
    };
    if ov.title != TITLE {
        return false;
    }
    let detail = build_sections(model, ctx);
    let content: usize = detail.sections.iter().map(Section::height).sum();
    ov.rows = content.min(ctx.screen.rows.saturating_sub(3)).max(1);
    ov.set_sections(detail);
    // The stack can shrink under the user (a session closed); keep the viewport
    // inside the new content rather than stranding it past the end.
    ov.scroll = ov.scroll.min(ov.scroll_max());
    true
}

/// The section stack, shared by the initial build and every in-place refresh.
fn build_sections(model: &FrameModel, ctx: &super::StatusCtx) -> SectionsDetail {
    let d = ctx.daemon;
    // Read the CLAMPED width back: `sections` shrinks the request to fit the
    // screen, and every derived size (grid columns, plot samples) must agree
    // with what actually gets drawn.
    let w = WANT_COLS
        .min(ctx.screen.cols.saturating_sub(6))
        .max(MIN_COLS);
    let wide = w >= WIDE_AT;
    let gcols = if wide { 2 } else { 1 };
    let n = plot_cols(w);
    let mut secs: Vec<Section> = Vec::new();
    let mut cursor = None;

    // --- Daemon identity, health, policy -----------------------------------
    let (note, tone) = health_note(d, ctx.now_ms);
    secs.push(Section::HeadingToned {
        label: "daemon".into(),
        label_tone: Tok::Slot(S::Dim),
        note,
        tone,
    });
    // Identity and policy share ONE grid so their key columns align — two
    // adjacent grids size their columns independently and would step.
    let mut cells = identity_cells(model, ctx, wide);
    if d.present {
        cells.extend(policy_cells(ctx.daemon_cfg, d));
        cells.push((
            "panes here".into(),
            format!("{} of {}", model.daemon_panes, model.pane_count),
            Tok::Slot(S::Dim),
        ));
    }
    secs.push(Section::Grid { cols: gcols, cells });

    // --- The daemon's live session registry --------------------------------
    secs.push(spacer());
    let (snote, stone) = sessions_note(ctx.sessions, ctx.sessions_age_secs);
    secs.push(Section::HeadingToned {
        label: "sessions".into(),
        label_tone: Tok::Slot(S::Dim),
        note: snote,
        tone: stone,
    });
    if let DaemonSessions::Live(all) = ctx.sessions {
        let v = live_only(all);
        if !v.is_empty() {
            let table = secs.len();
            let shown = v.len().min(MAX_SESSION_ROWS);
            let rows = v
                .iter()
                .take(shown)
                .map(|session| RowActs {
                    id: session.id.clone(),
                    enter: None,
                    keys: Vec::new(),
                })
                .collect();
            cursor = Some(SectionsCursor { table, rows });
            secs.push(Section::Table(session_rows(&v, ctx.now_ms, wide)));
        }
    }

    // --- Both processes' footprint -----------------------------------------
    let (self_rss, _, daemon_rss, daemon_cpu) = ctx.hist.last_proc();
    let has_daemon_proc = d.present && d.pid.is_some();
    // The sampler follows the registry pid even for a stale (wedged) row, so
    // the last daemon RSS can be non-zero while no live daemon is shown; the
    // headline total must count exactly what the footprint table counts.
    let counted_daemon_rss = if has_daemon_proc { daemon_rss } else { 0 };
    let kids = ctx.hist.children();
    let kids_rss = ctx.hist.children_rss();
    secs.push(spacer());
    secs.push(Section::Heading {
        label: "thegn process".into(),
        // The headline is the TOTAL once there are children to count. Leading
        // with the compositor's own RSS is what made thegn look like it used
        // 507 MB while its language servers held another gigabyte.
        note: Some(match (has_daemon_proc, kids_rss > 0) {
            (_, true) => format!(
                "up {} · {} total",
                fmt_uptime(ctx.uptime_secs),
                human_bytes(
                    self_rss
                        .saturating_add(counted_daemon_rss)
                        .saturating_add(kids_rss)
                )
            ),
            (true, false) => format!(
                "up {} · thegn {} · daemon {}",
                fmt_uptime(ctx.uptime_secs),
                human_bytes(self_rss),
                human_bytes(daemon_rss)
            ),
            (false, false) => format!(
                "up {} · thegn {}",
                fmt_uptime(ctx.uptime_secs),
                human_bytes(self_rss)
            ),
        }),
    });
    // Subitems: one row per group, not per process. The count is unbounded —
    // zero language servers or a hundred — so a row per server would be
    // unreadable at ten and unusable at a hundred, while the group row stays
    // one line and carries the count.
    if !kids.is_empty() {
        secs.push(Section::Table(child_rows(
            self_rss,
            has_daemon_proc.then_some(daemon_rss),
            kids,
        )));
    }
    secs.push(Section::Graph(GraphSection {
        // "MEMORY", not "RSS": the acronym meant nothing to anyone who hadn't
        // read proc(5). The footer keeps the term so it stays greppable.
        label: "MEMORY".into(),
        cur: human_bytes(self_rss),
        // The footer is clipped at the content width, and `w` floors at
        // MIN_COLS — so the pids, not the explainer, are what a narrow popup
        // gives up.
        footer: Some(match (wide, d.pid) {
            (true, Some(p)) => format!(
                "resident memory (RSS) · pid {} · daemon pid {p} · {n} samples",
                std::process::id()
            ),
            (true, None) => format!(
                "resident memory (RSS) · pid {} · {n} samples",
                std::process::id()
            ),
            (false, _) => format!("resident memory (RSS) · {n} samples"),
        }),
        series: ctx.hist.self_rss_series(n),
        // Green for ours against the daemon's blue — the same pairing the
        // monitor's process tab uses, and off the app-wide purple "memory" hue
        // so the two series in this one block can't be confused.
        tone: Tok::Hue(Hue::Green),
        height: 6,
        // Stacking the daemon's RSS under our own in one block (the plot splits
        // in half) reads the comparison at a glance and costs 6 fewer rows than
        // a second graph.
        series2: has_daemon_proc.then(|| (ctx.hist.daemon_rss_series(n), Tok::Hue(Hue::Blue))),
        ..Default::default()
    }));
    if has_daemon_proc {
        secs.push(Section::Sparkrow {
            label: "daemon cpu".into(),
            spark: ctx.hist.daemon_cpu_series(24),
            cur: format!("{daemon_cpu:.0}%"),
            tone: Tok::Hue(Hue::Blue),
        });
        secs.push(Section::Sparkrow {
            label: "daemon rss".into(),
            spark: ctx.hist.daemon_rss_series(24),
            cur: human_bytes(daemon_rss),
            tone: Tok::Hue(Hue::Blue),
        });
    }

    // --- Plugin host.call pressure (cumulative since start) -------------------
    let plugin_rows = crate::plugin_stats::snapshot();
    secs.extend(plugin_sections(&plugin_rows));

    // --- Event-loop rollup (the same data `thegn::perf` logs) --------------
    secs.push(spacer());
    if ctx.loop_perf.has_data() {
        let p = ctx.loop_perf.last();
        secs.push(Section::Heading {
            label: "loop".into(),
            note: Some(format!("{:.0} wakes/s", p.wakes_per_s)),
        });
        secs.push(Section::Graph(GraphSection {
            label: "WAKES".into(),
            cur: format!("{:.0}/s", p.wakes_per_s),
            footer: None,
            series: ctx.loop_perf.wakes_series(n),
            tone: Tok::Hue(Hue::Amber),
            height: 3,
            series2: None,
            ..Default::default()
        }));
        secs.push(Section::Grid {
            cols: gcols,
            cells: loop_cells(p),
        });
    } else {
        secs.push(Section::Heading {
            label: "loop".into(),
            note: Some("profiler off — set THEGN_PERF=1".into()),
        });
    }
    SectionsDetail {
        sections: secs,
        cursor,
    }
}

#[cfg(test)]
mod session_roster_tests {
    use super::*;
    use crate::compositor::Rect;
    use crate::detail::StatusCtx;
    use crate::panel::docs::PanelDocs;
    use thegn_svc::control::SessionInfo;

    fn session(id: &str) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            ..Default::default()
        }
    }

    fn selected_id(overlay: &DetailOverlay) -> Option<&str> {
        overlay
            .sections_cursor()?
            .rows
            .get(overlay.sel)
            .map(|row| row.id.as_str())
    }

    #[test]
    fn live_roster_refresh_keeps_selection_by_session_id_and_recovers_after_reconnect() {
        let model = FrameModel::default();
        let mut docs = PanelDocs {
            daemon_sessions: crate::detail::DaemonSessions::Live(vec![
                session("one"),
                session("selected"),
                session("three"),
            ]),
            ..PanelDocs::default()
        };
        let cfg = thegn_core::config::DaemonConfig::default();
        let ctx = StatusCtx::new(&docs, 0, Rect::full(120, 40), &cfg);
        let mut overlay = status_detail(&model, &ctx, Placement::Center);
        overlay.sel = 1;
        overlay.sync_sections_sel();
        assert_eq!(selected_id(&overlay), Some("selected"));

        docs.daemon_sessions = crate::detail::DaemonSessions::Live(vec![
            session("inserted"),
            session("three"),
            session("one"),
            session("selected"),
        ]);
        let ctx = StatusCtx::new(&docs, 0, Rect::full(120, 40), &cfg);
        let mut slot = Some(overlay);
        assert!(refresh_open(&mut slot, &model, &ctx));
        assert_eq!(
            selected_id(slot.as_ref().expect("modal remains open")),
            Some("selected")
        );

        // Removing the selected session clamps the cursor to a remaining row.
        docs.daemon_sessions =
            crate::detail::DaemonSessions::Live(vec![session("three"), session("one")]);
        let ctx = StatusCtx::new(&docs, 0, Rect::full(120, 40), &cfg);
        assert!(refresh_open(&mut slot, &model, &ctx));
        assert_eq!(
            selected_id(slot.as_ref().expect("modal remains open")),
            Some("one")
        );

        // A reconnect snapshot replaces stale rows and establishes a new
        // selectable roster.
        docs.daemon_sessions = crate::detail::DaemonSessions::Live(vec![session("reconnected")]);
        let ctx = StatusCtx::new(&docs, 0, Rect::full(120, 40), &cfg);
        assert!(refresh_open(&mut slot, &model, &ctx));
        assert_eq!(
            selected_id(slot.as_ref().expect("modal remains open")),
            Some("reconnected")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DaemonSessions, build_sections, child_rows, fmt_policy, live_only, loop_cells,
        plugin_rows_table, plugin_sections, policy_cells, session_rows, sessions_note, tail_cell,
        tail_only, tilde_with,
    };
    use crate::chrome::{DaemonStatus, FrameModel, S};
    use crate::compositor::Rect;
    use crate::detail::StatusCtx;
    use crate::perf::PerfSnapshot;
    use crate::plugin_stats::{PluginCounters, Totals};
    use crate::sections::{Cell, Section};
    use crate::seg::Tok;
    use std::collections::BTreeMap;
    use thegn_core::theme::Hue;
    use thegn_svc::control::SessionInfo;

    fn session(id: &str, attached: u32, exited: Option<i64>) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            program: "zsh".into(),
            attached_clients: attached,
            exited_at_ms: exited,
            ..Default::default()
        }
    }

    #[test]
    fn finished_sessions_are_not_counted_live_or_warm() {
        let all = DaemonSessions::Live(vec![
            session("live-a", 1, None),
            session("done-b", 0, Some(5)),
            session("done-c", 0, Some(6)),
        ]);
        let (note, _) = sessions_note(&all, None);
        assert_eq!(note, "1 live · 1 attached · 0 warm");
        let only_done = DaemonSessions::Live(vec![session("done-b", 0, Some(5))]);
        assert_eq!(sessions_note(&only_done, None).0, "none");
        let DaemonSessions::Live(v) = &all else {
            unreachable!()
        };
        let table = session_rows(&live_only(v), 0, true);
        assert_eq!(table.rows.len(), 1, "a tombstone is not a table row");
    }

    #[test]
    fn stale_tombstone_only_roster_keeps_amber_summary_without_table() {
        let sessions = DaemonSessions::Live(vec![session("done", 0, Some(5))]);
        let hist = crate::telemetry::TelemetryHistory::default();
        let loop_perf = crate::telemetry::LoopPerfHistory::default();
        let daemon = DaemonStatus::default();
        let daemon_cfg = thegn_core::config::DaemonConfig::default();
        let cal = crate::calendar_docs::CalendarDocs::default();
        let ctx = StatusCtx {
            hist: &hist,
            loop_perf: &loop_perf,
            daemon: &daemon,
            sessions: &sessions,
            sessions_age_secs: Some(30),
            daemon_cfg: &daemon_cfg,
            cal: &cal,
            screen: Rect::full(120, 40),
            now_ms: 0,
            uptime_secs: 0,
        };

        let sections = build_sections(&FrameModel::default(), &ctx).sections;
        let sessions_heading = sections
            .iter()
            .position(|section| {
                matches!(section, Section::HeadingToned { label, .. } if label == "sessions")
            })
            .expect("sessions heading");
        assert!(matches!(
            &sections[sessions_heading],
            Section::HeadingToned {
                note,
                tone: Tok::Hue(Hue::Amber),
                ..
            } if note == "none · as of 30s ago"
        ));
        assert!(matches!(
            sections.get(sessions_heading + 1),
            Some(Section::Heading { label, note: None }) if label.is_empty()
        ));
    }

    /// A stale (wedged) registry row keeps its pid, so the sampler still
    /// reports a daemon RSS; the footprint table leaves that daemon out, and
    /// the headline total must agree with the table's total row.
    #[test]
    fn headline_total_excludes_daemon_rss_the_table_leaves_out() {
        let mut hist = crate::telemetry::TelemetryHistory::default();
        hist.push(
            &thegn_metrics::StatsSnapshot {
                self_rss_bytes: Some(1024),
                daemon_rss_bytes: Some(1024 * 1024 * 1024),
                children: vec![thegn_metrics::ChildGroup {
                    group: "lsp".into(),
                    count: 1,
                    rss_bytes: 1024,
                    cpu_pct: None,
                }],
                ..Default::default()
            },
            1_000,
        );
        let loop_perf = crate::telemetry::LoopPerfHistory::default();
        let daemon = DaemonStatus {
            present: false,
            stale: true,
            pid: Some(4242),
            ..DaemonStatus::default()
        };
        let sessions = DaemonSessions::Unknown;
        let daemon_cfg = thegn_core::config::DaemonConfig::default();
        let cal = crate::calendar_docs::CalendarDocs::default();
        let ctx = StatusCtx {
            hist: &hist,
            loop_perf: &loop_perf,
            daemon: &daemon,
            sessions: &sessions,
            sessions_age_secs: None,
            daemon_cfg: &daemon_cfg,
            cal: &cal,
            screen: Rect::full(120, 40),
            now_ms: 0,
            uptime_secs: 0,
        };
        let sections = build_sections(&FrameModel::default(), &ctx).sections;
        let note = sections
            .iter()
            .find_map(|section| match section {
                Section::Heading {
                    label,
                    note: Some(note),
                } if label == "thegn process" => Some(note.clone()),
                _ => None,
            })
            .expect("process heading");
        assert_eq!(note, "up 0s · 2.0K total");
        let table_total = sections
            .iter()
            .find_map(|section| match section {
                Section::Table(table) => table.rows.iter().find_map(|row| match row.as_slice() {
                    [Cell::Text(label, _), _, Cell::Text(rss, _), ..] if label == "total" => {
                        Some(rss.clone())
                    }
                    _ => None,
                }),
                _ => None,
            })
            .expect("footprint total row");
        assert_eq!(table_total, "2.0K");
    }

    #[test]
    fn attached_session_total_exceeds_u32_without_wrapping() {
        let sessions = DaemonSessions::Live(vec![
            session("live-a", u32::MAX, None),
            session("live-b", u32::MAX, None),
        ]);
        assert_eq!(
            sessions_note(&sessions, None).0,
            "2 live · 8589934590 attached · 0 warm"
        );
    }

    #[test]
    fn a_hostile_lease_expiry_does_not_overflow() {
        let mut s = session("warm-a", 0, None);
        s.lease_expires_at = Some(i64::MIN);
        let table = session_rows(&[&s], 1_000, false);
        assert!(
            matches!(table.rows[0].last(), Some(Cell::Text(t, _)) if t == "warm 0m"),
            "an expiry in the past reads as zero"
        );
    }

    #[test]
    fn sub_minute_policy_durations_are_not_zero() {
        assert_eq!(fmt_policy(30), "30s");
        assert_eq!(fmt_policy(1), "1s");
        assert_eq!(fmt_policy(60), "1m");
        assert_eq!(fmt_policy(1800), "30m");
    }

    #[test]
    fn policy_cells_keep_distinct_sub_minute_durations() {
        let cfg = thegn_core::config::DaemonConfig {
            lease_grace_secs: 23,
            idle_exit_secs: 41,
            ..Default::default()
        };
        let status = DaemonStatus::default();
        let cells = policy_cells(&cfg, &status);
        assert_eq!(cells[0].0, "lease grace");
        assert_eq!(cells[0].1, "23s");
        assert_eq!(cells[1].0, "idle exit");
        assert_eq!(cells[1].1, "41s");
    }

    #[test]
    fn tilde_collapses_only_whole_home_components() {
        let home = Some("/home/bob");
        assert_eq!(tilde_with("/home/bob/x/y", home), "~/x/y");
        assert_eq!(tilde_with("/home/bob", home), "~");
        assert_eq!(tilde_with("/home/bobby/x", home), "/home/bobby/x");
        assert_eq!(tilde_with("/home/bob/x", Some("/home/bob/")), "~/x");
        assert_eq!(tilde_with("/srv/x", home), "/srv/x");
        assert_eq!(tilde_with("/srv/x", Some("")), "/srv/x");
        assert_eq!(tilde_with("/srv/x", Some("/")), "/srv/x");
        assert_eq!(tilde_with("/srv/x", None), "/srv/x");
    }

    #[test]
    fn unprimed_child_group_cpu_renders_a_dash_not_zero() {
        let group = |name: &str, cpu| thegn_metrics::ChildGroup {
            group: name.into(),
            count: 2,
            rss_bytes: 1024,
            cpu_pct: cpu,
        };
        let table = child_rows(
            4096,
            None,
            &[group("lsp", None), group("plugin", Some(3.0))],
        );
        let cpu_of = |label: &str| {
            let row = table
                .rows
                .iter()
                .find(|row| matches!(&row[0], Cell::Text(text, _) if text == label))
                .unwrap();
            match &row[3] {
                Cell::Text(text, _) => text.clone(),
                _ => panic!("cpu cell is not text"),
            }
        };
        assert_eq!(cpu_of("lsp"), "—");
        assert_eq!(cpu_of("plugin"), "3%");
    }

    #[test]
    fn tail_cell_uses_the_count_not_a_zero_percentile() {
        assert_eq!(tail_cell(0, 0, 0, 0), "no samples");
        assert_eq!(tail_cell(5, 0, 0, 0), "p50 0µs · n=5 (sparse)");
    }

    #[test]
    fn tail_cell_marks_sparse_and_full_windows() {
        let sparse = tail_cell(1, 512, 512, 512);
        assert!(sparse.contains("(sparse)"));
        assert!(!sparse.contains("p99"));
        assert_eq!(
            tail_cell(20, 512, 1024, 8192),
            "p50 512µs · p95 1.0ms · p99 8.2ms"
        );
        assert_eq!(tail_only(0, 0, 0), "no samples");
        assert!(tail_only(3, 0, 8192).contains("n=3 (sparse)"));
        assert_eq!(tail_only(40, 1024, 8192), "p95 1.0ms · p99 8.2ms");
    }

    #[test]
    fn over_budget_render_tone_uses_exact_flag_when_bucket_is_below_budget() {
        let snapshot = PerfSnapshot {
            frame_samples: 1,
            render_p50_us: 16_384,
            render_p50_over_budget: true,
            ..Default::default()
        };
        let cells = loop_cells(&snapshot);
        let render = cells
            .iter()
            .find(|(label, _, _)| label == "render")
            .expect("render cell");
        assert_eq!(render.2, Tok::Hue(Hue::Red));
        assert_eq!(render.1, "p50 16.4ms · n=1 (sparse)");
    }

    #[test]
    fn loop_cells_report_counts_for_empty_and_sparse_windows() {
        let cells = loop_cells(&PerfSnapshot::default());
        let render = cells
            .iter()
            .find(|(label, _, _)| label == "render")
            .unwrap();
        let input = cells
            .iter()
            .find(|(label, _, _)| label == "input→submit")
            .unwrap();
        assert_eq!(render.1, "no samples");
        assert_eq!(input.1, "no samples");

        let sparse = PerfSnapshot {
            frame_samples: 3,
            render_p50_us: 900,
            ..Default::default()
        };
        let cells = loop_cells(&sparse);
        let render = cells
            .iter()
            .find(|(label, _, _)| label == "render")
            .unwrap();
        assert!(render.1.contains("n=3 (sparse)"));
        assert!(cells.iter().any(|(label, _, _)| label == "submit→sink"));
    }

    #[test]
    fn plugin_rows_render_one_row_per_plugin_and_tone_losses() {
        let rows = [
            PluginCounters {
                plugin: "busy-plugin".into(),
                in_flight: 1,
                ..Default::default()
            },
            PluginCounters {
                plugin: "loss-plugin".into(),
                timed_out: 3,
                lost: 10_000,
                ..Default::default()
            },
        ];
        let table = plugin_rows_table(&rows);
        assert_eq!(
            table.header.iter().map(String::as_str).collect::<Vec<_>>(),
            [
                "plugin", "busy", "refused", "timeout", "lost", "drops", "bridge"
            ]
        );
        assert_eq!(table.rows.len(), 2);
        assert!(matches!(&table.rows[1][3], Cell::Text(text, Tok::Hue(Hue::Amber)) if text == "3"));
        assert!(
            matches!(&table.rows[1][4], Cell::Text(text, Tok::Hue(Hue::Amber)) if text == "9999+")
        );
        assert!(matches!(&table.rows[0][2], Cell::Text(text, Tok::Slot(S::Dim)) if text == "0"));
    }

    #[test]
    fn plugin_rows_are_absent_when_no_plugin_has_counters() {
        assert!(Totals::default().rows(&BTreeMap::new()).is_empty());
        assert!(plugin_sections(&[]).is_empty());

        let sections = plugin_sections(&[PluginCounters {
            plugin: "active-plugin".into(),
            rejected: 1,
            ..Default::default()
        }]);
        assert_eq!(sections.len(), 3);
        assert!(matches!(
            &sections[0],
            Section::Heading { label, note: None } if label.is_empty()
        ));
        assert!(matches!(
            &sections[1],
            Section::Heading { label, note: Some(note) }
                if label == "plugins" && note == "1 with host.call activity"
        ));
        assert!(matches!(&sections[2], Section::Table(_)));

        let table = plugin_rows_table(&[]);
        assert!(table.rows.is_empty());
        assert_eq!(table.header.len(), 7);
    }

    #[test]
    fn plugin_rows_show_bridge_counters_and_tone_them() {
        let rows = [
            PluginCounters {
                plugin: "provider-plugin".into(),
                bridge: thegn_svc::plugin::BridgeStats {
                    timed_out: 2,
                    late_replies: 1,
                    ..Default::default()
                },
                ..Default::default()
            },
            PluginCounters {
                plugin: "other-plugin".into(),
                rejected: 1,
                ..Default::default()
            },
        ];
        let table = plugin_rows_table(&rows);
        assert!(matches!(
            &table.rows[0][6],
            Cell::Text(text, Tok::Hue(Hue::Amber)) if text == "2/0/1/0/0"
        ));
        assert!(matches!(
            &table.rows[1][6],
            Cell::Text(text, Tok::Slot(S::Dim)) if text == "0/0/0/0/0"
        ));
    }
}
