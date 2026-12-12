//! `thegn fleet remotes`: the Remotes overview as a text table (THE-2726).
//!
//! One read of the fleet listing and its cost (the same read `fleet list`
//! makes), joined to the newest stored health sample of each sandbox from the
//! state DB. Nothing here probes a sandbox: a remote that is not running keeps
//! its last sample, greyed by the table's own rules, and a sandbox the sampler
//! has never read shows dashes.

use std::collections::HashMap;

use anyhow::{Result, bail};
use thegn_core::config::Config;
use thegn_core::outln;
use thegn_core::remote_health::{self, HealthReading, HealthSource};
use thegn_core::remote_table::{self, SortKey, Thresholds};

/// Arguments of `fleet remotes`.
#[derive(clap::Args, Clone)]
pub struct RemotesArgs {
    /// Sort column: n(ame) s(tate) l(oad) m(em) d(isk) t(ime left) c(ost)
    /// v(worst first, the default).
    #[arg(long, default_value = "v")]
    sort: String,
    /// Keep rows whose name, provider, worktree or state contains this text.
    #[arg(long)]
    filter: Option<String>,
    /// Table width in columns (default: `$COLUMNS`, else 120).
    #[arg(long)]
    width: Option<usize>,
}

/// Stored readings, keyed like the sampler's DB rows.
struct StoredReadings(HashMap<String, HealthReading>);

impl HealthSource for StoredReadings {
    fn reading(&self, key: &str) -> Option<HealthReading> {
        self.0.get(key).cloned()
    }
}

fn stored_readings(rows: &[thegn_core::placement::fleet_cost::FleetRow]) -> StoredReadings {
    let mut map = HashMap::new();
    let db = match thegn_core::db::Db::open_read_only_current() {
        Ok(Some(db)) => db,
        Ok(None) => return StoredReadings(map),
        Err(error) => {
            tracing::debug!(target: "thegn::fleet", %error, "remote health database unavailable");
            return StoredReadings(map);
        }
    };
    for row in rows {
        let key = remote_health::sandbox_key(&row.env, &row.id);
        let stored = match db.remote_health(&key) {
            Ok(Some(stored)) => stored,
            Ok(None) => continue,
            Err(error) => {
                tracing::debug!(target: "thegn::fleet", %error, sandbox = %key, "stored remote health unavailable");
                continue;
            }
        };
        let mut history: Vec<_> = stored.prev_sample.into_iter().collect();
        history.extend(stored.sample.clone());
        map.insert(
            key,
            HealthReading {
                sample: stored.sample,
                history,
                taken_ms: stored.sampled_at_ms,
                ..HealthReading::default()
            },
        );
    }
    StoredReadings(map)
}

pub(crate) fn run(cfg: &Config, args: RemotesArgs) -> Result<()> {
    let key = match args.sort.chars().next().and_then(SortKey::from_char) {
        Some(key) if args.sort.chars().count() == 1 => key,
        _ => bail!(
            "unknown --sort `{}` (use one of n s l m d t c v)",
            args.sort
        ),
    };
    let width = args
        .width
        .or_else(|| std::env::var("COLUMNS").ok()?.parse().ok())
        .unwrap_or(120);
    let view = crate::fleet_read::gather(cfg, None)?;
    let now_ms = thegn_core::util::now_ms();
    let cost = crate::fleet_read::priced(cfg, &view, now_ms);
    let readings = stored_readings(&view.rows);
    let thresholds = Thresholds::default();
    let rows = remote_table::rows_from_fleet(&view, &cost, &readings, &|r| {
        Some(remote_health::sandbox_key(&r.env, &r.id))
    });
    let mut rows = remote_table::filter_rows(rows, args.filter.as_deref().unwrap_or(""));
    remote_table::sort_rows(&mut rows, key, &thresholds, now_ms);
    outln!(
        "{}",
        remote_table::Summary::of(&rows, &cost, &thresholds, now_ms).line()
    );
    if rows.is_empty() {
        outln!("No remotes match.");
    } else {
        outln!(
            "{}",
            remote_table::render_text(&rows, width, &thresholds, now_ms)
        );
    }
    Ok(())
}
