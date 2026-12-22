//! The Remotes overview: one row per remote sandbox with load, memory, disk,
//! health and spend (OpenSpec `remote-sandbox-visibility`, THE-2726).
//!
//! Pure: no I/O, no colours. [`rows_from_fleet`] joins the provider listing,
//! its cost and the cached [`HealthReading`]s; [`sort_rows`] and
//! [`filter_rows`] order and narrow them; [`render`] lays them out for a width
//! as [`Line`]s of toned [`TableCell`]s that the TUI maps onto theme tokens and
//! the CLI prints as plain text. Columns are dropped from the right as the
//! width shrinks. A row that is not running keeps its last sample, greyed with
//! its age: this module never asks for a probe.

use crate::placement::fleet_cost::{self, FleetCost, FleetView};
use crate::remote_health::{self, HealthReading, HealthSource};

/// Warn / crit levels of the row colours (`[remote_health]`-style knobs; the
/// defaults are the issue's).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Thresholds {
    /// Load average per core.
    pub load_warn: f64,
    pub load_crit: f64,
    /// Memory used, percent of the limit.
    pub mem_warn: u64,
    pub mem_crit: u64,
    /// Memory pressure `some avg10`.
    pub psi_warn: f64,
    pub psi_crit: f64,
    /// Disk used, percent of the worst mount.
    pub disk_warn: u64,
    pub disk_crit: u64,
    /// Free space under which a disk is critical, KiB.
    pub disk_free_crit_kib: u64,
    /// Lifetime left, seconds.
    pub life_warn_secs: u64,
    pub life_crit_secs: u64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            load_warn: 0.8,
            load_crit: 1.5,
            mem_warn: 80,
            mem_crit: 92,
            psi_warn: 10.0,
            psi_crit: 40.0,
            disk_warn: 80,
            disk_crit: 90,
            disk_free_crit_kib: 1024 * 1024,
            life_warn_secs: 15 * 60,
            life_crit_secs: 5 * 60,
        }
    }
}

/// A filesystem must be larger than this many free-space floors
/// ([`Thresholds::disk_free_crit_kib`]) for the floor to apply.
pub const DISK_FLOOR_MIN_MULTIPLE: u64 = 4;

/// How bad one figure is. Ordered `Ok < Warn < Crit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Ok,
    Warn,
    Crit,
}

fn grade<T: PartialOrd>(v: T, warn: T, crit: T) -> Severity {
    if v >= crit {
        Severity::Crit
    } else if v >= warn {
        Severity::Warn
    } else {
        Severity::Ok
    }
}

impl Thresholds {
    /// Load per core: `load1 / cpus` (one core when the count is unknown).
    pub fn load(&self, load1: f64, cpus: Option<u32>) -> Severity {
        grade(
            load1 / f64::from(cpus.filter(|c| *c > 0).unwrap_or(1)),
            self.load_warn,
            self.load_crit,
        )
    }

    /// Memory percent, or pressure stall, whichever is worse.
    pub fn mem(&self, percent: Option<u64>, psi: Option<f64>) -> Severity {
        let by_pct = percent.map_or(Severity::Ok, |p| grade(p, self.mem_warn, self.mem_crit));
        let by_psi = psi.map_or(Severity::Ok, |p| grade(p, self.psi_warn, self.psi_crit));
        by_pct.max(by_psi)
    }

    /// A mount's used percent, or critical when under the free-space floor.
    /// The floor only applies to filesystems larger than
    /// [`DISK_FLOOR_MIN_MULTIPLE`] times it (`total_kib`): a small boot or EFI
    /// partition never has a gigabyte free and is graded by percent alone.
    pub fn disk(&self, percent: u64, avail_kib: u64, total_kib: u64) -> Severity {
        let floor_applies = total_kib
            > self
                .disk_free_crit_kib
                .saturating_mul(DISK_FLOOR_MIN_MULTIPLE);
        if floor_applies && avail_kib < self.disk_free_crit_kib {
            Severity::Crit
        } else {
            grade(percent, self.disk_warn, self.disk_crit)
        }
    }

    /// Lifetime left: warn under the first limit, crit under the second.
    pub fn life(&self, left_secs: u64) -> Severity {
        if left_secs < self.life_crit_secs {
            Severity::Crit
        } else if left_secs < self.life_warn_secs {
            Severity::Warn
        } else {
            Severity::Ok
        }
    }
}

/// What the provider says the remote is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowState {
    Run,
    Asleep,
    Booting,
    /// The provider reports a failure (`error`, `failed`, `build_failed`).
    Failed,
    /// Recorded here but no longer listed by the provider.
    Gone,
    /// The provider gave no state word, or one thegn does not recognise.
    Unknown,
}

impl RowState {
    /// Map a provider state word. Only known running words are `Run`; an
    /// unrecognised word is `Unknown`, never assumed live.
    pub fn from_provider(state: Option<&str>) -> Self {
        // Failure words come first: fleet cost counts a Vercel `failed`
        // sandbox as stopped (it no longer bills), but the table must still
        // show it as failed.
        match state.map(|s| s.trim().to_ascii_lowercase()) {
            None => Self::Unknown,
            Some(s)
                if matches!(
                    s.as_str(),
                    "error" | "errored" | "failed" | "build_failed" | "crashed" | "unhealthy"
                ) =>
            {
                Self::Failed
            }
            Some(_) if fleet_cost::is_stopped_state(state) => Self::Asleep,
            Some(s) => match s.as_str() {
                "starting" | "creating" | "booting" | "pending" => Self::Booting,
                "running" | "started" | "active" => Self::Run,
                _ => Self::Unknown,
            },
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Asleep => "asleep",
            Self::Booting => "booting",
            Self::Failed => "failed",
            Self::Gone => "gone",
            Self::Unknown => "?",
        }
    }

    fn rank(self) -> u8 {
        self as u8
    }
}

/// One remote, as the table shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteRow {
    /// Stable identity (`provider/id`).
    pub key: String,
    pub name: String,
    pub provider: String,
    pub worktree: Option<String>,
    pub state: RowState,
    /// The newest reading (kept, greyed, when the remote is not running).
    pub reading: Option<HealthReading>,
    pub burn_per_hour: Option<f64>,
    pub today: Option<f64>,
    pub mtd: Option<f64>,
    /// The provider's `[placement.fleet_budget]` is breached.
    pub over_budget: bool,
}

/// Join the fleet listing, its cost and the health cache into rows (listed
/// remotes first in listing order, then the recorded-but-gone ones).
/// `key_of` gives a listed row's health-cache key (`None` = never sampled).
pub fn rows_from_fleet(
    view: &FleetView,
    cost: &FleetCost,
    health: &dyn HealthSource,
    key_of: &dyn Fn(&fleet_cost::FleetRow) -> Option<String>,
) -> Vec<RemoteRow> {
    let mut out = Vec::with_capacity(view.rows.len() + view.missing.len());
    for (i, row) in view.rows.iter().enumerate() {
        let priced = cost.per_row.get(i).filter(|c| c.id == row.id);
        out.push(RemoteRow {
            key: format!("{}/{}", row.provider, row.id),
            name: row.name.clone().unwrap_or_else(|| row.id.clone()),
            provider: row.provider.clone(),
            worktree: row.worktree.clone(),
            state: RowState::from_provider(row.state.as_deref()),
            reading: key_of(row).and_then(|k| health.reading(&k)),
            burn_per_hour: priced.and_then(|c| c.burn_usd_per_hour),
            today: priced.and_then(|c| c.today_usd),
            mtd: priced.and_then(|c| c.mtd_usd),
            over_budget: cost.budget.iter().any(|b| b.provider == row.provider),
        });
    }
    for rec in &view.missing {
        let keyed = fleet_cost::FleetRow {
            provider: rec.provider.clone(),
            env: rec.env.clone(),
            id: rec.id.clone(),
            worktree: Some(rec.worktree.clone()),
            ..Default::default()
        };
        out.push(RemoteRow {
            key: format!("{}/{}", rec.provider, rec.id),
            name: rec.id.clone(),
            provider: rec.provider.clone(),
            worktree: Some(rec.worktree.clone()),
            state: RowState::Gone,
            reading: key_of(&keyed).and_then(|k| health.reading(&k)),
            burn_per_hour: None,
            today: None,
            mtd: None,
            over_budget: false,
        });
    }
    out
}

impl RemoteRow {
    /// Whether the figures are a live reading (running, a sample, no error).
    pub fn live(&self) -> bool {
        self.state == RowState::Run
            && self
                .reading
                .as_ref()
                .is_some_and(|r| r.sample.is_some() && r.error.is_none())
    }

    fn sample(&self) -> Option<&remote_health::HealthSample> {
        self.reading.as_ref().and_then(|r| r.sample.as_ref())
    }

    /// Load per core of the newest sample.
    pub fn load_per_core(&self) -> Option<f64> {
        let s = self.sample()?;
        let l = s.load?[0];
        Some(l / f64::from(s.cpus.filter(|c| *c > 0).unwrap_or(1)))
    }

    /// The worst filesystem by severity, then used percent:
    /// `(mount, percent, avail KiB, total KiB)`.
    pub fn worst_disk(&self, t: &Thresholds) -> Option<(String, u64, u64, u64)> {
        let s = self.sample()?;
        let worst = s
            .mounts
            .iter()
            .max_by_key(|m| (t.disk(m.percent(), m.avail_kib, m.total_kib), m.percent()));
        match worst {
            Some(m) => Some((m.mount.clone(), m.percent(), m.avail_kib, m.total_kib)),
            None => Some((
                "/".into(),
                s.disk_percent()?,
                s.disk_avail_kib?,
                s.disk_total_kib?,
            )),
        }
    }

    /// Whether something wants an acknowledgement: an OOM kill, a restart
    /// warning, or a budget breach.
    pub fn flagged(&self) -> bool {
        self.over_budget
            || self.reading.as_ref().is_some_and(|r| {
                r.warning.is_some()
                    || r.sample.as_ref().is_some_and(|s| {
                        !s.oom_kills.is_empty() || s.cgroup_oom_kills.is_some_and(|n| n > 0)
                    })
            })
    }

    /// The row's worst severity (a stale or absent reading is `Ok`: greyed,
    /// not alarming; a provider-reported failure is at least `Warn`).
    pub fn severity(&self, t: &Thresholds, now_ms: i64) -> Severity {
        let mut sev = if self.flagged() || self.state == RowState::Failed {
            Severity::Warn
        } else {
            Severity::Ok
        };
        if !self.live() {
            return sev;
        }
        let Some(s) = self.sample() else {
            return sev;
        };
        if let Some(l) = s.load {
            sev = sev.max(t.load(l[0], s.cpus));
        }
        sev = sev.max(t.mem(s.memory_percent(), s.mem_psi_avg10));
        if let Some((_, pct, avail, total)) = self.worst_disk(t) {
            sev = sev.max(t.disk(pct, avail, total));
        }
        if let Some(left) = self
            .reading
            .as_ref()
            .and_then(|r| r.lifetime_left_at(now_ms))
        {
            sev = sev.max(t.life(left));
        }
        sev
    }
}

/// A sortable column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Name,
    State,
    Load,
    Mem,
    Disk,
    Life,
    Cost,
    /// Worst first.
    Severity,
}

impl SortKey {
    /// The key a column header letter selects (`n s l m d t c v`).
    pub fn from_char(c: char) -> Option<Self> {
        Some(match c {
            'n' => Self::Name,
            's' => Self::State,
            'l' => Self::Load,
            'm' => Self::Mem,
            'd' => Self::Disk,
            't' => Self::Life,
            'c' => Self::Cost,
            'v' => Self::Severity,
            _ => return None,
        })
    }
}

/// Sort in place. Numeric keys put the largest first (hottest, dearest, most
/// time left); rows without the figure go last; ties keep name order.
pub fn sort_rows(rows: &mut [RemoteRow], key: SortKey, t: &Thresholds, now_ms: i64) {
    fn num(v: Option<f64>) -> f64 {
        v.unwrap_or(f64::NEG_INFINITY)
    }
    rows.sort_by(|a, b| {
        let by_name = a.name.cmp(&b.name);
        let ord = match key {
            SortKey::Name => by_name,
            SortKey::State => a.state.rank().cmp(&b.state.rank()),
            SortKey::Load => num(b.load_per_core()).total_cmp(&num(a.load_per_core())),
            SortKey::Mem => {
                let m = |r: &RemoteRow| {
                    num(r
                        .sample()
                        .and_then(|s| s.memory_percent())
                        .map(|p| p as f64))
                };
                m(b).total_cmp(&m(a))
            }
            SortKey::Disk => {
                let d = |r: &RemoteRow| num(r.worst_disk(t).map(|(_, p, _, _)| p as f64));
                d(b).total_cmp(&d(a))
            }
            SortKey::Life => {
                let l = |r: &RemoteRow| {
                    num(r
                        .reading
                        .as_ref()
                        .and_then(|x| x.lifetime_left_at(now_ms))
                        .map(|v| v as f64))
                };
                l(b).total_cmp(&l(a))
            }
            SortKey::Cost => num(b.burn_per_hour).total_cmp(&num(a.burn_per_hour)),
            SortKey::Severity => b.severity(t, now_ms).cmp(&a.severity(t, now_ms)),
        };
        ord.then(by_name)
    });
}

/// Keep rows whose name, provider, worktree or state contains `query`
/// (case-insensitive; empty keeps all).
pub fn filter_rows(rows: Vec<RemoteRow>, query: &str) -> Vec<RemoteRow> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return rows;
    }
    rows.into_iter()
        .filter(|r| {
            [
                r.name.as_str(),
                r.provider.as_str(),
                r.worktree.as_deref().unwrap_or(""),
                r.state.label(),
            ]
            .iter()
            .any(|f| f.to_lowercase().contains(&q))
        })
        .collect()
}

/// Header strip figures.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Summary {
    pub up: usize,
    pub asleep: usize,
    pub warn: usize,
    pub per_hour: f64,
    pub today: f64,
    pub mtd: f64,
}

impl Summary {
    pub fn of(rows: &[RemoteRow], cost: &FleetCost, t: &Thresholds, now_ms: i64) -> Self {
        Self {
            up: rows.iter().filter(|r| r.state == RowState::Run).count(),
            asleep: rows.iter().filter(|r| r.state == RowState::Asleep).count(),
            warn: rows
                .iter()
                .filter(|r| r.severity(t, now_ms) >= Severity::Warn)
                .count(),
            per_hour: cost.total_hourly,
            today: cost.today,
            mtd: cost.mtd,
        }
    }

    /// `3 up · 1 asleep · 2 warn · $0.5000/h · $1.04 today · $12.30 mtd`.
    pub fn line(&self) -> String {
        format!(
            "{} up · {} asleep · {} warn · ${:.4}/h · ${:.2} today · ${:.2} mtd",
            self.up, self.asleep, self.warn, self.per_hour, self.today, self.mtd
        )
    }
}

/// How a cell is coloured; the host maps these onto theme tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Normal,
    Dim,
    Good,
    Warn,
    Crit,
}

impl From<Severity> for Tone {
    fn from(s: Severity) -> Self {
        match s {
            Severity::Ok => Tone::Normal,
            Severity::Warn => Tone::Warn,
            Severity::Crit => Tone::Crit,
        }
    }
}

/// One cell of a rendered row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableCell {
    pub text: String,
    pub tone: Tone,
}

/// One rendered row (header or body), one cell per shown column.
pub type Line = Vec<TableCell>;

/// The columns, in the order they are kept as the width allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Column {
    Name,
    State,
    Cpu,
    Load,
    Mem,
    Disk,
    Net,
    Up,
    Oom,
    Life,
    Rate,
    Today,
    Mtd,
    Age,
    Spark,
}

const COLUMNS: [(Column, &str, usize); 15] = [
    (Column::Name, "name", 22),
    (Column::State, "state", 7),
    (Column::Cpu, "cpu", 8),
    (Column::Load, "load 1/5/15", 17),
    (Column::Mem, "mem", 14),
    (Column::Disk, "disk", 12),
    (Column::Net, "net rx/tx", 13),
    (Column::Up, "up", 6),
    (Column::Oom, "oom", 3),
    (Column::Life, "life", 6),
    (Column::Rate, "$/h", 7),
    (Column::Today, "today", 7),
    (Column::Mtd, "mtd", 8),
    (Column::Age, "age", 5),
    (Column::Spark, "trend", 10),
];

/// The columns that fit `width` (cells joined by two spaces), dropped from
/// the right; the name column always stays.
pub fn columns_for(width: usize) -> Vec<Column> {
    let mut used = 0;
    let mut out = Vec::new();
    for (col, _, w) in COLUMNS {
        let need = w + if out.is_empty() { 0 } else { 2 };
        if !out.is_empty() && used + need > width {
            break;
        }
        used += need;
        out.push(col);
    }
    out
}

fn column_meta(col: Column) -> (&'static str, usize) {
    let (_, title, w) = COLUMNS
        .iter()
        .copied()
        .find(|(c, _, _)| *c == col)
        .unwrap_or(COLUMNS[0]);
    (title, w)
}

/// `███░░░` — `percent` of `width` cells filled.
pub fn bar(percent: u64, width: usize) -> String {
    let filled = ((percent.min(100) as usize * width) + 50) / 100;
    "█".repeat(filled) + &"░".repeat(width - filled)
}

/// A sparkline of the last `width` values (each 0..=1).
pub fn spark(series: &[f32], width: usize) -> String {
    const LEVELS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let tail = &series[series.len().saturating_sub(width)..];
    tail.iter()
        .map(|v| LEVELS[((v.clamp(0.0, 1.0) * 7.0).round() as usize).min(7)])
        .collect()
}

/// `1.5K`, `3.2M`, `12G` per second (decimal).
pub fn rate(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1e9 {
        format!("{:.0}G", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.1}M", b / 1e6)
    } else if b >= 1e3 {
        format!("{:.1}K", b / 1e3)
    } else {
        format!("{bytes}B")
    }
}

fn clip(s: &str, width: usize) -> String {
    if s.chars().count() <= width {
        return s.to_string();
    }
    let keep: String = s.chars().take(width.saturating_sub(1)).collect();
    format!("{keep}…")
}

fn pad(s: &str, width: usize) -> String {
    let s = clip(s, width);
    let n = s.chars().count();
    format!("{s}{}", " ".repeat(width.saturating_sub(n)))
}

fn money(v: Option<f64>, decimals: usize) -> String {
    v.map_or_else(|| "?".into(), |v| format!("{v:.decimals$}"))
}

/// Seconds since the last sample, as `12s` / `3m`.
fn age_text(taken_ms: i64, now_ms: i64) -> String {
    remote_health::short_duration(
        u64::try_from(now_ms.saturating_sub(taken_ms) / 1000).unwrap_or(0),
    )
}

fn cell(text: impl Into<String>, tone: Tone, width: usize) -> TableCell {
    let raw = text.into();
    let text = crate::terminal_text::display_text(&raw);
    TableCell {
        text: pad(&text, width),
        tone,
    }
}

fn body_cell(
    col: Column,
    r: &RemoteRow,
    t: &Thresholds,
    now_ms: i64,
    sev: Severity,
) -> (String, Tone) {
    let live = r.live();
    // Figures of a remote that is not running stay, greyed.
    let tone_for = |s: Severity| if live { Tone::from(s) } else { Tone::Dim };
    let s = r.sample();
    let dash = || ("-".to_string(), Tone::Dim);
    match col {
        Column::Name => {
            let mut name = r.name.clone();
            if r.flagged() {
                name.push_str(" !");
            }
            (
                name,
                if sev >= Severity::Crit {
                    Tone::Crit
                } else if sev == Severity::Warn {
                    Tone::Warn
                } else {
                    Tone::Normal
                },
            )
        }
        Column::State => (
            r.state.label().to_string(),
            match r.state {
                RowState::Run => Tone::Good,
                RowState::Booting => Tone::Warn,
                RowState::Failed => Tone::Crit,
                _ => Tone::Dim,
            },
        ),
        Column::Cpu => match r.load_per_core() {
            Some(l) => {
                let pct = (l * 100.0).clamp(0.0, 100.0) as u64;
                let load_sev = s
                    .and_then(|s| s.load.map(|l| t.load(l[0], s.cpus)))
                    .unwrap_or(Severity::Ok);
                (format!("{} {pct:>3}%", bar(pct, 3)), tone_for(load_sev))
            }
            None => dash(),
        },
        Column::Load => match s.and_then(|s| s.load.map(|l| (l, s.cpus))) {
            Some((l, cpus)) => (
                format!("{:.2} {:.2}/{:.2}", l[0], l[1], l[2]),
                tone_for(t.load(l[0], cpus)),
            ),
            None => dash(),
        },
        Column::Mem => match s.and_then(|s| s.memory_percent().map(|p| (p, s.mem_psi_avg10))) {
            Some((p, psi)) => {
                let psi_txt = psi.map_or(String::new(), |v| format!(" p{v:.0}"));
                (
                    format!("{} {p}%{psi_txt}", bar(p, 4)),
                    tone_for(t.mem(Some(p), psi)),
                )
            }
            None => dash(),
        },
        Column::Disk => match r.worst_disk(t) {
            Some((_, pct, avail, total)) => (
                format!(
                    "{pct}% {}",
                    remote_health::gb(avail.saturating_mul(1024)).replace(" GB", "G")
                ),
                tone_for(t.disk(pct, avail, total)),
            ),
            None => dash(),
        },
        Column::Net => match r.reading.as_ref().and_then(|x| x.net_rate) {
            Some((rx, tx)) => (format!("{}/{}", rate(rx), rate(tx)), tone_for(Severity::Ok)),
            None => dash(),
        },
        Column::Up => match s.and_then(|s| s.uptime_secs) {
            Some(u) => (remote_health::short_duration(u), Tone::Dim),
            None => dash(),
        },
        Column::Oom => {
            let n = s.map_or(0, |s| {
                s.cgroup_oom_kills.unwrap_or(s.oom_kills.len() as u64)
            });
            if n > 0 {
                (n.to_string(), tone_for(Severity::Crit))
            } else {
                ("0".into(), Tone::Dim)
            }
        }
        Column::Life => match r.reading.as_ref().and_then(|x| x.lifetime_left_at(now_ms)) {
            Some(left) => (remote_health::short_duration(left), tone_for(t.life(left))),
            None => dash(),
        },
        Column::Rate => (
            money(r.burn_per_hour, 4),
            if r.over_budget {
                Tone::Warn
            } else {
                Tone::Normal
            },
        ),
        Column::Today => (money(r.today, 2), Tone::Dim),
        Column::Mtd => (money(r.mtd, 2), Tone::Dim),
        Column::Age => match r.reading.as_ref().filter(|x| x.taken_ms > 0) {
            Some(x) => (age_text(x.taken_ms, now_ms), Tone::Dim),
            None => dash(),
        },
        Column::Spark => match r.reading.as_ref().map(HealthReading::cpu_series) {
            Some(series) if !series.is_empty() => (spark(&series, 10), Tone::Dim),
            _ => dash(),
        },
    }
}

/// Lay `rows` out for `width` columns: the header line first, then one line
/// per row. Every line has the same cells (one per kept column).
pub fn render(rows: &[RemoteRow], width: usize, t: &Thresholds, now_ms: i64) -> Vec<Line> {
    let cols = columns_for(width);
    let header: Line = cols
        .iter()
        .map(|c| {
            let (title, w) = column_meta(*c);
            cell(title, Tone::Dim, w)
        })
        .collect();
    let mut out = vec![header];
    for r in rows {
        let sev = r.severity(t, now_ms);
        out.push(
            cols.iter()
                .map(|c| {
                    let (text, tone) = body_cell(*c, r, t, now_ms, sev);
                    cell(text, tone, column_meta(*c).1)
                })
                .collect(),
        );
    }
    out
}

/// Plain-text form of [`render`] (the CLI): cells joined by two spaces,
/// trailing blanks trimmed.
pub fn render_text(rows: &[RemoteRow], width: usize, t: &Thresholds, now_ms: i64) -> String {
    render(rows, width, t, now_ms)
        .iter()
        .map(|line| {
            line.iter()
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>()
                .join("  ")
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_health::{DiskMount, HealthCache, HealthSample};

    const NOW: i64 = 1_000_000;

    fn sample(load1: f64, mem_pct: u64, disk_pct: u64) -> HealthSample {
        HealthSample {
            load: Some([load1, 0.5, 0.25]),
            cpus: Some(2),
            cgroup_mem_max_bytes: Some(100),
            cgroup_mem_current_bytes: Some(mem_pct),
            uptime_secs: Some(7200),
            mounts: vec![DiskMount {
                mount: "/".into(),
                total_kib: 100 * 1024 * 1024,
                used_kib: disk_pct * 1024 * 1024,
                avail_kib: (100 - disk_pct) * 1024 * 1024,
            }],
            ..Default::default()
        }
    }

    fn row(name: &str, state: RowState, s: Option<HealthSample>) -> RemoteRow {
        let reading = s.map(|s| HealthReading {
            sample: Some(s),
            taken_ms: NOW - 30_000,
            ..Default::default()
        });
        RemoteRow {
            key: format!("p/{name}"),
            name: name.into(),
            provider: "sprites".into(),
            worktree: None,
            state,
            reading,
            burn_per_hour: Some(0.5),
            today: Some(1.0),
            mtd: Some(10.0),
            over_budget: false,
        }
    }

    #[test]
    fn threshold_colours_at_the_boundaries() {
        let t = Thresholds::default();
        assert_eq!(t.load(1.5, Some(2)), Severity::Ok); // 0.75 per core
        assert_eq!(t.load(1.6, Some(2)), Severity::Warn); // 0.8
        assert_eq!(t.load(3.0, Some(2)), Severity::Crit); // 1.5
        assert_eq!(t.mem(Some(79), None), Severity::Ok);
        assert_eq!(t.mem(Some(80), None), Severity::Warn);
        assert_eq!(t.mem(Some(92), None), Severity::Crit);
        assert_eq!(t.mem(Some(10), Some(10.0)), Severity::Warn);
        assert_eq!(t.mem(Some(10), Some(40.0)), Severity::Crit);
        let big = 50_000_000;
        assert_eq!(t.disk(79, 20_000_000, big), Severity::Ok);
        assert_eq!(t.disk(85, 20_000_000, big), Severity::Warn);
        assert_eq!(t.disk(90, 20_000_000, big), Severity::Crit);
        assert_eq!(t.disk(10, 1000, big), Severity::Crit, "under 1 GB free");
        let floor = t.disk_free_crit_kib * DISK_FLOOR_MIN_MULTIPLE;
        assert_eq!(t.disk(10, 1000, floor), Severity::Ok, "small: percent only");
        assert_eq!(t.disk(10, 1000, floor + 1), Severity::Crit);
        assert_eq!(t.life(16 * 60), Severity::Ok);
        assert_eq!(t.life(10 * 60), Severity::Warn);
        assert_eq!(t.life(4 * 60), Severity::Crit);
    }

    #[test]
    fn row_severity_is_the_worst_figure_and_stale_rows_stay_grey() {
        let t = Thresholds::default();
        let hot = row("a", RowState::Run, Some(sample(0.1, 95, 10)));
        assert_eq!(hot.severity(&t, NOW), Severity::Crit);
        let asleep = row("b", RowState::Asleep, Some(sample(0.1, 95, 10)));
        assert_eq!(asleep.severity(&t, NOW), Severity::Ok);
        let line = &render(&[asleep], 200, &t, NOW)[1];
        let mem = line.iter().find(|c| c.text.contains("95%")).unwrap();
        assert_eq!(mem.tone, Tone::Dim, "last sample greyed");
        let mut oom = row("c", RowState::Run, Some(sample(0.1, 10, 10)));
        oom.over_budget = true;
        assert_eq!(oom.severity(&t, NOW), Severity::Warn, "budget breach flags");
    }

    #[test]
    fn disk_severity_checks_every_mount_free_space_floor() {
        let t = Thresholds::default();
        let mut sample = sample(0.1, 10, 70);
        sample.mounts.push(DiskMount {
            mount: "/mnt/data".into(),
            total_kib: 10 * 1024 * 1024,
            used_kib: 5 * 1024 * 1024,
            avail_kib: 512 * 1024,
        });
        let row = row("a", RowState::Run, Some(sample));
        assert_eq!(
            row.worst_disk(&t),
            Some(("/mnt/data".into(), 50, 512 * 1024, 10 * 1024 * 1024))
        );
        assert_eq!(row.severity(&t, NOW), Severity::Crit);
    }

    /// THE-3531: a stock cloud image's `/boot/efi` (~100 MB) never has 1 GiB
    /// free; it must not pin the row to critical. It is graded by percent.
    #[test]
    fn small_boot_partition_is_graded_by_percent_not_the_free_floor() {
        let t = Thresholds::default();
        let mut s = sample(0.1, 10, 10);
        s.mounts.push(DiskMount {
            mount: "/boot/efi".into(),
            total_kib: 104_444,
            used_kib: 6_186,
            avail_kib: 98_258,
        });
        let quiet = row("a", RowState::Run, Some(s.clone()));
        assert_eq!(quiet.severity(&t, NOW), Severity::Ok);
        let line = &render(&[quiet], 200, &t, NOW)[1];
        assert_eq!(line[0].tone, Tone::Normal, "name not coloured critical");
        let summary = Summary::of(
            &[row("a", RowState::Run, Some(s.clone()))],
            &FleetCost::default(),
            &t,
            NOW,
        );
        assert_eq!(summary.warn, 0);
        // A nearly full small partition still warns by percent.
        s.mounts[1].used_kib = 100_000;
        s.mounts[1].avail_kib = 4_444;
        let full = row("a", RowState::Run, Some(s));
        assert_eq!(full.severity(&t, NOW), Severity::Crit);
    }

    #[test]
    fn sorting_filtering_and_summary() {
        let t = Thresholds::default();
        let mut rows = vec![
            row("b", RowState::Run, Some(sample(0.2, 10, 10))),
            row("a", RowState::Run, Some(sample(3.0, 10, 10))),
            row("c", RowState::Asleep, None),
        ];
        sort_rows(&mut rows, SortKey::Load, &t, NOW);
        let names: Vec<_> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["a", "b", "c"], "hottest first, no sample last");
        sort_rows(&mut rows, SortKey::Name, &t, NOW);
        assert_eq!(rows[0].name, "a");
        sort_rows(&mut rows, SortKey::Severity, &t, NOW);
        assert_eq!(rows[0].name, "a");
        assert_eq!(filter_rows(rows.clone(), "ASLEEP").len(), 1);
        assert_eq!(filter_rows(rows.clone(), "").len(), 3);
        assert_eq!(filter_rows(rows.clone(), "sprites").len(), 3);
        let s = Summary::of(&rows, &FleetCost::default(), &t, NOW);
        assert_eq!((s.up, s.asleep, s.warn), (2, 1, 1));
        assert!(s.line().starts_with("2 up · 1 asleep · 1 warn"));
    }

    #[test]
    fn columns_drop_from_the_right_and_every_line_has_equal_cells() {
        let t = Thresholds::default();
        let rows = vec![row("a", RowState::Run, Some(sample(0.2, 10, 10)))];
        let wide = columns_for(400);
        assert_eq!(wide.len(), COLUMNS.len());
        let mut last = usize::MAX;
        for w in [400, 160, 120, 80, 50, 30, 5] {
            let cols = columns_for(w);
            assert!(cols.len() <= last, "monotonic at {w}");
            assert_eq!(cols[0], Column::Name);
            last = cols.len();
            let lines = render(&rows, w, &t, NOW);
            assert!(lines.iter().all(|l| l.len() == cols.len()));
            let text = render_text(&rows, w, &t, NOW);
            assert!(text.lines().count() == 2);
        }
        assert_eq!(columns_for(5), vec![Column::Name]);
        let full = render_text(&rows, 400, &t, NOW);
        assert!(full.contains("0.20 0.50/0.25"), "{full}");
        assert!(full.contains("10% 96.6G"), "{full}");
    }

    #[test]
    fn text_renderer_sanitizes_provider_names_before_clipping() {
        let t = Thresholds::default();
        let mut hostile = row("safe\u{1b}[31mname\u{202e}tail", RowState::Run, None);
        hostile.provider = "sprites\u{7}".into();

        let text = render_text(&[hostile], 400, &t, NOW);

        assert!(
            !text
                .lines()
                .flat_map(str::chars)
                .any(crate::terminal_text::is_terminal_sensitive)
        );
        assert!(
            text.contains("safe\u{fffd}[31mname\u{fffd}tail"),
            "{text:?}"
        );
    }

    #[test]

    fn huge_disk_free_figure_from_a_probe_renders_without_overflow() {
        // The mount columns come verbatim from the sandbox's `df`: a value
        // whose bytes overflow u64 must saturate before formatting.
        let t = Thresholds::default();
        let mut s = sample(0.1, 10, 10);
        s.mounts = vec![DiskMount {
            mount: "/".into(),
            total_kib: u64::MAX,
            used_kib: 0,
            avail_kib: u64::MAX / 1024 + 1,
        }];
        let rows = [row("a", RowState::Run, Some(s))];
        let disk = body_cell(Column::Disk, &rows[0], &t, NOW, Severity::Ok).0;
        assert_eq!(
            disk,
            format!("0% {}", remote_health::gb(u64::MAX).replace(" GB", "G"))
        );
    }

    #[test]
    fn rows_join_cost_and_readings_and_list_gone_remotes() {
        use crate::placement::fleet_cost::{FleetRow, RecordedSandbox, RowCost};
        let view = FleetView {
            rows: vec![FleetRow {
                provider: "sprites".into(),
                id: "s1".into(),
                state: Some("running".into()),
                worktree: Some("/wt/a".into()),
                ..Default::default()
            }],
            missing: vec![RecordedSandbox {
                worktree: "/wt/b".into(),
                provider: "sprites".into(),
                env: "e".into(),
                id: "s2".into(),
            }],
            ..Default::default()
        };
        let cost = FleetCost {
            per_row: vec![RowCost {
                provider: "sprites".into(),
                id: "s1".into(),
                rate: None,
                burn_usd_per_hour: Some(0.25),
                accrued_usd: None,
                today_usd: Some(0.5),
                mtd_usd: Some(3.0),
            }],
            ..Default::default()
        };
        let cache = HealthCache::default();
        cache.record("/wt/a", sample(0.1, 10, 10), NOW, None, Some(3600));
        let rows = rows_from_fleet(&view, &cost, &cache, &|r| r.worktree.clone());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].state, RowState::Run);
        assert_eq!(rows[0].burn_per_hour, Some(0.25));
        assert!(rows[0].live());
        assert_eq!(rows[1].state, RowState::Gone);
        assert!(!rows[1].live());
    }

    #[test]
    fn gone_remote_keeps_its_last_health_sample() {
        use crate::placement::fleet_cost::{FleetRow, RecordedSandbox};
        let view = FleetView {
            missing: vec![RecordedSandbox {
                worktree: "/wt/b".into(),
                provider: "sprites".into(),
                env: "e".into(),
                id: "s2".into(),
            }],
            ..Default::default()
        };
        let cache = HealthCache::default();
        cache.record("/wt/b", sample(0.1, 10, 10), NOW, None, Some(3600));
        let key_of = |r: &FleetRow| r.worktree.clone();
        let rows = rows_from_fleet(&view, &FleetCost::default(), &cache, &key_of);
        assert_eq!(rows[0].state, RowState::Gone);
        assert!(rows[0].reading.is_some(), "a gone remote keeps its last sample");
        assert!(!rows[0].live());
    }

    #[test]
    fn cgroup_oom_counter_flags_a_row_without_kernel_log_lines() {
        let t = Thresholds::default();
        let s = HealthSample { cgroup_oom_kills: Some(1), ..Default::default() };
        let r = row("a", RowState::Run, Some(s));
        assert!(r.flagged());
        assert_eq!(r.severity(&t, NOW), Severity::Warn);
    }

    #[test]
    fn state_words_and_helpers() {
        assert_eq!(RowState::from_provider(Some("started")), RowState::Run);
        assert_eq!(RowState::from_provider(Some("warm")), RowState::Asleep);
        assert_eq!(RowState::from_provider(Some("creating")), RowState::Booting);
        assert_eq!(RowState::from_provider(None), RowState::Unknown);
        assert_eq!(bar(50, 4), "██░░");
        assert_eq!(spark(&[0.0, 1.0], 5), "▁█");
        assert_eq!(rate(1500), "1.5K");
        assert_eq!(rate(12), "12B");
    }

    /// THE-3531: provider failure words (Daytona `error`, Vercel
    /// `build_failed`) and unrecognised words must not read as running.
    #[test]
    fn failed_and_unrecognised_states_are_not_running() {
        let t = Thresholds::default();
        for word in ["running", "Started", "active"] {
            assert_eq!(RowState::from_provider(Some(word)), RowState::Run, "{word}");
        }
        for word in ["stopped", "starting"] {
            let state = RowState::from_provider(Some(word));
            assert_ne!(state, RowState::Run, "{word}");
            assert_ne!(state, RowState::Unknown, "{word}");
        }
        for word in ["ready", "up", "live"] {
            assert_eq!(
                RowState::from_provider(Some(word)),
                RowState::Unknown,
                "{word} is not an established inventory state"
            );
        }
        for word in ["error", "failed", "build_failed", "ERROR"] {
            let state = RowState::from_provider(Some(word));
            assert_ne!(state, RowState::Run, "{word}");
            assert_eq!(state.label(), "failed", "{word}");
        }
        let odd = RowState::from_provider(Some("resizing"));
        assert_ne!(odd, RowState::Run);
        assert_eq!(odd.label(), "?");
        let failed = row(
            "a",
            RowState::from_provider(Some("build_failed")),
            Some(sample(0.1, 10, 10)),
        );
        assert!(!failed.live());
        let summary = Summary::of(
            std::slice::from_ref(&failed),
            &FleetCost::default(),
            &t,
            NOW,
        );
        assert_eq!((summary.up, summary.warn), (0, 1));
        let line = &render(&[failed], 200, &t, NOW)[1];
        assert_eq!(line[1].text.trim(), "failed");
        assert_eq!(line[1].tone, Tone::Crit);
    }
}
