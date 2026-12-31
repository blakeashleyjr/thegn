//! `thegn host <action>` — inspect and drive `[host.<name>]` machines: the
//! once-per-host provisioning lifecycle behind fast remote OCI sandboxes.
//! Headless counterpart of the System ▸ Hosts panel; a provision started here
//! and one started in the TUI arbitrate via the DB heartbeat (the second
//! attaches instead of double-driving).

use anyhow::{Context, Result};
use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::host_machine::HostState;
use thegn_core::store::HostStore;
use thegn_core::{msg, outln};

use crate::agent::{ProvisionState, ProvisionStepView};
use crate::host_flow::{ConsentPolicy, HostOutcome, ensure_host_ready, failure_reason};

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// Add a host without editing config: `thegn host add user@box[:port]`
    /// or `thegn host add dumbpipe:<ticket> --user me`. Persists to the
    /// state DB (declarative `[host.<name>]` config shadows it) and becomes a
    /// selectable env immediately.
    Add {
        /// `user@host[:port]` (ssh) or `dumbpipe:<ticket>` (iroh).
        target: String,
        /// Host name (default: slug of the hostname).
        #[arg(long)]
        name: Option<String>,
        /// SSH user for an iroh (dumbpipe) target.
        #[arg(long)]
        user: Option<String>,
        /// SSH port (overrides a port embedded in the target).
        #[arg(long)]
        port: Option<u16>,
        /// SSH jump host (`ssh -J`).
        #[arg(long)]
        jump_host: Option<String>,
        /// SSH pane transport: `ssh` or `mosh` (default: `mosh`; always `ssh`
        /// with a jump host).
        #[arg(long)]
        transport: Option<String>,
        /// Runtime-install consent for this host: never | ask | auto.
        #[arg(long, default_value = "ask")]
        install: String,
        /// Base-image override (`name[:tag][@sha256:…]`).
        #[arg(long)]
        image: Option<String>,
        /// Take over an alias holding recorded state from a host no longer defined (clears that state).
        /// Refused while the host has live placement tenants.
        #[arg(long)]
        replace: bool,
    },
    /// Remove a DB-added host definition (config-defined hosts are read-only
    /// here) plus its recorded state + inventory. With live placement tenants
    /// this DRAINS instead (see `drain`); `--force` releases them first.
    Rm {
        name: String,
        /// Release live placement tenants and remove anyway.
        #[arg(long)]
        force: bool,
    },
    /// Park the host out of every placement lane (existing sandboxes run to
    /// completion; `rm` finalizes once the last tenant releases).
    Drain { name: String },
    /// List `[host.*]` hosts with reach, state, runtime, probe age, and since
    /// when an SSH host has been unreachable.
    List {
        /// Emit one JSON array instead of the human table.
        #[arg(long)]
        json: bool,
    },
    /// Full status for one host: state, reachability, runtime, inventory,
    /// recent events.
    Status {
        name: String,
        /// Emit one JSON object instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Drive the host to Ready (resumes a failed/partial provision).
    Provision {
        name: String,
        /// Pre-grant runtime-install consent (needed headlessly; on a TTY you
        /// are prompted instead).
        #[arg(long)]
        yes: bool,
    },
    /// Re-probe reach + runtime now (refreshes the probe TTL).
    Probe { name: String },
    /// Forget the host's recorded state + inventory (the on-host image/volumes
    /// are labelled `thegn.managed` and can be pruned there).
    RmCache {
        name: String,
        #[arg(long)]
        force: bool,
    },
    /// Discover remote-host candidates from your tailnet (`tailscale status`),
    /// credential-free. No credential is ever read or stored — Tailscale SSH /
    /// the target's sshd + the tailnet ACLs authorize at connect time. Promote
    /// one to a saved `[host.<name>]` with `--promote <name-or-fqdn>`.
    Discover {
        /// Emit one JSON array instead of the human table.
        #[arg(long)]
        json: bool,
        /// Include offline peers (default: online only, per config).
        #[arg(long)]
        all: bool,
        /// Promote a discovered candidate (its MagicDNS FQDN or short name) to
        /// a saved host. Explicit, credential-free; writes the state DB only.
        #[arg(long, value_name = "NAME|FQDN")]
        promote: Option<String>,
        /// Name for the promoted host (default: a slug of the node name).
        #[arg(long)]
        name: Option<String>,
        /// Runtime-install consent for the promoted host: never | ask | auto.
        #[arg(long, default_value = "ask")]
        install: String,
    },
}

/// Exit codes: 0 ready/ok, 1 fatal, 2 retryable — scripts can retry on 2.
pub fn run(cfg: &Config, action: Action) -> Result<()> {
    match action {
        Action::Add {
            target,
            name,
            user,
            port,
            jump_host,
            transport,
            install,
            image,
            replace,
        } => add(
            cfg,
            &target,
            AddOptions {
                name,
                user,
                port,
                jump_host,
                transport,
                install,
                image,
                replace,
            },
        ),
        Action::Rm { name, force } => rm(cfg, &name, force),
        Action::Drain { name } => drain(cfg, &name),
        Action::List { json } => list(cfg, json),
        Action::Status { name, json } => status(cfg, &name, json),
        Action::Provision { name, yes } => provision(cfg, &name, yes),
        Action::Probe { name } => {
            // A probe is a provision drive whose fast path is disarmed by
            // clearing last_probe first (cheap: Ready hosts re-verify only).
            let binding = binding_for(cfg, &name)?;
            let db = Db::open()?;
            let _ = db.host_touch_probe(&binding.id, 0); // best-effort: probe reset is advisory; provision below reports the real failure
            provision(cfg, &name, false)
        }
        Action::RmCache { name, force } => rm_cache(cfg, &name, force),
        Action::Discover {
            json,
            all,
            promote,
            name,
            install,
        } => discover(
            cfg,
            json,
            all,
            promote.as_deref(),
            name.as_deref(),
            &install,
        ),
    }
}

fn binding_for(cfg: &Config, name: &str) -> Result<thegn_core::host_config::HostBinding> {
    cfg.host_binding(name).ok_or_else(|| {
        anyhow::anyhow!("no usable [host.{name}] in the global config (see `thegn config path`)")
    })
}

fn age(now: i64, t: Option<i64>) -> String {
    match t {
        None => "never".into(),
        Some(t) => thegn_core::util::age_ago_secs(now.saturating_sub(t), 0),
    }
}

fn state_label(state: &HostState) -> String {
    match state {
        HostState::Ready => "ready".into(),
        HostState::Failed(f) => format!("failed ({})", f.step.as_str()),
        other => other.durable_tag().unwrap_or("provisioning").to_string(),
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| thegn_core::time_policy::saturating_i64(u128::from(d.as_secs())))
        .unwrap_or(0)
}

struct AddOptions {
    name: Option<String>,
    user: Option<String>,
    port: Option<u16>,
    jump_host: Option<String>,
    transport: Option<String>,
    install: String,
    image: Option<String>,
    replace: bool,
}

fn add(cfg: &Config, target: &str, options: AddOptions) -> Result<()> {
    use thegn_core::host_config::{InstallConsent, parse_host_target, validate_host_alias};
    let (derived, mut hc) =
        parse_host_target(target, options.user.as_deref()).map_err(|e| anyhow::anyhow!(e))?;
    apply_ssh_options(
        &mut hc,
        options.port,
        options.jump_host.as_deref(),
        options.transport.as_deref(),
    )?;
    if let Some(name) = options.name.as_deref() {
        validate_host_alias(name).map_err(anyhow::Error::msg)?;
    }
    let db = Db::open()?;
    let db_defs = db.host_defs()?;
    let name = resolve_add_name(
        options.name.as_deref(),
        &derived,
        &hc,
        options.replace,
        &db_defs,
        &|candidate| {
            cfg.host.contains_key(candidate)
                && !db_defs.iter().any(|(stored, _)| stored == candidate)
        },
    )?;
    if cfg.host.contains_key(&name) && !db_defs.iter().any(|(stored, _)| stored == &name) {
        anyhow::bail!(
            "[host.{name}] is defined in config.toml — edit it there (config shadows DB hosts)"
        );
    }
    hc.install_runtime =
        InstallConsent::from_str_validated(&options.install).map_err(|e| anyhow::anyhow!(e))?;
    if let Some(img) = options.image {
        hc.image = img.to_string();
    }
    if options.replace {
        use thegn_core::store::PlacementStore;
        // This short guard can race with a placement admitted before the
        // replace transaction starts; the transaction still clears atomically.
        let tenants = db.tenants_of(&thegn_core::host::HostId::named(&name))?;
        if !tenants.is_empty() {
            anyhow::bail!(
                "cannot replace host {name}: it has {} live placement tenant(s)",
                tenants.len()
            );
        }
        if db.put_host_def_replacing(&name, &hc, now())? {
            outln!(
                "host {name} replaced ({}) — it is now a selectable env; provision with \
                 `thegn host provision {name}` or just open a worktree on it",
                hc.reach.as_str()
            );
        } else {
            outln!(
                "host {name} added ({}) — it is now a selectable env; provision with \
                 `thegn host provision {name}` or just open a worktree on it",
                hc.reach.as_str()
            );
        }
    } else {
        db.put_host_def(&name, &hc, now())?;
        outln!(
            "host {name} added ({}) — it is now a selectable env; provision with \
             `thegn host provision {name}` or just open a worktree on it",
            hc.reach.as_str()
        );
    }
    Ok(())
}

fn apply_ssh_options(
    config: &mut thegn_core::host_config::HostConfig,
    port: Option<u16>,
    jump_host: Option<&str>,
    transport: Option<&str>,
) -> Result<()> {
    if port.is_some() || jump_host.is_some() || transport.is_some() {
        anyhow::ensure!(
            config.reach == thegn_core::host_config::HostReach::Ssh,
            "--port, --jump-host, and --transport apply only to SSH targets"
        );
    }
    if let Some(port) = port {
        config.ssh.port = port;
    }
    if let Some(jump_host) = jump_host {
        config.ssh.jump_host = jump_host.trim().to_string();
    }
    if let Some(transport) = transport {
        config.ssh.transport = thegn_core::config::RemoteTransport::from_str_validated(transport)
            .map_err(|error| anyhow::anyhow!("--transport: {error}"))?;
    }
    Ok(())
}

fn resolve_add_name(
    explicit: Option<&str>,
    derived: &str,
    hc: &thegn_core::host_config::HostConfig,
    replace: bool,
    db_defs: &[(String, thegn_core::host_config::HostConfig)],
    config_only: &dyn Fn(&str) -> bool,
) -> Result<String> {
    use thegn_core::host_config::{default_host_alias, validate_host_alias};

    if let Some(name) = explicit {
        validate_host_alias(name).map_err(anyhow::Error::msg)?;
        return Ok(name.to_string());
    }
    if replace {
        validate_host_alias(derived).map_err(anyhow::Error::msg)?;
        return Ok(derived.to_string());
    }
    default_host_alias(derived, hc, db_defs, config_only).map_err(anyhow::Error::msg)
}

/// Whether `name` came from the DB (merge inserts it into cfg.host, so the
/// config map alone can't distinguish; ask the DB).
fn is_db_host(db: &Db, name: &str) -> Result<bool> {
    Ok(db
        .host_defs()
        .context("could not read the saved host definitions")?
        .iter()
        .any(|(n, _)| n == name))
}

fn rm(cfg: &Config, name: &str, force: bool) -> Result<()> {
    let db = Db::open()?;
    if !is_db_host(&db, name)? {
        if cfg.host.contains_key(name) {
            anyhow::bail!("[host.{name}] is config-defined — remove it from config.toml");
        }
        anyhow::bail!("no DB-added host named {name}");
    }
    let id = thegn_core::host::HostId::named(name);
    // Live placement tenants: never kill someone's running sandboxes on a
    // machine thegn is a guest on — drain (park out of every lane) and
    // finalize once they release. `--force` releases the ledger rows first
    // (the sandboxes themselves are the owner's to stop).
    let tenants = {
        use thegn_core::store::PlacementStore;
        db.tenants_of(&id).map(|rows| {
            rows.into_iter()
                .map(|tenant| tenant.sandbox)
                .collect::<Vec<String>>()
        })
    };
    match rm_decision(name, tenants, force)? {
        RmDecision::Drain(names) => {
            drain(cfg, name)?;
            outln!(
                "host {name} still has {} live placement tenant(s): {}",
                names.len(),
                names.join(", ")
            );
            outln!("draining instead — re-run `thegn host rm {name}` once they release,");
            outln!("or `--force` to release the ledger rows now (sandboxes keep running).");
            return Ok(());
        }
        RmDecision::ReleaseThenDelete(names) => {
            for name in &names {
                let _ = crate::autoscale::release_tenancy(&db, name, now()); // best-effort cache write
            }
        }
        RmDecision::Delete => {}
    }
    {
        use thegn_core::store::PlacementStore;
        let _ = db.capacity_delete(&id); // best-effort: cache write: the capacity row is bookkeeping; the host_delete below reports the real failure
    }
    db.host_delete(&id)?;
    outln!("host {name} removed (definition + recorded state + inventory)");
    outln!(
        "on-host images/volumes are labelled thegn.managed — reclaim them with `thegn sandbox prune --host {name}` (while the host is still reachable)"
    );
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum RmDecision {
    Drain(Vec<String>),
    ReleaseThenDelete(Vec<String>),
    Delete,
}

fn rm_decision(name: &str, tenants: Result<Vec<String>>, force: bool) -> Result<RmDecision> {
    let tenants = tenants.map_err(|error| {
        anyhow::anyhow!(
            "could not read host {name}'s placement tenants ({error:#}); nothing was removed"
        )
    })?;
    Ok(match (tenants.is_empty(), force) {
        (true, _) => RmDecision::Delete,
        (false, false) => RmDecision::Drain(tenants),
        (false, true) => RmDecision::ReleaseThenDelete(tenants),
    })
}

/// Park a host out of every placement lane (durable `draining` state):
/// existing sandboxes run to completion, nothing new lands, provisioning
/// refuses it. Works for config- and DB-defined hosts alike.
fn drain(cfg: &Config, name: &str) -> Result<()> {
    let binding = binding_for(cfg, name)?;
    let db = Db::open()?;
    db.host_checkpoint(
        &binding.id,
        name,
        binding.reach.kind(),
        &thegn_core::host_machine::HostState::Draining,
        None,
        now(),
    )?;
    outln!("host {name} is draining: no new placements; existing sandboxes run out");
    Ok(())
}

fn list(cfg: &Config, json: bool) -> Result<()> {
    let db = Db::open()?;
    let defs = db.host_defs()?;
    let mut cfg = cfg.clone();
    thegn_core::host_config::merge_host_defs(&mut cfg, &defs);
    if cfg.host.is_empty() {
        if json {
            return super::emit_json(&Vec::<()>::new());
        }
        outln!("no [host.*] hosts defined");
        return Ok(());
    }
    let rows = host_rows(&db, &cfg, now())?;
    if json {
        return super::emit_json(&rows);
    }
    for row in &rows {
        outln!("{}", row.line());
    }
    Ok(())
}

/// One `[host.*]` host in `host list`; serialized as is for `--json`.
#[derive(serde::Serialize)]
struct HostRow {
    name: String,
    reach: &'static str,
    state: String,
    runtime: String,
    probed: String,
    #[serde(flatten)]
    health: HostHealth,
}

impl HostRow {
    fn line(&self) -> String {
        let mut line = format!(
            "{:<20} {:<6} {:<22} {:<16} probed {}",
            self.name, self.reach, self.state, self.runtime, self.probed
        );
        if let Some(down) = self.health.unreachable() {
            line.push_str(" · ");
            line.push_str(&down);
        }
        line
    }
}

fn host_rows(db: &Db, cfg: &Config, t: i64) -> Result<Vec<HostRow>> {
    let mut rows = Vec::new();
    for (name, hc) in &cfg.host {
        let binding = cfg.host_binding(name);
        let (row, health) = match &binding {
            Some(b) => (
                recorded_state(name, db.host_get(&b.id))?,
                HostHealth::load(db, name, b)?,
            ),
            None => (None, HostHealth::default()),
        };
        let (state, runtime, probed) = match &row {
            Some(r) => (
                state_label(&r.state),
                r.caps
                    .as_ref()
                    .and_then(|c| c.runtime.as_ref())
                    .map(|rt| format!("{} {}", rt.kind.as_str(), rt.version))
                    .unwrap_or_else(|| "-".into()),
                age(t, r.last_probe),
            ),
            None => ("unprovisioned".into(), "-".into(), "never".into()),
        };
        rows.push(HostRow {
            name: name.clone(),
            reach: hc.reach.as_str(),
            state,
            runtime,
            probed,
            health,
        });
    }
    Ok(rows)
}

/// What the background sampler last learned about an SSH host's reachability.
/// All `None` for a host it does not probe: another reach, or one no
/// `placement = "ssh"` env uses.
#[derive(Debug, Default, PartialEq, serde::Serialize)]
struct HostHealth {
    /// Set after two failed probes in a row (unix ms).
    unreachable_since_ms: Option<i64>,
    last_seen_ms: Option<i64>,
    first_failure_ms: Option<i64>,
    last_failure_ms: Option<i64>,
    last_error: Option<String>,
}

impl HostHealth {
    fn load(db: &Db, name: &str, binding: &thegn_core::host_config::HostBinding) -> Result<Self> {
        let thegn_core::host::Reach::Ssh(ssh) = &binding.reach else {
            return Ok(Self::default());
        };
        let key = crate::remote_health_sampler::ssh_host_key(ssh);
        let host = recorded_state(name, db.host_liveness(&key))?;
        Ok(Self {
            unreachable_since_ms: host.unreachable_since_ms(),
            last_seen_ms: host.last_seen_ms,
            first_failure_ms: host.first_failure_ms,
            last_failure_ms: host.last_failure_ms,
            last_error: host.last_error,
        })
    }

    fn last_seen(&self) -> String {
        format!(
            "last seen {}",
            self.last_seen_ms.map_or_else(|| "never".into(), clock)
        )
    }

    /// `unreachable since <time>, last seen <time>`. Never "asleep" or "down":
    /// they cannot be told apart from here.
    fn unreachable(&self) -> Option<String> {
        let since = clock(self.unreachable_since_ms?);
        Some(format!("unreachable since {since}, {}", self.last_seen()))
    }

    /// The `host status` lines; none for a host never sampled.
    fn status_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if *self == Self::default() {
            return lines;
        }
        let summary = self.unreachable().unwrap_or_else(|| self.last_seen());
        lines.push(format!("health    {summary}"));
        if let Some(error) = &self.last_error {
            let at = self
                .first_failure_ms
                .map(|at| format!(" (first failure {})", clock(at)))
                .unwrap_or_default();
            lines.push(format!("          last error: {error}{at}"));
        }
        lines
    }
}

/// A local wall-clock time.
fn clock(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map_or_else(
        || "unknown".into(),
        |at| {
            at.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        },
    )
}

/// A host's recorded state for `host list`. A failed read (a locked or corrupt
/// state DB) is an error, never "unprovisioned": rendering it as a fresh host
/// would hide the failure and exit 0, while `host status` already propagates it.
fn recorded_state<T>(name: &str, got: Result<T>) -> Result<T> {
    got.with_context(|| format!("could not read host {name}'s recorded state"))
}

fn status(cfg: &Config, name: &str, json: bool) -> Result<()> {
    let binding = binding_for(cfg, name)?;
    let db = Db::open()?;
    if json {
        return super::emit_json(&status_json(&db, name, &binding)?);
    }
    for line in status_lines(&db, name, &binding, now())? {
        outln!("{line}");
    }
    Ok(())
}

/// `host status --json`: one object; times are unix seconds except `*_ms`.
fn status_json(
    db: &Db,
    name: &str,
    binding: &thegn_core::host_config::HostBinding,
) -> Result<serde_json::Value> {
    let row = db.host_get(&binding.id)?;
    let caps = row.as_ref().and_then(|r| r.caps.as_ref());
    let mut out = serde_json::json!({
        "name": name,
        "id": binding.id.to_string(),
        "reach": binding.reach.kind(),
        "image": binding.image.to_string(),
        "state": row.as_ref().map_or_else(|| "unprovisioned".into(), |r| state_label(&r.state)),
        "error": row.as_ref().and_then(|r| match &r.state {
            HostState::Failed(f) => Some(failure_reason(f)),
            _ => None,
        }),
        "runtime": caps
            .and_then(|c| c.runtime.as_ref())
            .map(|r| format!("{} {}", r.kind.as_str(), r.version)),
        "last_probe": row.as_ref().and_then(|r| r.last_probe),
        "install_consent": row.as_ref().and_then(|r| r.install_consent),
        "inventory": db.host_inventory(&binding.id)?.iter().map(|e| serde_json::json!({
            "kind": e.key.kind.as_str(),
            "digest": e.key.digest.short(),
            "arch": e.key.arch.to_string(),
            "ref": e.ref_name,
            "verified_at": e.verified_at.or(Some(e.present_at)),
        })).collect::<Vec<_>>(),
        "events": db.host_events_recent(&binding.id, 8)?.into_iter().map(|(at, step, detail)| {
            serde_json::json!({ "at": at, "step": step, "detail": detail })
        }).collect::<Vec<_>>(),
    });
    if let (Some(out), serde_json::Value::Object(health)) = (
        out.as_object_mut(),
        serde_json::to_value(HostHealth::load(db, name, binding)?)?,
    ) {
        out.extend(health);
    }
    Ok(out)
}

fn status_lines(
    db: &Db,
    name: &str,
    binding: &thegn_core::host_config::HostBinding,
    t: i64,
) -> Result<Vec<String>> {
    let mut out = vec![
        format!("host      {name} ({})", binding.id),
        format!("reach     {}", binding.reach.kind()),
        format!("image     {}", binding.image),
    ];
    out.extend(HostHealth::load(db, name, binding)?.status_lines());
    match db.host_get(&binding.id)? {
        None => out.push("state     unprovisioned".into()),
        Some(row) => {
            out.push(format!("state     {}", state_label(&row.state)));
            if let HostState::Failed(f) = &row.state {
                out.push(format!("error     {}", failure_reason(f)));
            }
            if let Some(caps) = &row.caps {
                out.push(format!(
                    "probed    {} · {} {} · egress {:?}{}",
                    age(t, row.last_probe),
                    caps.os,
                    caps.arch,
                    caps.egress,
                    caps.runtime
                        .as_ref()
                        .map(|r| format!(" · {} {}", r.kind.as_str(), r.version))
                        .unwrap_or_default(),
                ));
            }
            if let Some(c) = row.install_consent {
                out.push(format!(
                    "consent   {}",
                    if c { "granted" } else { "declined" }
                ));
            }
            let inv = db.host_inventory(&binding.id)?;
            for e in &inv {
                out.push(format!(
                    "inventory {} {} {} ({}) verified {}",
                    e.key.kind.as_str(),
                    e.key.digest.short(),
                    e.key.arch,
                    e.ref_name,
                    age(t, e.verified_at.or(Some(e.present_at))),
                ));
            }
            for (at, step, detail) in db.host_events_recent(&binding.id, 8)? {
                out.push(format!("event     [{}] {step}: {detail}", age(t, Some(at))));
            }
        }
    }
    Ok(out)
}

// Interactive prompt + in-place progress line: a real TTY interaction, the
// sanctioned #[expect] case for the stderr macros.
#[expect(clippy::disallowed_macros)]
fn provision(cfg: &Config, name: &str, mut yes: bool) -> Result<()> {
    let binding = binding_for(cfg, name)?;
    // A TTY may answer the consent question up front; headless needs --yes.
    if !yes
        && binding.consent == thegn_core::host_config::InstallConsent::Ask
        && std::io::IsTerminal::is_terminal(&std::io::stdin())
    {
        // Only ask when a runtime install could actually happen: cheap check
        // is not possible pre-probe, so ask conditionally and lazily would
        // park; instead pre-ask only if the host has never probed a runtime.
        let db = Db::open()?;
        let has_runtime = db
            .host_get(&binding.id)?
            .and_then(|r| r.caps)
            .and_then(|c| c.runtime)
            .is_some();
        if !has_runtime {
            eprint!("If {name} has no container runtime, install podman on it? [y/N] ");
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line); // best-effort: a failed/EOF read answers no (the default)
            yes = matches!(line.trim(), "y" | "Y" | "yes");
        }
    }
    let is_tty = std::io::IsTerminal::is_terminal(&std::io::stderr());
    let mut render = move |views: &[ProvisionStepView]| {
        if !is_tty {
            return;
        }
        let line = views
            .iter()
            .map(|v| {
                let glyph = match v.state {
                    ProvisionState::Pending => "·",
                    ProvisionState::Active => "…",
                    ProvisionState::Done => "✓",
                    ProvisionState::Failed => "✗",
                };
                match &v.detail {
                    Some(d) if v.state == ProvisionState::Active => {
                        format!("{glyph} {} ({d})", v.label)
                    }
                    _ => format!("{glyph} {}", v.label),
                }
            })
            .collect::<Vec<_>>()
            .join("  ");
        eprint!("\r\x1b[2K{line}");
    };
    let result = ensure_host_ready(
        &binding,
        ConsentPolicy::Headless { assume_yes: yes },
        &mut render,
        None,
        &mut |reach| thegn_svc::host::runner_for(reach),
    );
    if is_tty {
        eprintln!();
    }
    match result {
        Ok(HostOutcome::Ready(spec)) => {
            outln!("{name}: ready — image {}", spec.image);
            Ok(())
        }
        Ok(HostOutcome::NotHostBacked) | Ok(HostOutcome::Deferred) => {
            // Unreachable from the CLI entry (binding is explicit, policy is
            // headless); keep an honest message anyway.
            outln!("{name}: nothing to do");
            Ok(())
        }
        Err(f) => {
            msg::error(&format!("{name}: {}", failure_reason(&f)));
            std::process::exit(if f.retryable {
                super::EXIT_RETRYABLE
            } else {
                super::EXIT_ERROR
            });
        }
    }
}

fn rm_cache(cfg: &Config, name: &str, force: bool) -> Result<()> {
    let binding = binding_for(cfg, name)?;
    if !force {
        anyhow::bail!(
            "this forgets {name}'s recorded provisioning state and inventory; \
             rerun with --force (on-host artifacts keep their thegn.managed labels)"
        );
    }
    let db = Db::open()?;
    // Keep a `thegn host add` definition: rm-cache forgets state, not the host.
    db.host_forget_state(&binding.id, now())?;
    outln!("{name}: state + inventory forgotten; next use re-provisions");
    outln!(
        "on-host thegn.managed images/volumes remain \u{2014} reclaim them with `thegn sandbox prune --host {name}`"
    );
    Ok(())
}

/// `thegn host discover` — enumerate tailnet peers as remote-host candidates
/// (credential-free) and optionally promote one to a saved `[host.<name>]`.
///
/// This is the catalog `host.discover` (read) verb: it lists. `--promote` is an
/// explicit local write (like `thegn host add`) sharing the subcommand.
fn discover(
    cfg: &Config,
    json: bool,
    all: bool,
    promote: Option<&str>,
    name: Option<&str>,
    install: &str,
) -> Result<()> {
    use thegn_core::seam::{ErrorClass, Kind};
    use thegn_svc::host_discovery::build;

    if cfg.host_discovery.kind.is_reserved() {
        anyhow::bail!(
            "[host_discovery] kind = {:?} is reserved (not implemented in this build)",
            cfg.host_discovery.kind.as_str()
        );
    }
    if !cfg.host_discovery.tailnet.enabled {
        anyhow::bail!("host discovery is disabled ([host_discovery.tailnet] enabled = false)");
    }
    // `--all` overrides the online-only default for this one invocation.
    let mut hd = cfg.host_discovery.clone();
    if all {
        hd.tailnet.online_only = false;
    }
    let Some(provider) = build(&hd) else {
        anyhow::bail!("[host_discovery] kind is reserved (not implemented in this build)");
    };
    // On-demand + off-thread: the seam runs the subprocess on the blocking pool.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let candidates = match rt.block_on(provider.discover()) {
        Ok(c) => c,
        Err(e) => {
            msg::error(&format!("host discover: {}", e.message()));
            // Transient (tailscaled unreachable) is retryable; logged out /
            // missing binary are fatal for this run.
            std::process::exit(match e.class() {
                ErrorClass::Transient => super::EXIT_RETRYABLE,
                _ => super::EXIT_ERROR,
            });
        }
    };

    if let Some(sel) = promote {
        return promote_candidate(cfg, &candidates, sel, name, install);
    }

    if json {
        return super::emit_json(&candidates);
    }
    if candidates.is_empty() {
        outln!(
            "no tailnet host candidates{}",
            if all {
                ""
            } else {
                " (online only — pass --all for offline peers)"
            }
        );
        return Ok(());
    }
    outln!(
        "{:<18} {:<30} {:<8} {:<7} {:<14} {:<14} {}",
        "NAME",
        "MAGICDNS",
        "OS",
        "ONLINE",
        "TAILSCALE-SSH",
        "NODE-ID",
        "TAGS"
    );
    for c in &candidates {
        outln!(
            "{:<18} {:<30} {:<8} {:<7} {:<14} {:<14} {}",
            c.name,
            c.fqdn,
            c.os,
            if c.online { "yes" } else { "no" },
            c.ssh.as_str(),
            if c.node_id.is_empty() {
                "-"
            } else {
                c.node_id.as_str()
            },
            c.tags.join(",")
        );
    }
    outln!("");
    outln!(
        "promote one (credential-free): `thegn host discover --promote <name|fqdn>` — \
         the node id above lets you confirm the machine, not just its MagicDNS name."
    );
    Ok(())
}

/// Promote one discovered candidate to a saved `[host.<name>]`-shaped DB def.
/// Credential-free by construction
/// ([`HostCandidate::to_host_config`](thegn_core::tailnet::HostCandidate::to_host_config));
/// the
/// stable node id is echoed so a MagicDNS-name spoof is visible.
fn promote_candidate(
    cfg: &Config,
    candidates: &[thegn_core::tailnet::HostCandidate],
    sel: &str,
    name_override: Option<&str>,
    install: &str,
) -> Result<()> {
    use thegn_core::host_config::{InstallConsent, validate_host_alias};
    let cand = candidates.iter().find(|c| c.matches(sel)).ok_or_else(|| {
        anyhow::anyhow!(
            "no discovered candidate matching {sel:?} \
             (run `thegn host discover` to list; offline peers need `--all`)"
        )
    })?;
    if cand.node_id.trim().is_empty() {
        anyhow::bail!(
            "cannot promote {:?}: tailnet did not report a stable node id",
            cand.fqdn
        );
    }
    let (derived, mut hc) = cand.to_host_config();
    hc.install_runtime =
        InstallConsent::from_str_validated(install).map_err(|e| anyhow::anyhow!(e))?;
    if let Some(name) = name_override {
        validate_host_alias(name).map_err(anyhow::Error::msg)?;
    }
    let db = Db::open()?;
    let db_defs = db.host_defs()?;
    check_tailnet_node_identity(cfg, &cand.fqdn, &cand.node_id, &db_defs)?;
    let name = resolve_add_name(
        name_override,
        &derived,
        &hc,
        false,
        &db_defs,
        &|candidate| {
            cfg.host.contains_key(candidate)
                && !db_defs.iter().any(|(stored, _)| stored == candidate)
        },
    )?;
    if cfg.host.contains_key(&name) && !db_defs.iter().any(|(stored, _)| stored == &name) {
        anyhow::bail!(
            "[host.{name}] is defined in config.toml — edit it there (config shadows DB hosts)"
        );
    }
    db.put_host_def(&name, &hc, now())?;
    let node = if cand.node_id.is_empty() {
        "unknown".to_string()
    } else {
        cand.node_id.clone()
    };
    outln!(
        "promoted {} → host {name} (ssh, port 22, node {node}) — no credentials stored; \
         Tailscale SSH / the target's sshd + your tailnet ACLs authorize at connect. \
         Provision with `thegn host provision {name}`, or just open a worktree on it.",
        cand.fqdn
    );
    Ok(())
}

fn check_tailnet_node_identity(
    cfg: &Config,
    fqdn: &str,
    node_id: &str,
    db_defs: &[(String, thegn_core::host_config::HostConfig)],
) -> Result<()> {
    let normalized_fqdn = normalize_tailnet_fqdn(fqdn);
    let same_machine = cfg
        .host
        .iter()
        .chain(db_defs.iter().map(|(name, hc)| (name, hc)))
        .filter(|(_, existing)| {
            existing.reach == thegn_core::host_config::HostReach::Ssh
                && normalize_tailnet_fqdn(&existing.ssh.host) == normalized_fqdn
        });
    for (alias, existing) in same_machine {
        match existing.tailnet_node_id.as_deref() {
            Some(pinned) if pinned == node_id => {}
            Some(_) => {
                return Err(crate::public_refusal(format!(
                    "tailnet host {fqdn:?} is already pinned to a different node id; \
                     choose a new authority after reviewing the machine identity"
                )));
            }
            // An unpinned SSH host (e.g. `thegn host add me@box.tailnet.ts.net`)
            // has no identity to compare against, so it is not a node-id
            // conflict; but promoting would define the same machine twice.
            None => {
                let safe_alias = if thegn_core::host_config::validate_host_alias(alias).is_ok() {
                    alias
                } else {
                    "an existing host"
                };
                return Err(crate::public_refusal(format!(
                    "tailnet candidate conflicts with host alias {safe_alias}, which has no node ID; \
                     resolve that host definition before promoting this candidate"
                )));
            }
        }
    }
    Ok(())
}

fn normalize_tailnet_fqdn(host: &str) -> String {
    host.rsplit_once('@')
        .map_or(host, |(_, hostname)| hostname)
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// Parse-only smoke used by unit tests (the interactive paths need a live DB).
#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(clap::Parser)]
    struct Cli {
        #[command(subcommand)]
        action: Action,
    }

    #[test]
    fn add_accepts_replace_flag() {
        let cli = Cli::try_parse_from(["t", "add", "me@box", "--replace"]).unwrap();
        assert!(matches!(cli.action, Action::Add { replace: true, .. }));
    }

    #[test]
    fn host_add_ssh_options_round_trip_and_build_proxyjump_argv() {
        let _state = crate::testenv::IsolatedState::new();
        let cli = Cli::try_parse_from([
            "t",
            "add",
            "user@builder.invalid",
            "--port",
            "60022",
            "--jump-host",
            "user@mac",
            "--transport",
            "ssh",
        ])
        .unwrap();
        let Action::Add {
            target,
            name,
            user,
            port,
            jump_host,
            transport,
            install,
            image,
            replace,
        } = cli.action
        else {
            panic!("expected host add");
        };
        add(
            &Config::default(),
            &target,
            AddOptions {
                name,
                user,
                port,
                jump_host,
                transport,
                install,
                image,
                replace,
            },
        )
        .unwrap();
        let db = Db::open().unwrap();
        let definitions = db.host_defs().unwrap();
        let saved = &definitions[0].1;
        assert_eq!(saved.ssh.host, "user@builder.invalid");
        assert_eq!(saved.ssh.port, 60022);
        assert_eq!(saved.ssh.jump_host, "user@mac");
        assert_eq!(
            saved.ssh.transport,
            thegn_core::config::RemoteTransport::Ssh
        );
        let mut config = Config::default();
        thegn_core::host_config::merge_host_defs(&mut config, &definitions);
        let binding = config.host_binding("builder-invalid").unwrap();
        let thegn_core::host::Reach::Ssh(placement) = binding.reach else {
            panic!("expected SSH placement");
        };
        let argv = placement.ssh_base(true);
        assert!(
            argv.windows(2).any(|pair| pair == ["-p", "60022"]),
            "{argv:?}"
        );
        assert!(
            argv.windows(2).any(|pair| pair == ["-J", "user@mac"]),
            "{argv:?}"
        );
    }

    #[test]
    fn host_add_alias_explicit_name_is_validated() {
        let (_, hc) = thegn_core::host_config::parse_host_target("me@box", None).unwrap();
        assert!(resolve_add_name(Some("Bad_Name"), "box", &hc, false, &[], &|_| false).is_err());
        assert_eq!(
            resolve_add_name(Some("gpu-internal"), "box", &hc, false, &[], &|_| false).unwrap(),
            "gpu-internal"
        );
        let occupied = vec![("box".to_string(), hc.clone())];
        assert_eq!(
            resolve_add_name(None, "box", &hc, true, &occupied, &|_| false).unwrap(),
            "box"
        );
    }

    #[test]
    fn tailnet_promotion_rejects_changed_node_identity() {
        let (_, mut existing) =
            thegn_core::host_config::parse_host_target("box.example", None).unwrap();
        existing.tailnet_node_id = Some("node:original".into());
        let definitions = vec![("box-example".into(), existing.clone())];
        let cfg = Config::default();
        let message = format!(
            "{:#}",
            check_tailnet_node_identity(&cfg, "box.example", "node:replacement", &definitions)
                .unwrap_err()
        );
        assert!(
            message.contains("tailnet host \"box.example\" is already pinned"),
            "{message}"
        );
        assert!(
            check_tailnet_node_identity(&cfg, "box.example", "node:original", &definitions).is_ok()
        );
        assert_eq!(definitions[0].1.tailnet_node_id, existing.tailnet_node_id);
    }

    #[test]
    fn tailnet_promotion_rejects_changed_identity_in_config_with_dns_normalization() {
        let (_, mut existing) =
            thegn_core::host_config::parse_host_target("box.example", None).unwrap();
        existing.tailnet_node_id = Some("node:original".into());
        existing.ssh.host = "user@BOX.EXAMPLE.".into();
        let mut cfg = Config::default();
        cfg.host.insert("other-alias".into(), existing);

        assert!(check_tailnet_node_identity(&cfg, "box.example", "node:replacement", &[]).is_err());
        assert!(check_tailnet_node_identity(&cfg, "box.example", "node:original", &[]).is_ok());
    }

    #[test]
    fn tailnet_promotion_normalizes_surrounding_whitespace_in_ssh_host() {
        let (_, mut existing) =
            thegn_core::host_config::parse_host_target("me@box.tailnet.ts.net", None).unwrap();
        existing.tailnet_node_id = Some("node:original".into());
        existing.ssh.host = "me@box.tailnet.ts.net. ".into();
        let definitions = vec![("box".into(), existing)];

        let error = check_tailnet_node_identity(
            &Config::default(),
            "box.tailnet.ts.net",
            "node:replacement",
            &definitions,
        )
        .unwrap_err();
        let message = crate::user_error_message(&error);
        assert!(message.contains("already pinned"), "{message}");
    }

    #[test]
    fn tailnet_identity_refusal_names_the_host() {
        let (_, mut existing) =
            thegn_core::host_config::parse_host_target("build-host-1.example", None).unwrap();
        existing.tailnet_node_id = Some("node:original".into());
        let definitions = vec![("build-host-1".into(), existing)];
        let error = check_tailnet_node_identity(
            &Config::default(),
            "build-host-1.example",
            "node:replacement",
            &definitions,
        )
        .unwrap_err();
        let message = crate::user_error_message(&error);
        assert!(
            message.contains("\"build-host-1.example\""),
            "the refusal must interpolate the FQDN: {message}"
        );
        assert!(!message.contains("{fqdn"), "{message}");
    }

    #[test]
    fn rm_cache_keeps_a_db_added_host_definition() {
        use thegn_core::store::HostStore;
        let _state = crate::testenv::IsolatedState::new();
        let (_, hc) = thegn_core::host_config::parse_host_target("me@build-host-1", None).unwrap();
        let db = Db::open().unwrap();
        db.put_host_def("build-host-1", &hc, 1).unwrap();
        let mut cfg = Config::default();
        cfg.host.insert("build-host-1".into(), hc);
        let binding = binding_for(&cfg, "build-host-1").unwrap();
        db.host_checkpoint(
            &binding.id,
            "build-host-1",
            "ssh",
            &HostState::Ready,
            None,
            2,
        )
        .unwrap();
        db.host_event(&binding.id, "provision", "done", 3).unwrap();

        rm_cache(&cfg, "build-host-1", true).unwrap();

        assert!(
            is_db_host(&db, "build-host-1").unwrap(),
            "rm-cache must not delete the `host add` definition"
        );
        let row = db.host_get(&binding.id).unwrap().expect("definition row");
        assert!(!matches!(row.state, HostState::Ready), "state is forgotten");
        assert!(db.host_events_recent(&binding.id, 8).unwrap().is_empty());
    }

    #[test]
    fn state_labels_and_ages_render() {
        assert_eq!(state_label(&HostState::Ready), "ready");
        assert!(
            state_label(&HostState::Failed(thegn_core::host::HostFailure {
                step: thegn_core::host::HostStep::Deliver,
                error: "x".into(),
                retryable: true,
            }))
            .contains("deliver")
        );
        assert_eq!(age(100, None), "never");
        assert_eq!(age(100, Some(60)), "40s ago");
        assert_eq!(age(4000, Some(100)), "1h ago");
        assert_eq!(age(100_000, Some(100)), "1d ago");
    }

    #[test]
    fn age_uses_the_shared_bucket_boundaries() {
        // Host ages use the shared seconds, minutes, hours, then days buckets.
        let cases = [
            (0, "0s ago"),
            (59, "59s ago"),
            (60, "1m ago"),
            (89, "1m ago"),
            (90, "1m ago"),
            (3599, "59m ago"),
            (3600, "1h ago"),
            (86_399, "23h ago"),
            (86_400, "1d ago"),
            (172_800, "2d ago"),
        ];
        for (span, expected) in cases {
            assert_eq!(
                age(1_000_000, Some(1_000_000 - span)),
                expected,
                "unexpected age for a span of {span} seconds"
            );
        }

        assert_eq!(age(100, Some(160)), "0s ago");
        assert!(age(i64::MAX, Some(i64::MIN)).ends_with(" ago"));
    }

    #[test]
    fn missing_host_is_a_config_error() {
        let cfg = Config::default();
        assert!(binding_for(&cfg, "nope").is_err());
    }

    #[test]
    fn tailnet_promotion_names_an_unpinned_host_instead_of_a_node_id_conflict() {
        let (_, existing) =
            thegn_core::host_config::parse_host_target("me@box.tailnet.ts.net", None).unwrap();
        assert_eq!(existing.tailnet_node_id, None);
        let definitions = vec![("box".to_string(), existing.clone())];
        let rendered = crate::user_error_message(
            &check_tailnet_node_identity(
                &Config::default(),
                "box.tailnet.ts.net.",
                "node:abc",
                &definitions,
            )
            .unwrap_err(),
        );
        assert_eq!(
            rendered,
            "tailnet candidate conflicts with host alias box, which has no node ID; resolve that host definition before promoting this candidate"
        );
        assert!(!rendered.contains("host rm"));
        let mut cfg = Config::default();
        cfg.host.insert("cfg-box".into(), existing);
        let rendered = crate::user_error_message(
            &check_tailnet_node_identity(&cfg, "box.tailnet.ts.net.", "node:abc", &[]).unwrap_err(),
        );
        assert_eq!(
            rendered,
            "tailnet candidate conflicts with host alias cfg-box, which has no node ID; resolve that host definition before promoting this candidate"
        );
    }

    #[test]
    fn host_list_surfaces_an_unreadable_state_db() {
        let state = thegn_core::testenv::IsolatedState::new();
        let db_path = state.state_home().join("thegn/thegn.db");
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        std::fs::create_dir(&db_path).unwrap();

        let result = run(&Config::default(), Action::List { json: false });
        assert!(
            result.is_err(),
            "host list must fail when its state DB is unreadable"
        );
    }

    #[test]
    fn list_and_status_show_since_when_a_host_is_unreachable() {
        const SEEN: i64 = 1_800_000_000_000;
        let mut cfg = Config::default();
        let (_, ssh) = thegn_core::host_config::parse_host_target("me@build-host-1", None).unwrap();
        cfg.host.insert("box".into(), ssh);
        let binding = binding_for(&cfg, "box").unwrap();
        let thegn_core::host::Reach::Ssh(placement) = &binding.reach else {
            panic!("an ssh reach");
        };
        let key = crate::remote_health_sampler::ssh_host_key(placement);
        let db = Db::open_memory().unwrap();
        let text = || {
            (
                host_rows(&db, &cfg, 0).unwrap()[0].line(),
                status_lines(&db, "box", &binding, 0).unwrap().join("\n"),
            )
        };
        let (list, status) = text();
        assert!(!list.contains("seen") && !status.contains("health"));

        let mut host = thegn_core::remote_health::HostLiveness::default();
        host.record_answer(None, SEEN);
        host.record_failure("timed out", SEEN + 300_000);
        db.put_host_liveness(&key, &host).unwrap();
        let (list, status) = text();
        assert!(!list.contains("unreachable") && !status.contains("unreachable"));
        assert!(status.contains(&format!("last seen {}", clock(SEEN))));

        host.record_failure("no route", SEEN + 600_000);
        db.put_host_liveness(&key, &host).unwrap();
        let (list, status) = text();
        let down = format!(
            "unreachable since {}, last seen {}",
            clock(SEEN + 300_000),
            clock(SEEN)
        );
        assert!(list.ends_with(&down), "{list}");
        assert!(status.contains(&down), "{status}");
        assert!(status.contains("last error: no route"), "{status}");

        let rows = serde_json::to_value(host_rows(&db, &cfg, 0).unwrap()).unwrap();
        for json in [&rows[0], &status_json(&db, "box", &binding).unwrap()] {
            assert_eq!(json["name"], "box");
            assert_eq!(json["state"], "unprovisioned");
            assert_eq!(json["unreachable_since_ms"], SEEN + 300_000);
            assert_eq!(json["first_failure_ms"], SEEN + 300_000);
            assert_eq!(json["last_failure_ms"], SEEN + 600_000);
            assert_eq!(json["last_seen_ms"], SEEN);
            assert_eq!(json["last_error"], "no route");
        }
    }

    #[test]
    fn host_list_succeeds_for_an_empty_catalog() {
        let _state = thegn_core::testenv::IsolatedState::new();

        assert!(run(&Config::default(), Action::List { json: false }).is_ok());
        assert!(run(&Config::default(), Action::List { json: true }).is_ok());
    }

    #[test]
    fn rm_decision_refuses_when_the_tenancy_ledger_cannot_be_read() {
        for force in [false, true] {
            let error =
                rm_decision("box", Err(anyhow::anyhow!("database is locked")), force).unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains("could not read host box's placement tenants"));
            assert!(message.contains("database is locked"));
            assert!(message.contains("nothing was removed"));
        }
    }

    #[test]
    fn rm_decision_drains_live_tenants_without_force() {
        assert_eq!(
            rm_decision("box", Ok(vec!["sb-1".into()]), false).unwrap(),
            RmDecision::Drain(vec!["sb-1".into()])
        );
    }

    #[test]
    fn rm_decision_releases_then_deletes_with_force() {
        assert_eq!(
            rm_decision("box", Ok(vec!["sb-1".into()]), true).unwrap(),
            RmDecision::ReleaseThenDelete(vec!["sb-1".into()])
        );
    }

    #[test]
    fn rm_decision_deletes_a_host_with_no_tenants() {
        for force in [false, true] {
            assert_eq!(
                rm_decision("box", Ok(vec![]), force).unwrap(),
                RmDecision::Delete
            );
        }
    }
}
