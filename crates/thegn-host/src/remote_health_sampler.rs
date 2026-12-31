//! The background remote-sandbox health sampler (OpenSpec
//! `remote-sandbox-visibility`, slice 3).
//!
//! `tick` is the throttled entry the hydration pass calls beside the reapers.
//! One pass reads the fleet listing (the same read `thegn fleet` uses), then
//! runs the in-sandbox probe ([`thegn_core::remote_health::PROBE_SCRIPT`])
//! through the provider exec API for each worktree-owned sandbox the provider
//! reports **running**. A cold, warm or stopped sandbox is never probed: the
//! exec would wake and bill it.
//!
//! The pass also probes the host of each `placement = "ssh"` env (once per
//! distinct target) with the same script over ssh. No provider reports on such
//! a host, so a probe that cannot reach it is the only "down" signal: two in a
//! row raise one "unreachable" event, and the next answer one recovery. Its
//! events belong to the host, not to one worktree.
//!
//! Each reading is compared with the stored previous one
//! (`record_sample`): restart, OOM and disk-pressure events are classified,
//! refined with the provider facts, journaled in `remote_events`, and raised once as
//! `resource_alert` notifications, as is a lifetime under one hour. A probe
//! that fails or times out stores nothing (never a fabricated sample) and backs
//! that sandbox off for `BACKOFF`.
//!
//! `explain_lost_stream` is the exec-stream-end hook: when a stream ends
//! without an exit status, one immediate probe replaces the bare message with
//! the specific restart warning when the boot id changed.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use anyhow::Result;
use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::notification::NotificationKind;
use thegn_core::placement::fleet_cost;
use thegn_core::remote_health::{self, HealthEvent, HealthSample, ProviderFacts};
use thegn_core::store::NotificationStore;
use thegn_svc::provider::Provider;
use thegn_svc::ssh_job::{SshRunnerSpec, SshSelectedRunner};

/// Probe cadence while a thegn client is attached (every hydrate pass runs in
/// one). Keep periodic health reads bounded; exec stream ends still probe at
/// once through the event hook.
const ATTACHED_INTERVAL: Duration = Duration::from_secs(300);

/// Probe cadence with no client attached (a headless producer).
const DETACHED_INTERVAL: Duration = Duration::from_secs(300);

/// How long a sandbox whose probe failed or timed out is left alone.
const BACKOFF: Duration = Duration::from_secs(300);

/// Overall deadline of one probe exec.
const PROBE_DEADLINE: Duration = Duration::from_secs(20);

/// Deadline of the probe run when an exec stream has just ended.
const STREAM_END_DEADLINE: Duration = Duration::from_secs(10);

/// Probe cadence for the attachment state.
pub(crate) fn cadence(attached: bool) -> Duration {
    if attached {
        ATTACHED_INTERVAL
    } else {
        DETACHED_INTERVAL
    }
}

/// Whether the provider's state word proves the sandbox is running. An unknown
/// state is not proof: the sampler never risks waking a sandbox.
pub(crate) fn probe_allowed(state: Option<&str>) -> bool {
    state.is_some_and(|state| {
        !fleet_cost::is_stopped_state(Some(state)) && !state.trim().eq_ignore_ascii_case("stopping")
    })
}

/// Seconds of lifetime left (negative = overdue); `None` without a configured
/// lifetime or a creation time.
pub(crate) fn lifetime_left_secs(
    created_ms: Option<i64>,
    max_lifetime_secs: u64,
    now_ms: i64,
) -> Option<i64> {
    if max_lifetime_secs == 0 {
        return None;
    }
    let created = created_ms?;
    let max = i64::try_from(max_lifetime_secs).ok()?;
    Some(max.saturating_sub(now_ms.saturating_sub(created) / 1000))
}

/// The sandbox noun in warnings.
fn noun(provider: &str) -> &'static str {
    if provider == "sprites" {
        "sprite"
    } else {
        "sandbox"
    }
}

/// Per-sandbox schedule: when it is next due, and whether the provider showed
/// it cold since its last sample (an idle-sleep clue).
#[derive(Default)]
pub(crate) struct Schedule {
    next_due_ms: HashMap<String, i64>,
    cold_seen: HashSet<String>,
}

impl Schedule {
    pub(crate) fn due(&self, key: &str, now_ms: i64) -> bool {
        self.next_due_ms.get(key).is_none_or(|at| now_ms >= *at)
    }

    /// Note that the provider reported `key` not running.
    pub(crate) fn saw_cold(&mut self, key: &str) {
        self.cold_seen.insert(key.to_string());
    }

    /// Whether `key` was cold since its last sample.
    pub(crate) fn was_cold(&self, key: &str) -> bool {
        self.cold_seen.contains(key)
    }

    /// A probe succeeded: next one after `interval`; the cold mark is spent.
    pub(crate) fn sampled(&mut self, key: &str, now_ms: i64, interval: Duration) {
        self.next_due_ms
            .insert(key.to_string(), now_ms + millis(interval));
        self.cold_seen.remove(key);
    }

    /// A probe failed or timed out: back off.
    pub(crate) fn failed(&mut self, key: &str, now_ms: i64) {
        self.next_due_ms
            .insert(key.to_string(), now_ms + millis(BACKOFF));
    }
}

fn millis(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

/// One probe exec (the test seam: production wraps a provider).
pub(crate) trait Prober {
    /// `(exit code, stdout)` of the probe script in `target`.
    fn probe(&self, target: &Target) -> Result<(i32, String)>;
}

/// What a [`Target`] is, and so how it is probed. One env name can stand for
/// both: a `placement = "ssh"` env may also configure a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TargetKind {
    /// A sandbox of this provider, probed through its exec API.
    Sandbox { provider: String },
    /// The host of an SSH env, probed over ssh.
    SshHost,
}

/// A sandbox or SSH host the sampler may probe.
pub(crate) struct Target {
    pub(crate) kind: TargetKind,
    /// The env it was found through. For an SSH host shared by several envs
    /// this is only the first one's name, not part of its identity.
    pub(crate) env: String,
    /// The provider's sandbox id, or the SSH host's resolved connection.
    pub(crate) id: String,
    pub(crate) state: Option<String>,
    /// The owning worktree; empty for an SSH host, which no worktree owns.
    pub(crate) worktree: String,
    pub(crate) created_ms: Option<i64>,
    pub(crate) max_lifetime_secs: u64,
}

impl Target {
    /// The identity its schedule, stored sample and journal are kept under. An
    /// SSH host's leaves the env name out, so renaming or adding an env does
    /// not raise a standing alert again.
    fn key(&self) -> String {
        match self.kind {
            TargetKind::Sandbox { .. } => remote_health::sandbox_key(&self.env, &self.id),
            TargetKind::SshHost => ssh_key(&self.id),
        }
    }

    /// What warnings call it. An SSH host is named by its env: its alert has no
    /// worktree to tell it apart by.
    fn noun(&self) -> String {
        match &self.kind {
            TargetKind::Sandbox { provider } => noun(provider).to_string(),
            TargetKind::SshHost => format!("ssh host {}", self.env),
        }
    }
}

/// The stored-state key of the SSH host with this `Target::id`.
fn ssh_key(id: &str) -> String {
    format!("ssh://{id}")
}

/// An SSH host's `Target::id`: its resolved connection.
fn ssh_id(ssh: &thegn_core::remote::SshTarget) -> String {
    format!("{}:{}#{}", ssh.host, ssh.port, ssh.connection_id())
}

/// The key the sampler keeps the host at `ssh` under.
pub(crate) fn ssh_host_key(ssh: &thegn_core::placement::SshPlacement) -> String {
    ssh_key(&ssh_id(&crate::ssh_seed::ssh_target(ssh)))
}

/// The probe's output as a sample, or why it is not one.
pub(crate) fn sample_from(ran: Result<(i32, String)>) -> Result<HealthSample, String> {
    match ran {
        Ok((0, output)) => remote_health::parse_probe(&output),
        Ok((code, _)) => Err(format!("the health probe exited {code}")),
        Err(error) => Err(format!("the health probe could not run: {error:#}")),
    }
}

/// Store `cur` as the sandbox's latest reading, classify it against the stored
/// previous one, and journal + notify each event once. Returns the events
/// (provider-refined).
///
/// All of it is one transaction: a sample stored without its alert would mark
/// the event as raised, and later samples would stay silent.
pub(crate) fn record_sample(
    db: &Db,
    target: &Target,
    cur: &HealthSample,
    cold_between_samples: bool,
    now_ms: i64,
) -> Result<Vec<HealthEvent>> {
    db.transaction_immediate(|db| store_sample(db, target, cur, cold_between_samples, now_ms))
}

/// The body of [`record_sample`]; the caller holds the transaction.
fn store_sample(
    db: &Db,
    target: &Target,
    cur: &HealthSample,
    cold_between_samples: bool,
    now_ms: i64,
) -> Result<Vec<HealthEvent>> {
    let key = target.key();
    let prev = db.remote_health(&key)?.and_then(|row| row.sample);
    let facts = ProviderFacts {
        cold_between_samples,
        age_secs: target
            .created_ms
            .map(|created| u64::try_from(now_ms.saturating_sub(created) / 1000).unwrap_or(0)),
        max_lifetime_secs: target.max_lifetime_secs,
    };
    let mut events: Vec<HealthEvent> = remote_health::classify(prev.as_ref(), cur)
        .into_iter()
        .map(|event| remote_health::refine(event, &facts))
        .collect();
    if target.kind == TargetKind::SshHost {
        let mut host = db.host_liveness(&key)?;
        events.extend(host.record_answer(None, now_ms));
        db.put_host_liveness(&key, &host)?;
    }
    let mut stored = cur.clone();
    stored.carry_disk_pressure(prev.as_ref());
    db.put_remote_health(&key, now_ms, &stored, target.state.as_deref())?;
    for event in &events {
        raise(db, target, event, now_ms)?;
    }
    Ok(events)
}

/// Journal and notify one event; the caller holds the transaction.
fn raise(db: &Db, target: &Target, event: &HealthEvent, now_ms: i64) -> Result<()> {
    let key = target.key();
    let kind = remote_health::event_kind(event);
    let detail = serde_json::to_string(event)?;
    db.add_remote_event(&key, now_ms, kind, &detail)?;
    db.put_notification_once(
        NotificationKind::ResourceAlert.as_str(),
        &format!("remote:{key}:{kind}:{now_ms}"),
        &remote_health::warning(&target.noun(), event),
        &target.worktree,
    )?;
    Ok(())
}

/// Record that a probe of an SSH host gave no sample. `answered` tells a host
/// that ran something from one ssh could not reach. Returns the event raised.
fn record_probe_failure(
    db: &Db,
    target: &Target,
    answered: bool,
    reason: &str,
    now_ms: i64,
) -> Result<Option<HealthEvent>> {
    db.transaction_immediate(|db| {
        let key = target.key();
        let mut host = db.host_liveness(&key)?;
        let event = if answered {
            host.record_answer(Some(reason), now_ms)
        } else {
            host.record_failure(reason, now_ms)
        };
        db.put_host_liveness(&key, &host)?;
        if let Some(event) = &event {
            raise(db, target, event, now_ms)?;
        }
        Ok(event)
    })
}

/// Raise the once-per-lifetime "under an hour left" notification. The source
/// ref carries the expiry instant, so a sandbox recreated later re-arms.
pub(crate) fn raise_lifetime(db: &Db, target: &Target, now_ms: i64) -> Result<bool> {
    let Some(left) = lifetime_left_secs(target.created_ms, target.max_lifetime_secs, now_ms) else {
        return Ok(false);
    };
    let Some(message) = remote_health::lifetime_warning(&target.noun(), left) else {
        return Ok(false);
    };
    // The expiry instant is fixed by creation time and lifetime. Deriving it
    // from the tick (`now + whole seconds left`) drifts by the sub-second
    // remainder, which can cross a minute boundary between ticks and raise
    // the warning twice.
    let max_ms = i64::try_from(target.max_lifetime_secs)
        .unwrap_or(i64::MAX)
        .saturating_mul(1000);
    let expiry_ms = target.created_ms.map_or_else(
        || now_ms.saturating_add(left.saturating_mul(1000)),
        |created| created.saturating_add(max_ms),
    );
    let source = format!("remote:{}:lifetime:{}", target.key(), expiry_ms / 60_000);
    let kind = NotificationKind::ResourceAlert.as_str();
    // The previous sampler derived this minute from the tick. Rounding the
    // remaining lifetime up to whole seconds could put its source in the next
    // minute when the true expiry was just before a boundary. Check that
    // legacy source too so an upgrade does not notify twice for this lifetime.
    let legacy_source = (expiry_ms.rem_euclid(60_000) >= 59_000).then(|| {
        format!(
            "remote:{}:lifetime:{}",
            target.key(),
            expiry_ms / 60_000 + 1
        )
    });
    if db.has_notification(kind, &source)? {
        return Ok(false);
    }
    if let Some(legacy_source) = legacy_source
        && db.has_notification(kind, &legacy_source)?
    {
        return Ok(false);
    }
    db.put_notification(kind, &source, &message, &target.worktree)?;
    db.add_remote_event(
        &target.key(),
        now_ms,
        "lifetime",
        &format!("{{\"left_secs\":{left}}}"),
    )?;
    Ok(true)
}

/// What one sampling visit to a sandbox did.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Visit {
    /// The provider does not report it running: left alone.
    Skipped,
    /// Not due yet.
    NotDue,
    /// The probe failed; the sandbox is backed off.
    ProbeFailed(String),
    /// A sample was stored, with the events it raised.
    Sampled(Vec<HealthEvent>),
}

/// Visit one sandbox: skip it unless running and due, probe, record.
pub(crate) fn visit(
    db: &Db,
    prober: &dyn Prober,
    schedule: &mut Schedule,
    target: &Target,
    attached: bool,
    now_ms: i64,
) -> Visit {
    let key = target.key();
    if !probe_allowed(target.state.as_deref()) {
        let terminated = target.state.as_deref().is_some_and(|state| {
            state.trim().eq_ignore_ascii_case("failed")
                || state.trim().eq_ignore_ascii_case("aborted")
                || state.trim().eq_ignore_ascii_case("errored")
        });
        if !terminated {
            schedule.saw_cold(&key);
        }
        return Visit::Skipped;
    }
    if !schedule.due(&key, now_ms) {
        return Visit::NotDue;
    }
    if let Err(error) = raise_lifetime(db, target, now_ms) {
        tracing::debug!(target: "thegn::fleet", error = %format!("{error:#}"), "lifetime notification failed");
    }
    let ran = prober.probe(target);
    let answered = ran.is_ok();
    match sample_from(ran) {
        Err(reason) => {
            schedule.failed(&key, now_ms);
            if target.kind == TargetKind::SshHost {
                match record_probe_failure(db, target, answered, &reason, now_ms) {
                    Ok(Some(event)) => {
                        tracing::info!(target: "thegn::fleet", sandbox = %key, event = remote_health::event_kind(&event), "ssh host reachability changed");
                    }
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!(target: "thegn::fleet", sandbox = %key, error = %format!("{error:#}"), "ssh host reachability not recorded");
                    }
                }
            }
            if !target.worktree.is_empty() {
                remote_health::global().record_error(&target.worktree, reason.clone(), now_ms);
            }
            Visit::ProbeFailed(reason)
        }
        Ok(sample) => match record_sample(db, target, &sample, schedule.was_cold(&key), now_ms) {
            Ok(events) => {
                let lifetime_left =
                    lifetime_left_secs(target.created_ms, target.max_lifetime_secs, now_ms);
                let warning = events
                    .first()
                    .map(|event| remote_health::warning(&target.noun(), event))
                    .or_else(|| {
                        lifetime_left
                            .and_then(|left| remote_health::lifetime_warning(&target.noun(), left))
                    });
                let lifetime_left = lifetime_left.and_then(|left| u64::try_from(left).ok());
                if !target.worktree.is_empty() {
                    remote_health::global().record(
                        &target.worktree,
                        sample,
                        now_ms,
                        warning,
                        lifetime_left,
                    );
                }
                schedule.sampled(&key, now_ms, cadence(attached));
                Visit::Sampled(events)
            }
            Err(error) => {
                schedule.failed(&key, now_ms);
                Visit::ProbeFailed(format!("{error:#}"))
            }
        },
    }
}

fn probe_argv() -> Vec<String> {
    vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        remote_health::PROBE_SCRIPT.to_string(),
    ]
}

/// Production prober: one provider per env, one exec at a time (one probe in
/// flight per provider account), or one ssh runner per SSH host.
struct LiveProber {
    /// By env name.
    providers: HashMap<String, Provider>,
    /// By `Target::key`.
    ssh_hosts: HashMap<String, SshSelectedRunner>,
}

impl Prober for LiveProber {
    fn probe(&self, target: &Target) -> Result<(i32, String)> {
        let env = &target.env;
        match target.kind {
            TargetKind::SshHost => self
                .ssh_hosts
                .get(&target.key())
                .ok_or_else(|| anyhow::anyhow!("no ssh runner for env {env}"))?
                .health_probe(PROBE_DEADLINE)
                .map_err(anyhow::Error::msg),
            TargetKind::Sandbox { .. } => {
                let provider = self
                    .providers
                    .get(env)
                    .ok_or_else(|| anyhow::anyhow!("no provider for env {env}"))?;
                let argv = probe_argv();
                crate::agent::block_on_provider(|| async {
                    provider
                        .run_exec_within(&target.id, &argv, None, &[], PROBE_DEADLINE)
                        .await
                })
            }
        }
    }
}

/// Whether any env has an API provider whose fleet can be listed.
fn has_provider_env(cfg: &Config) -> bool {
    use thegn_core::config::EnvProviderKind;
    cfg.env.values().any(|envc| {
        !matches!(
            EnvProviderKind::of(&envc.provider.provider),
            EnvProviderKind::Custom | EnvProviderKind::ClaudeManaged
        ) && !envc.provider.provider.trim().is_empty()
    })
}

/// Whether a pass could have anything to probe. Cheap: it runs on every
/// hydration, so SSH targets are only resolved inside the pass.
fn has_sampled_env(cfg: &Config) -> bool {
    has_provider_env(cfg)
        || cfg
            .env
            .values()
            .any(|envc| envc.placement == thegn_core::config::PlacementMode::Ssh)
}

/// The target of a listed sandbox; `None` when no worktree owns it or its env
/// is gone from the config.
fn sandbox_target(cfg: &Config, row: &fleet_cost::FleetRow) -> Option<Target> {
    let worktree = row.worktree.clone()?;
    let envc = cfg.env.get(&row.env)?;
    Some(Target {
        kind: TargetKind::Sandbox {
            provider: row.provider.clone(),
        },
        env: row.env.clone(),
        id: row.id.clone(),
        state: row.state.clone(),
        worktree,
        created_ms: row.created_ms,
        max_lifetime_secs: envc.provider.max_lifetime_secs,
    })
}

/// Each distinct SSH host among the `placement = "ssh"` envs, with the runner
/// that probes it. Envs that resolve to one connection (`Target::key`) yield
/// one target, named after the first env, so its full disk alerts once.
fn ssh_targets(cfg: &Config) -> Vec<(Target, SshSelectedRunner)> {
    let mut out: Vec<(Target, SshSelectedRunner)> = Vec::new();
    let mut seen = HashSet::new();
    for (env, placement, _mosh) in crate::cmd::doctor::ssh_env_placements(cfg) {
        let ssh = crate::ssh_seed::ssh_target(&placement);
        let target = Target {
            kind: TargetKind::SshHost,
            env: env.clone(),
            id: ssh_id(&ssh),
            // No provider can report it asleep, and a probe bills nothing: it
            // is always worth trying.
            state: Some("running".into()),
            worktree: String::new(),
            created_ms: None,
            max_lifetime_secs: 0,
        };
        if seen.contains(&target.key()) {
            continue;
        }
        match SshSelectedRunner::new(SshRunnerSpec {
            env: env.clone(),
            project: "health".into(),
            target: ssh,
            max_heavy: 1,
            root: std::path::PathBuf::new(),
        }) {
            Ok(runner) => {
                seen.insert(target.key());
                out.push((target, runner));
            }
            Err(error) => {
                tracing::debug!(target: "thegn::fleet", env = %env, error = %error, "remote health: ssh env not probed");
            }
        }
    }
    out
}

/// Throttled entry: schedule one sampling pass when due. Free when neither an
/// API-provider nor an SSH env is configured.
pub fn tick(cfg: &Config) {
    if !has_sampled_env(cfg) {
        return;
    }
    static GATE: crate::reaper_policy::ReaperGate =
        crate::reaper_policy::ReaperGate::new("remote_health");
    // Hydration only runs inside an attached client.
    let attached = true;
    let Some(token) = GATE.try_begin(cadence(attached)) else {
        return;
    };
    let cfg = cfg.clone();
    if !crate::reaper_policy::spawn_pass(token, "thegn-remote-health", move || {
        run_pass(&cfg, attached);
    }) {
        tracing::warn!(target: "thegn::lifecycle", "remote health sampler thread could not start");
    }
}

static SCHEDULE: Mutex<Option<Schedule>> = Mutex::new(None);

fn run_pass(cfg: &Config, attached: bool) {
    // A failed fleet read must not cost the SSH hosts their sample.
    let rows = if has_provider_env(cfg) {
        match crate::fleet_read::gather(cfg, None) {
            Ok(view) => view.rows,
            Err(error) => {
                tracing::debug!(target: "thegn::fleet", error = %format!("{error:#}"), "remote health: fleet read failed");
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    let db = match Db::open() {
        Ok(db) => db,
        Err(error) => {
            tracing::debug!(target: "thegn::fleet", error = %format!("{error:#}"), "remote health: state db unavailable");
            return;
        }
    };
    let mut providers = HashMap::new();
    let mut targets: Vec<Target> = rows
        .iter()
        .filter_map(|row| {
            let target = sandbox_target(cfg, row)?;
            if !providers.contains_key(&row.env) {
                let envc = cfg.env.get(&row.env)?;
                match crate::provider_factory::provider_for_inventory(&envc.provider) {
                    Ok(provider) => {
                        providers.insert(row.env.clone(), provider);
                    }
                    Err(_) => return None,
                }
            }
            Some(target)
        })
        .collect();
    let mut ssh_hosts = HashMap::new();
    for (target, runner) in ssh_targets(cfg) {
        ssh_hosts.insert(target.key(), runner);
        targets.push(target);
    }
    let prober = LiveProber {
        providers,
        ssh_hosts,
    };
    let mut guard = SCHEDULE.lock().unwrap_or_else(PoisonError::into_inner);
    let schedule = guard.get_or_insert_with(Schedule::default);
    let now_ms = thegn_core::util::now_ms();
    for target in &targets {
        match visit(&db, &prober, schedule, target, attached, now_ms) {
            Visit::ProbeFailed(reason) => {
                tracing::debug!(target: "thegn::fleet", sandbox = %target.key(), reason = %reason, "remote health probe failed; backing off");
            }
            Visit::Sampled(events) if !events.is_empty() => {
                tracing::info!(target: "thegn::fleet", sandbox = %target.key(), events = events.len(), "remote health events recorded");
            }
            Visit::Sampled(_) | Visit::Skipped | Visit::NotDue => {}
        }
    }
}

/// The exec stream of sandbox `id` (env `env`) just ended without an exit
/// status. Run one fresh probe; when the boot id changed against the stored
/// previous reading, return the specific restart warning to print in place of
/// the bare "stream ended" message. `None` when nothing more is known (no
/// previous reading, same boot, probe failed).
///
/// Nothing is persisted here: the stream-end hook does not know the owning
/// worktree, so the background sampler stays the only writer of the stored
/// sample, the journal and the `resource_alert` notification (THE-3518).
pub(crate) async fn explain_lost_stream(
    provider: &Provider,
    provider_name: &str,
    env: &str,
    id: &str,
) -> Option<String> {
    let ran = provider
        .run_exec_within(id, &probe_argv(), None, &[], STREAM_END_DEADLINE)
        .await;
    let sample = sample_from(ran).ok()?;
    let db = Db::open().ok()?;
    classify_lost_stream(&db, provider_name, env, id, &sample)
}

/// Classify a stream-end probe against the stored previous reading without
/// storing it, so the sampler's next visit still sees the boot change and
/// raises the restart for the owning worktree.
pub(crate) fn classify_lost_stream(
    db: &Db,
    provider_name: &str,
    env: &str,
    id: &str,
    cur: &HealthSample,
) -> Option<String> {
    let key = remote_health::sandbox_key(env, id);
    let prev = db.remote_health(&key).ok()??.sample;
    let facts = ProviderFacts {
        cold_between_samples: false,
        age_secs: None,
        max_lifetime_secs: 0,
    };
    let events: Vec<HealthEvent> = remote_health::classify(prev.as_ref(), cur)
        .into_iter()
        .map(|event| remote_health::refine(event, &facts))
        .collect();
    restart_warning(noun(provider_name), &events)
}

/// The warning for the first restart among `events`.
pub(crate) fn restart_warning(what: &str, events: &[HealthEvent]) -> Option<String> {
    events
        .iter()
        .find(|event| matches!(event, HealthEvent::Restarted { .. }))
        .map(|event| remote_health::warning(what, event))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use thegn_core::remote_health::RestartCause;

    const NOW: i64 = 1_800_000_000_000;

    struct Fake {
        outputs: RefCell<Vec<Result<(i32, String)>>>,
        calls: RefCell<usize>,
    }

    impl Fake {
        fn new(outputs: Vec<Result<(i32, String)>>) -> Self {
            Self {
                outputs: RefCell::new(outputs),
                calls: RefCell::new(0),
            }
        }
    }

    impl Prober for Fake {
        fn probe(&self, _target: &Target) -> Result<(i32, String)> {
            *self.calls.borrow_mut() += 1;
            self.outputs.borrow_mut().remove(0)
        }
    }

    fn probe(boot: &str, mem_cur: u64) -> Result<(i32, String)> {
        Ok((
            0,
            format!(
                "thegn-health v1\nboot_id {boot}\nuptime 100\ncg_mem_max 4000000000\ncg_mem_current {mem_cur}\n"
            ),
        ))
    }

    fn sample(boot: &str, mem_cur: u64) -> HealthSample {
        HealthSample {
            boot_id: Some(boot.into()),
            uptime_secs: Some(100),
            cgroup_mem_max_bytes: Some(4_000_000_000),
            cgroup_mem_current_bytes: Some(mem_cur),
            ..HealthSample::default()
        }
    }

    fn target(state: &str) -> Target {
        Target {
            kind: TargetKind::Sandbox {
                provider: "sprites".into(),
            },
            env: "sx".into(),
            id: "s1".into(),
            state: Some(state.into()),
            worktree: "/wt".into(),
            created_ms: None,
            max_lifetime_secs: 0,
        }
    }

    fn ssh_env(host: &str) -> thegn_core::config::EnvConfig {
        let mut env = thegn_core::config::EnvConfig {
            placement: thegn_core::config::PlacementMode::Ssh,
            ..Default::default()
        };
        env.ssh.host = host.into();
        env
    }

    #[test]
    fn an_ssh_env_yields_one_target_per_host() {
        let mut cfg = Config::default();
        assert!(!has_sampled_env(&cfg));
        cfg.env.insert("builder-a".into(), ssh_env("build-host-1"));
        assert!(has_sampled_env(&cfg), "an ssh env alone starts the sampler");
        assert!(!has_provider_env(&cfg), "and needs no fleet listing");

        // A second env on the same host adds nothing; another port is another
        // host; an env with no host has nothing to probe.
        let mut shared = ssh_env("build-host-1");
        shared.ssh.forward_agent = true;
        cfg.env.insert("builder-b".into(), shared);
        let mut other = ssh_env("build-host-1");
        other.ssh.port = 2222;
        cfg.env.insert("builder-c".into(), other);
        cfg.env.insert("builder-d".into(), ssh_env(""));

        let found: Vec<(String, String)> = ssh_targets(&cfg)
            .into_iter()
            .map(|(t, _)| {
                assert!(probe_allowed(t.state.as_deref()));
                let host = t.id.split('#').next().unwrap_or_default().to_string();
                (t.env, host)
            })
            .collect();
        assert_eq!(
            found,
            [
                ("builder-a".to_string(), "build-host-1:22".to_string()),
                ("builder-c".to_string(), "build-host-1:2222".to_string()),
            ]
        );
    }

    /// A probe reply with `/` at `percent` of 100,000,000 KiB.
    fn disk_probe(percent: u64) -> Result<(i32, String)> {
        let (used, free) = (percent * 1_000_000, (100 - percent) * 1_000_000);
        Ok((
            0,
            format!(
                "thegn-health v1\nboot_id boot-a\ndf /dev/sda1 100000000 {used} {free} {percent}% /\n"
            ),
        ))
    }

    #[test]
    fn an_env_with_both_transports_probes_each_target_its_own_way() {
        use fleet_cost::{Completeness, EnvInventory, RecordedSandbox, SandboxRow};
        // `both` is an SSH env that also names the provider account `cloud`
        // uses. It lists the shared sandbox first, so `cloud`'s worktree is
        // joined to a row under the SSH env's name.
        let mut cfg = Config::default();
        cfg.env.insert("both".into(), ssh_env("build-host-1"));
        let listing = |env: &str| EnvInventory {
            env: env.into(),
            provider: "sprites".into(),
            completeness: Completeness::Complete,
            rows: vec![SandboxRow {
                provider: "sprites".into(),
                env: env.into(),
                id: "s1".into(),
                name: None,
                state: Some("running".into()),
                size: None,
                region: None,
                created_ms: None,
            }],
        };
        let view = fleet_cost::join(
            vec![listing("both"), listing("cloud")],
            vec![RecordedSandbox {
                worktree: "/wt".into(),
                provider: "sprites".into(),
                env: "cloud".into(),
                id: "s1".into(),
            }],
        );
        let sandbox = sandbox_target(&cfg, &view.rows[0]).expect("a sandbox target");
        assert_eq!(
            (sandbox.env.as_str(), sandbox.key()),
            ("both", "both/s1".into())
        );
        let (host, runner) = ssh_targets(&cfg).remove(0);
        assert_eq!(host.env, "both");

        // No provider client: reaching for one is a distinct error, and so is
        // starting an ssh that does not exist.
        let prober = LiveProber {
            providers: HashMap::new(),
            ssh_hosts: HashMap::from([(
                host.key(),
                runner.with_programs("/nonexistent/thegn-test-ssh", "git"),
            )]),
        };
        let error = |target: &Target| prober.probe(target).unwrap_err().to_string();
        assert_eq!(error(&sandbox), "no provider for env both");
        let over_ssh = error(&host);
        assert!(
            !over_ssh.contains("no provider") && !over_ssh.contains("no ssh runner"),
            "{over_ssh}"
        );
    }

    #[test]
    fn a_standing_disk_alert_follows_the_connection_not_the_env_name() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.env.insert("builder".into(), ssh_env("build-host-1"));
        let (first, _) = ssh_targets(&cfg).remove(0);
        let raised = |host: &Target, percent: u64, step: i64| {
            let fake = Fake::new(vec![disk_probe(percent)]);
            let now = NOW + step * 300_000;
            match visit(&db, &fake, &mut Schedule::default(), host, true, now) {
                Visit::Sampled(events) => events.len(),
                other => panic!("expected a sample, got {other:?}"),
            }
        };
        assert_eq!(raised(&first, 91, 0), 1);

        // An earlier-sorting env for the same host takes over the name.
        cfg.env.insert("a-builder".into(), ssh_env("build-host-1"));
        let (renamed, _) = ssh_targets(&cfg).remove(0);
        assert_eq!(renamed.env, "a-builder");
        assert_eq!(renamed.key(), first.key());
        assert_eq!(raised(&renamed, 92, 1), 0, "still the same crossing");
        assert_eq!(db.get_unread_notifications().unwrap().len(), 1);

        // The same host and port over another route is another target.
        let mut routed = ssh_env("build-host-1");
        routed.ssh.jump_host = "example-host".into();
        let mut cfg = Config::default();
        cfg.env.insert("builder".into(), routed);
        let (routed, _) = ssh_targets(&cfg).remove(0);
        assert_ne!(routed.key(), first.key());
        assert_eq!(raised(&routed, 91, 2), 1);
    }

    #[test]
    fn an_unreachable_host_and_its_recovery_are_each_raised_once() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.env.insert("builder-a".into(), ssh_env("build-host-1"));
        let (host, _runner) = ssh_targets(&cfg).remove(0);
        // Every visit starts with no in-memory state, as after a restart.
        let step = |n: i64, output: Result<(i32, String)>| {
            let fake = Fake::new(vec![output]);
            let now = NOW + n * 300_000;
            visit(&db, &fake, &mut Schedule::default(), &host, true, now);
            let mut kinds: Vec<String> = db
                .remote_events(&host.key(), now, 10)
                .unwrap()
                .into_iter()
                .map(|row| row.kind)
                .collect();
            kinds.reverse();
            assert_eq!(db.get_unread_notifications().unwrap().len(), kinds.len());
            kinds
        };
        let down = || Err(anyhow::anyhow!("exit status 255: no route to host"));
        let none: [&str; 0] = [];

        assert_eq!(step(0, disk_probe(10)), none);
        assert_eq!(step(1, down()), none, "one failure raises nothing");
        assert_eq!(step(2, down()), ["host_unreachable"]);
        let stored = db.host_liveness(&host.key()).unwrap();
        assert_eq!(stored.last_seen_ms, Some(NOW));
        assert_eq!(stored.unreachable_since_ms(), Some(NOW + 300_000));
        assert!(stored.last_error.unwrap().contains("no route to host"));
        assert_eq!(step(3, down()), ["host_unreachable"], "more raise none");
        assert_eq!(step(4, down()), ["host_unreachable"]);

        let both = ["host_unreachable", "host_recovered"];
        assert_eq!(step(5, disk_probe(10)), both);
        assert_eq!(step(6, disk_probe(10)), both, "recovery is raised once");
        let messages: Vec<String> = db
            .get_unread_notifications()
            .unwrap()
            .into_iter()
            .map(|n| n.message)
            .collect();
        for want in [
            "ssh host builder-a is unreachable: the health probe could not run: \
             exit status 255: no route to host",
            "ssh host builder-a is reachable again after 20m",
        ] {
            assert!(messages.iter().any(|m| m == want), "{messages:?}");
        }
    }

    #[test]
    fn a_host_that_answers_without_a_sample_is_not_unreachable() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.env.insert("builder-a".into(), ssh_env("build-host-1"));
        let (host, _runner) = ssh_targets(&cfg).remove(0);
        for n in 0..3 {
            let fake = Fake::new(vec![Ok((127, String::new()))]);
            let now = NOW + n * 300_000;
            visit(&db, &fake, &mut Schedule::default(), &host, true, now);
        }
        assert!(db.get_unread_notifications().unwrap().is_empty());
        let stored = db.host_liveness(&host.key()).unwrap();
        assert_eq!(stored.last_seen_ms, Some(NOW + 600_000));
        assert_eq!(
            stored.last_error.as_deref(),
            Some("the health probe exited 127")
        );
    }

    #[test]
    fn an_added_hosts_binding_names_the_key_its_env_is_sampled_under() {
        let (_, mut added) =
            thegn_core::host_config::parse_host_target("me@build-host-1:2222", None).unwrap();
        added.ssh.jump_host = "example-host".into();
        let mut cfg = Config::default();
        thegn_core::host_config::merge_host_defs(&mut cfg, &[("box".into(), added)]);
        let (target, _) = ssh_targets(&cfg).remove(0);
        let binding = cfg.host_binding("box").unwrap();
        let thegn_core::host::Reach::Ssh(ssh) = &binding.reach else {
            panic!("an ssh reach");
        };
        assert_eq!(ssh_host_key(ssh), target.key());
    }

    #[test]
    fn a_disk_alert_that_could_not_be_written_is_raised_by_the_next_sample() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thegn.db");
        let db = Db::open_at(&path).unwrap();
        let sql = |text: &str| {
            rusqlite::Connection::open(&path)
                .unwrap()
                .execute_batch(text)
                .unwrap();
        };
        let mut cfg = Config::default();
        cfg.env.insert("builder-a".into(), ssh_env("build-host-1"));
        let (host, _runner) = ssh_targets(&cfg).remove(0);
        let fake = Fake::new(vec![disk_probe(91), disk_probe(92), disk_probe(93)]);
        let mut schedule = Schedule::default();

        // The notification is the last write of the crossing.
        sql("CREATE TRIGGER fail_alert BEFORE INSERT ON notifications \
             BEGIN SELECT RAISE(ABORT, 'fixture'); END;");
        assert!(matches!(
            visit(&db, &fake, &mut schedule, &host, true, NOW),
            Visit::ProbeFailed(_)
        ));
        assert_eq!(db.remote_health(&host.key()).unwrap(), None);
        let journal = || {
            db.remote_events(&host.key(), NOW + 900_000, 10)
                .unwrap()
                .len()
        };
        assert_eq!(journal(), 0);

        sql("DROP TRIGGER fail_alert;");
        let mut raised = Vec::new();
        for now in [NOW + 300_000, NOW + 600_000] {
            let Visit::Sampled(events) = visit(&db, &fake, &mut schedule, &host, true, now) else {
                panic!("expected a sample");
            };
            raised.push(events.len());
        }
        assert_eq!(raised, [1, 0]);
        assert_eq!(journal(), 1);
        assert_eq!(db.get_unread_notifications().unwrap().len(), 1);
    }

    #[test]
    fn a_filling_ssh_host_alerts_once_per_crossing() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.env.insert("builder-a".into(), ssh_env("build-host-1"));
        let (host, _runner) = ssh_targets(&cfg).remove(0);
        let percents = [85, 91, 92, 80, 91];
        let fake = Fake::new(percents.into_iter().map(disk_probe).collect());
        let raised: Vec<usize> = (0..percents.len())
            .map(|i| {
                // A new schedule each time: the crossing state must come from
                // the state DB, as it does after a thegn restart.
                let now = NOW + i as i64 * 300_000;
                match visit(&db, &fake, &mut Schedule::default(), &host, true, now) {
                    Visit::Sampled(events) => events.len(),
                    other => panic!("expected a sample, got {other:?}"),
                }
            })
            .collect();
        assert_eq!(raised, [0, 1, 0, 0, 1]);

        let alerts = db.get_unread_notifications().unwrap();
        assert_eq!(alerts.len(), 2);
        for alert in &alerts {
            assert_eq!(alert.kind, NotificationKind::ResourceAlert);
            assert_eq!(
                alert.message,
                "ssh host builder-a disk is 91% full (9.2 GB free)"
            );
        }
        let journal = db.remote_events(&host.key(), NOW + 1_500_000, 10).unwrap();
        assert_eq!(journal.len(), 2);
        assert!(journal.iter().all(|row| row.kind == "disk_pressure"));
        // A host reading is not filed under an empty worktree path.
        assert_eq!(remote_health::global().badge(""), None);
    }

    #[test]
    fn probe_allowed_never_wakes_a_cold_sandbox() {
        for (state, allowed) in [
            (Some("running"), true),
            (Some("Running"), true),
            (Some("warm"), false),
            (Some("cold"), false),
            (Some("stopped"), false),
            (Some("stopping"), false),
            (Some("suspended"), false),
            (None, false),
        ] {
            assert_eq!(probe_allowed(state), allowed, "{state:?}");
        }
    }

    #[test]
    fn failed_session_is_skipped_without_becoming_an_idle_sleep_clue() {
        let db = Db::open_memory().unwrap();
        let fake = Fake::new(vec![probe("boot-a", 1_000), probe("boot-b", 1_000)]);
        let mut schedule = Schedule::default();
        let running = target("running");
        assert!(matches!(
            visit(&db, &fake, &mut schedule, &running, true, NOW),
            Visit::Sampled(_)
        ));

        assert_eq!(
            visit(
                &db,
                &fake,
                &mut schedule,
                &target("failed"),
                true,
                NOW + 30_000
            ),
            Visit::Skipped
        );
        assert_eq!(*fake.calls.borrow(), 1);

        let Visit::Sampled(events) =
            visit(&db, &fake, &mut schedule, &running, true, NOW + 300_000)
        else {
            panic!("expected a sample");
        };
        assert_eq!(
            restart_warning("sandbox", &events).as_deref(),
            Some("sandbox restarted (cause unknown)")
        );
        assert_eq!(*fake.calls.borrow(), 2);
    }

    #[test]
    fn machine0_errored_vm_is_skipped_without_becoming_an_idle_sleep_clue() {
        let db = Db::open_memory().unwrap();
        let fake = Fake::new(vec![probe("boot-a", 1_000), probe("boot-b", 1_000)]);
        let mut schedule = Schedule::default();
        let running = Target {
            kind: TargetKind::Sandbox {
                provider: "machine0".into(),
            },
            ..target("running")
        };
        assert!(matches!(
            visit(&db, &fake, &mut schedule, &running, true, NOW),
            Visit::Sampled(_)
        ));

        let errored = Target {
            kind: TargetKind::Sandbox {
                provider: "machine0".into(),
            },
            ..target("errored")
        };
        assert_eq!(
            visit(&db, &fake, &mut schedule, &errored, true, NOW + 30_000),
            Visit::Skipped
        );
        assert_eq!(*fake.calls.borrow(), 1);

        let Visit::Sampled(events) =
            visit(&db, &fake, &mut schedule, &running, true, NOW + 300_000)
        else {
            panic!("expected a sample");
        };
        assert!(matches!(
            events.as_slice(),
            [HealthEvent::Restarted {
                cause: RestartCause::Unknown,
                ..
            }]
        ));
        assert_eq!(*fake.calls.borrow(), 2);
    }

    #[test]
    fn cadence_and_lifetime_tables() {
        assert_eq!(cadence(true), Duration::from_secs(300));
        assert_eq!(cadence(false), Duration::from_secs(300));
        assert_eq!(
            lifetime_left_secs(Some(NOW - 3_000_000), 3600, NOW),
            Some(600)
        );
        assert_eq!(
            lifetime_left_secs(Some(NOW - 4_000_000), 3600, NOW),
            Some(-400)
        );
        assert_eq!(lifetime_left_secs(None, 3600, NOW), None);
        assert_eq!(lifetime_left_secs(Some(NOW), 0, NOW), None);
    }

    #[test]
    fn attached_probe_policy_caps_steady_sampling_at_twelve_per_hour() {
        let db = Db::open_memory().unwrap();
        let fake = Fake::new((0..12).map(|_| probe("boot-a", 1_000)).collect());
        let mut schedule = Schedule::default();
        let t = target("running");
        for elapsed_secs in (0..3600).step_by(5) {
            let now_ms = NOW + (elapsed_secs as i64 * 1000);
            visit(&db, &fake, &mut schedule, &t, true, now_ms);
        }
        assert_eq!(*fake.calls.borrow(), 12);
    }

    #[test]
    fn schedule_throttles_and_backs_off() {
        let mut s = Schedule::default();
        assert!(s.due("k", NOW));
        s.sampled("k", NOW, ATTACHED_INTERVAL);
        assert!(!s.due("k", NOW + 299_000));
        assert!(s.due("k", NOW + 300_000));
        s.failed("k", NOW);
        assert!(!s.due("k", NOW + 299_000));
        assert!(s.due("k", NOW + 300_000));
        s.saw_cold("k");
        assert!(s.was_cold("k"));
        s.sampled("k", NOW, ATTACHED_INTERVAL);
        assert!(!s.was_cold("k"));
    }

    #[test]
    fn a_cold_sandbox_is_skipped_without_a_probe() {
        let db = Db::open_memory().unwrap();
        let fake = Fake::new(vec![]);
        let mut schedule = Schedule::default();
        let out = visit(&db, &fake, &mut schedule, &target("cold"), true, NOW);
        assert_eq!(out, Visit::Skipped);
        assert_eq!(*fake.calls.borrow(), 0);
        assert!(schedule.was_cold("sx/s1"));
        assert_eq!(db.remote_health("sx/s1").unwrap(), None);
    }

    #[test]
    fn a_reboot_after_pressure_is_journaled_and_notified_once() {
        let db = Db::open_memory().unwrap();
        let fake = Fake::new(vec![
            probe("boot-a", 3_800_000_000),
            probe("boot-b", 100_000_000),
            probe("boot-b", 100_000_000),
        ]);
        let mut schedule = Schedule::default();
        let t = target("running");
        assert_eq!(
            visit(&db, &fake, &mut schedule, &t, true, NOW),
            Visit::Sampled(vec![])
        );
        assert_eq!(
            visit(&db, &fake, &mut schedule, &t, true, NOW + 1_000),
            Visit::NotDue
        );
        let Visit::Sampled(events) = visit(&db, &fake, &mut schedule, &t, true, NOW + 300_000)
        else {
            panic!("expected a sample");
        };
        assert!(matches!(
            events.as_slice(),
            [HealthEvent::Restarted {
                cause: RestartCause::LikelyOutOfMemory { .. },
                ..
            }]
        ));
        assert_eq!(
            restart_warning("sprite", &events).as_deref(),
            Some(
                "sprite restarted: likely out of memory (3.8 GB of 4.0 GB used before the restart)"
            )
        );
        let journal = db.remote_events("sx/s1", NOW + 600_000, 10).unwrap();
        assert_eq!(journal.len(), 1);
        assert_eq!(journal[0].kind, "restart");
        let unread = db.get_unread_notifications().unwrap();
        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0].worktree_path, "/wt");
        assert!(unread[0].message.contains("likely out of memory"));
        // The same boot again raises nothing new.
        let Visit::Sampled(again) = visit(&db, &fake, &mut schedule, &t, true, NOW + 600_000)
        else {
            panic!("expected a sample");
        };
        assert!(again.is_empty());
        assert_eq!(db.get_unread_notifications().unwrap().len(), 1);
        assert_eq!(
            db.remote_events("sx/s1", NOW + 600_000, 10).unwrap().len(),
            1
        );
    }

    #[test]
    fn an_idle_sleep_between_samples_names_the_cause() {
        let db = Db::open_memory().unwrap();
        let fake = Fake::new(vec![probe("a", 1_000), probe("b", 1_000)]);
        let mut schedule = Schedule::default();
        visit(&db, &fake, &mut schedule, &target("running"), true, NOW);
        assert_eq!(
            visit(
                &db,
                &fake,
                &mut schedule,
                &target("cold"),
                true,
                NOW + 30_000
            ),
            Visit::Skipped
        );
        let Visit::Sampled(events) = visit(
            &db,
            &fake,
            &mut schedule,
            &target("running"),
            true,
            NOW + 300_000,
        ) else {
            panic!("expected a sample");
        };
        assert_eq!(
            restart_warning("sprite", &events).as_deref(),
            Some("sprite restarted: it slept while idle")
        );
    }

    #[test]
    fn a_failed_probe_stores_nothing_and_backs_off() {
        let db = Db::open_memory().unwrap();
        let fake = Fake::new(vec![
            Err(anyhow::anyhow!("timed out")),
            Ok((127, String::new())),
        ]);
        let mut schedule = Schedule::default();
        let t = target("running");
        let Visit::ProbeFailed(reason) = visit(&db, &fake, &mut schedule, &t, true, NOW) else {
            panic!("expected a failure");
        };
        assert!(reason.contains("timed out"));
        assert_eq!(db.remote_health("sx/s1").unwrap(), None);
        assert_eq!(
            visit(&db, &fake, &mut schedule, &t, true, NOW + 60_000),
            Visit::NotDue
        );
        let Visit::ProbeFailed(reason) = visit(&db, &fake, &mut schedule, &t, true, NOW + 300_000)
        else {
            panic!("expected a failure");
        };
        assert_eq!(reason, "the health probe exited 127");
    }

    #[test]
    fn flapping_probe_keeps_last_sample_until_recovery() {
        let db = Db::open_memory().unwrap();
        let fake = Fake::new(vec![
            Err(anyhow::anyhow!("timed out")),
            probe("boot-a", 1_000),
            Err(anyhow::anyhow!("connection reset")),
            probe("boot-b", 2_000),
        ]);
        let mut schedule = Schedule::default();
        let t = target("running");

        assert!(matches!(
            visit(&db, &fake, &mut schedule, &t, true, NOW),
            Visit::ProbeFailed(_)
        ));
        assert_eq!(db.remote_health("sx/s1").unwrap(), None);

        assert!(matches!(
            visit(&db, &fake, &mut schedule, &t, true, NOW + 300_000),
            Visit::Sampled(_)
        ));
        assert!(matches!(
            visit(&db, &fake, &mut schedule, &t, true, NOW + 600_000),
            Visit::ProbeFailed(_)
        ));
        let last_good = db.remote_health("sx/s1").unwrap().unwrap();
        assert_eq!(last_good.sample, Some(sample("boot-a", 1_000)));
        assert_eq!(last_good.prev_sample, None);

        assert!(matches!(
            visit(&db, &fake, &mut schedule, &t, true, NOW + 900_000),
            Visit::Sampled(_)
        ));
        let recovered = db.remote_health("sx/s1").unwrap().unwrap();
        assert_eq!(recovered.sample, Some(sample("boot-b", 2_000)));
        assert_eq!(recovered.prev_sample, Some(sample("boot-a", 1_000)));
        assert_eq!(*fake.calls.borrow(), 4);
    }

    #[test]
    fn sampler_recovery_updates_sidebar_badge_input() {
        let db = Db::open_memory().unwrap();
        let fake = Fake::new(vec![
            probe("boot-a", 3_800_000_000),
            probe("boot-b", 100_000_000),
            Err(anyhow::anyhow!("connection reset")),
            probe("boot-b", 100_000_000),
        ]);
        let mut schedule = Schedule::default();
        let mut t = target("running");
        t.worktree = "/remote-health-sampler-recovery-test".into();
        let cache = remote_health::global();
        cache.remove(&t.worktree);

        assert!(matches!(
            visit(&db, &fake, &mut schedule, &t, true, NOW),
            Visit::Sampled(_)
        ));
        assert!(matches!(
            visit(&db, &fake, &mut schedule, &t, true, NOW + 300_000),
            Visit::Sampled(_)
        ));
        assert_eq!(
            cache.badge(&t.worktree),
            Some((
                remote_health::HealthLevel::Warn,
                Some(
                    "sprite restarted: likely out of memory (3.8 GB of 4.0 GB used before the restart)"
                        .into()
                )
            ))
        );

        assert!(matches!(
            visit(&db, &fake, &mut schedule, &t, true, NOW + 600_000),
            Visit::ProbeFailed(_)
        ));
        assert_eq!(
            cache.badge(&t.worktree),
            Some((
                remote_health::HealthLevel::Unknown,
                Some("the health probe could not run: connection reset".into())
            ))
        );

        assert!(matches!(
            visit(&db, &fake, &mut schedule, &t, true, NOW + 900_000),
            Visit::Sampled(_)
        ));
        assert_eq!(
            cache.badge(&t.worktree),
            Some((remote_health::HealthLevel::Ok, None))
        );
        cache.remove(&t.worktree);
    }

    #[test]
    fn an_oom_kill_is_raised_and_a_nearly_expired_lifetime_once() {
        let db = Db::open_memory().unwrap();
        let oom = (
            0,
            "thegn-health v1\nboot_id a\noom Killed process 9 (rustc) anon-rss:3612672kB\n"
                .to_string(),
        );
        let fake = Fake::new(vec![Ok(oom.clone()), Ok(oom)]);
        let mut schedule = Schedule::default();
        let mut t = target("running");
        t.created_ms = Some(NOW - 3_000_000);
        t.max_lifetime_secs = 3600;
        let Visit::Sampled(events) = visit(&db, &fake, &mut schedule, &t, true, NOW) else {
            panic!("expected a sample");
        };
        assert!(matches!(events.as_slice(), [HealthEvent::OomKilled { .. }]));
        let messages: Vec<String> = db
            .get_unread_notifications()
            .unwrap()
            .into_iter()
            .map(|n| n.message)
            .collect();
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert!(messages.iter().any(|m| m.contains("kernel killed rustc")));
        assert!(
            messages
                .iter()
                .any(|m| m == "sprite reaches its maximum lifetime in 10m")
        );
        // The next visit re-reads the same log tail and the same lifetime.
        assert_eq!(
            visit(&db, &fake, &mut schedule, &t, true, NOW + 300_000),
            Visit::Sampled(vec![])
        );
        assert_eq!(db.get_unread_notifications().unwrap().len(), 2);
    }

    #[test]
    fn a_stream_end_probe_leaves_the_restart_to_the_sampler() {
        let db = Db::open_memory().unwrap();
        let fake = Fake::new(vec![
            probe("boot-a", 3_800_000_000),
            probe("boot-b", 100_000_000),
        ]);
        let mut schedule = Schedule::default();
        let t = target("running");
        assert_eq!(
            visit(&db, &fake, &mut schedule, &t, true, NOW),
            Visit::Sampled(vec![])
        );
        // The exec stream drops after a reboot: the hook explains it...
        let warning =
            classify_lost_stream(&db, "sprites", "sx", "s1", &sample("boot-b", 100_000_000));
        assert!(
            warning
                .as_deref()
                .is_some_and(|w| w.starts_with("sprite restarted")),
            "{warning:?}"
        );
        // ...without storing the sample, journaling or notifying anywhere.
        let stored = db.remote_health("sx/s1").unwrap().unwrap().sample.unwrap();
        assert_eq!(stored.boot_id.as_deref(), Some("boot-a"));
        assert!(
            db.remote_events("sx/s1", NOW + 600_000, 10)
                .unwrap()
                .is_empty()
        );
        assert!(db.get_unread_notifications().unwrap().is_empty());
        // The sampler's next visit raises the restart for the owning worktree.
        let Visit::Sampled(events) = visit(&db, &fake, &mut schedule, &t, true, NOW + 300_000)
        else {
            panic!("expected a sample");
        };
        assert!(matches!(events.as_slice(), [HealthEvent::Restarted { .. }]));
        let unread = db.get_unread_notifications().unwrap();
        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0].worktree_path, "/wt");
    }

    #[test]
    fn a_stream_end_probe_without_history_explains_nothing() {
        let db = Db::open_memory().unwrap();
        assert_eq!(
            classify_lost_stream(&db, "sprites", "sx", "s1", &sample("boot-b", 1)),
            None
        );
        assert_eq!(db.remote_health("sx/s1").unwrap(), None);
    }

    #[test]
    fn lifetime_warning_is_raised_once_when_ticks_straddle_the_expiry_minute() {
        let db = Db::open_memory().unwrap();
        let mut t = target("running");
        t.max_lifetime_secs = 3600;
        // Expiry sits 500 ms before a minute boundary: a tick whose
        // sub-second remainder is under 500 ms used to land in the earlier
        // minute and one at 500 ms or more in the later one.
        let boundary = NOW + 600_000;
        t.created_ms = Some(boundary - 500 - 3_600_000);
        assert!(raise_lifetime(&db, &t, NOW - 100).unwrap());
        assert!(!raise_lifetime(&db, &t, NOW + 300_000).unwrap());
        assert_eq!(db.get_unread_notifications().unwrap().len(), 1);
    }

    #[test]
    fn lifetime_warning_recognizes_legacy_source_without_suppressing_recreated_sandbox() {
        let db = Db::open_memory().unwrap();
        let mut t = target("running");
        t.max_lifetime_secs = 3600;
        let boundary = NOW + 600_000;
        t.created_ms = Some(boundary - 500 - 3_600_000);
        let legacy_minute = boundary / 60_000;
        db.put_notification(
            NotificationKind::ResourceAlert.as_str(),
            &format!("remote:{}:lifetime:{legacy_minute}", t.key()),
            "sprite reaches its maximum lifetime in 10m",
            &t.worktree,
        )
        .unwrap();
        db.add_remote_event(&t.key(), NOW, "lifetime", "{\"left_secs\":300}")
            .unwrap();

        assert!(!raise_lifetime(&db, &t, NOW + 300_000).unwrap());
        assert_eq!(db.get_unread_notifications().unwrap().len(), 1);
        assert_eq!(
            db.remote_events(&t.key(), NOW + 300_000, 10).unwrap().len(),
            1
        );

        t.created_ms = Some(t.created_ms.unwrap() + 120_000);
        assert!(raise_lifetime(&db, &t, NOW + 300_000).unwrap());
        assert_eq!(db.get_unread_notifications().unwrap().len(), 2);
        assert_eq!(
            db.remote_events(&t.key(), NOW + 300_000, 10).unwrap().len(),
            2
        );
    }

    #[test]
    fn restart_warning_ignores_other_events() {
        assert_eq!(
            restart_warning("sprite", &[HealthEvent::OomKilled { kills: Vec::new() }]),
            None
        );
    }
}
