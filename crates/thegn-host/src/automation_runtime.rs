//! Bounded off-loop automation evaluator and executor.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use thegn_core::automation::AutomationEvent;
use thegn_core::config::Config;
use thegn_core::store::{AutomationAdmission, AutomationStore, NewAutomationRun};
use tokio::sync::mpsc;

static SENDER: OnceLock<Mutex<Option<mpsc::Sender<AutomationEvent>>>> = OnceLock::new();
static PENDING: OnceLock<(Mutex<usize>, Condvar)> = OnceLock::new();
static RUNTIME_GENERATION: AtomicU64 = AtomicU64::new(0);
static RUNTIME_ADMISSION: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
/// Configured per-rule audit retention, kept current by `install` so the
/// overflow and reload-superseded audit writers prune to the same bound as
/// admitted runs even outside the runtime's event loop.
static AUDIT_RETENTION: OnceLock<AtomicUsize> = OnceLock::new();
/// Serialises the budget check with admission across concurrently processed
/// events (see `process_event`).
static BUDGET_ADMISSION: Mutex<()> = Mutex::new(());

fn audit_retention_slot() -> &'static AtomicUsize {
    AUDIT_RETENTION.get_or_init(|| {
        AtomicUsize::new(
            thegn_core::config_automations::AutomationsConfig::default().audit_retention_per_rule,
        )
    })
}

fn audit_retention() -> usize {
    audit_retention_slot().load(Ordering::Relaxed)
}

/// Serialize budget checks and durable spawn claims across event admission and
/// approved-proposal starts.
pub(crate) fn budget_admission_guard() -> std::sync::MutexGuard<'static, ()> {
    BUDGET_ADMISSION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
static SESSION_ORIGINS: OnceLock<
    Mutex<BTreeMap<String, thegn_core::automation::AutomationOrigin>>,
> = OnceLock::new();

pub fn register_session_origin(session: &str, origin: thegn_core::automation::AutomationOrigin) {
    SESSION_ORIGINS
        .get_or_init(Default::default)
        .lock()
        .expect("automation session origin lock")
        .insert(session.to_string(), origin);
}

pub fn clear_session_origin(session: &str) {
    if let Some(origins) = SESSION_ORIGINS.get() {
        origins
            .lock()
            .expect("automation session origin lock")
            .remove(session);
    }
}

/// Whether a session an automation run of `rule_id` opened is still live.
/// `register_session_origin` records each automation-opened session and the
/// session-exit path removes it, so this is the in-process view of "the
/// previous run is still going" (`SkipReason::PreviousRunLive`).
pub(crate) fn rule_has_live_session(rule_id: &str) -> bool {
    SESSION_ORIGINS.get().is_some_and(|origins| {
        origins
            .lock()
            .expect("automation session origin lock")
            .values()
            .any(|origin| origin.rule_id == rule_id)
    })
}

/// Ids of every live session an automation run opened (the kill switch's
/// view, `automations.halt`).
pub(crate) fn origin_session_ids() -> std::collections::BTreeSet<String> {
    SESSION_ORIGINS
        .get()
        .map_or_else(Default::default, |origins| {
            origins
                .lock()
                .expect("automation session origin lock")
                .keys()
                .cloned()
                .collect()
        })
}

pub(crate) fn session_origin(session: &str) -> Option<thegn_core::automation::AutomationOrigin> {
    SESSION_ORIGINS
        .get_or_init(Default::default)
        .lock()
        .expect("automation session origin lock")
        .get(session)
        .cloned()
}

fn take_session_origin(session: &str) -> Option<thegn_core::automation::AutomationOrigin> {
    SESSION_ORIGINS
        .get_or_init(Default::default)
        .lock()
        .expect("automation session origin lock")
        .remove(session)
}

pub fn install(cfg: &Config) {
    crate::automation_events::install_route_config(cfg);
    let effective = cfg.effective_automations();
    audit_retention_slot().store(effective.audit_retention_per_rule, Ordering::Relaxed);
    let slot = SENDER.get_or_init(|| Mutex::new(None));
    // Config-only gate (THE-2181): a configured Lead may author rules later,
    // so it arms the runtime even with no config rules. No DB read here.
    if !thegn_core::automation_authoring::runtime_armed(
        effective.enabled,
        // A repo overlay may enable autopilot even when the global policy is
        // off. Keep the runtime armed while automations are enabled so that
        // the tracker producer can submit that repo's synthesized rule; the
        // actual policy is still checked per event without startup I/O.
        effective.rules.len() + 1,
        crate::lead::enabled(cfg),
    ) {
        RUNTIME_GENERATION.fetch_add(1, Ordering::SeqCst);
        *slot.lock().expect("automation sender lock") = None;
        return;
    }
    let Ok(rules) = effective.compiled_rules() else {
        tracing::warn!(target: "thegn::automation", "invalid automation config; runtime disabled");
        RUNTIME_GENERATION.fetch_add(1, Ordering::SeqCst);
        *slot.lock().expect("automation sender lock") = None;
        return;
    };
    let (tx, rx) = mpsc::channel(effective.queue_capacity);
    let cfg = Arc::new(cfg.clone());
    let thread_cfg = effective.clone();
    let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(thread_cfg.max_concurrent.max(1))
        .max_blocking_threads(thread_cfg.max_concurrent.max(1).saturating_mul(2))
        .enable_all()
        .build()
    else {
        tracing::error!(target: "thegn::automation", "failed to build automation runtime");
        return;
    };
    let generation = RUNTIME_GENERATION.load(Ordering::SeqCst).saturating_add(1);
    let spawn = thegn_core::thread_name::try_spawn_named("thegn-automate", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
        rt.block_on(run(rx, cfg, rules, thread_cfg, generation));
    });
    match spawn {
        Ok(_) => {
            RUNTIME_GENERATION.store(generation, Ordering::SeqCst);
            *slot.lock().expect("automation sender lock") = Some(tx);
        }
        Err(error) => tracing::error!(
            target: "thegn::automation",
            %error,
            "failed to start automation runtime"
        ),
    }
}

pub fn submit(event: AutomationEvent) {
    let Some(slot) = SENDER.get() else { return };
    let Some(tx) = slot.lock().expect("automation sender lock").clone() else {
        return;
    };
    let _ = try_submit(&tx, event);
}

/// Receive what `submit` sends, in place of a running runtime.
#[cfg(test)]
pub(crate) fn capture_submissions() -> mpsc::Receiver<AutomationEvent> {
    let (tx, rx) = mpsc::channel(64);
    *SENDER
        .get_or_init(|| Mutex::new(None))
        .lock()
        .expect("automation sender lock") = Some(tx);
    rx
}

fn try_submit(
    tx: &mpsc::Sender<AutomationEvent>,
    event: AutomationEvent,
) -> Option<std::thread::JoinHandle<anyhow::Result<()>>> {
    pending_add();
    let (event, reason) = match tx.try_send(event) {
        Ok(()) => return None,
        Err(mpsc::error::TrySendError::Full(event)) => {
            tracing::warn!(
                target: "thegn::automation",
                outcome = "dropped",
                skip_reason = QUEUE_OVERFLOW,
                "automation event queue full"
            );
            (event, QUEUE_OVERFLOW)
        }
        // The runtime thread has exited: no `queue_capacity` would help, so
        // audit it distinctly and say so loudly.
        Err(mpsc::error::TrySendError::Closed(event)) => {
            tracing::error!(
                target: "thegn::automation",
                outcome = "dropped",
                skip_reason = RUNTIME_CLOSED,
                "automation runtime has exited; event dropped"
            );
            (event, RUNTIME_CLOSED)
        }
    };
    let audit = audit_dropped(event, reason);
    if audit.is_none() {
        pending_done();
    }
    audit
}

/// Skip reason of an event dropped because the bounded queue was full.
const QUEUE_OVERFLOW: &str = "queue_overflow";
/// Skip reason of an event dropped because the runtime's queue was closed
/// (the automation runtime thread has exited).
const RUNTIME_CLOSED: &str = "runtime_closed";

/// Bounded transient-producer handoff. A one-shot CLI calls this after it has
/// emitted, so successful exit means every accepted event reached a terminal
/// audit outcome.
pub fn drain(timeout: Duration) -> bool {
    let (lock, ready) = PENDING.get_or_init(|| (Mutex::new(0), Condvar::new()));
    let pending = lock.lock().expect("automation pending lock");
    let (pending, _) = ready
        .wait_timeout_while(pending, timeout, |count| *count != 0)
        .expect("automation pending wait");
    *pending == 0
}

fn pending_add() {
    let (lock, _) = PENDING.get_or_init(|| (Mutex::new(0), Condvar::new()));
    *lock.lock().expect("automation pending lock") += 1;
}

fn pending_done() {
    let (lock, ready) = PENDING.get_or_init(|| (Mutex::new(0), Condvar::new()));
    let mut count = lock.lock().expect("automation pending lock");
    *count = count.saturating_sub(1);
    if *count == 0 {
        ready.notify_all();
    }
}

fn audit_dropped(
    event: AutomationEvent,
    reason: &'static str,
) -> Option<std::thread::JoinHandle<anyhow::Result<()>>> {
    let retention = audit_retention();
    thegn_core::thread_name::try_spawn_named("thegn-auto-drop", move || -> anyhow::Result<()> {
        let result = (|| -> anyhow::Result<()> {
            let db = thegn_core::db::Db::open()?;
            audit_dropped_row(&db, event, reason, retention)
        })();
        if let Err(error) = &result {
            tracing::warn!(
                target: "thegn::automation",
                %error,
                outcome = "dropped",
                skip_reason = reason,
                "failed to persist dropped-event audit"
            );
        }
        pending_done();
        result
    })
    .ok()
}

fn audit_dropped_row(
    db: &thegn_core::db::Db,
    event: AutomationEvent,
    reason: &'static str,
    retention: usize,
) -> anyhow::Result<()> {
    let now = thegn_core::util::now();
    let id = db.start_automation_run(&NewAutomationRun {
        rule_id: "__queue__".into(),
        event_id: event.id,
        event_key: event.key.0,
        trigger_kind: event.kind.as_str().into(),
        event_summary: bounded(event.message.as_deref().unwrap_or_default()),
        action_cap: String::new(),
        action_summary: String::new(),
        started_at: now,
        autonomy: None,
    })?;
    db.finish_automation_run(id, "dropped", Some(reason), None, now)?;
    prune_audit_rows(db, retention);
    Ok(())
}

/// Retention prune for audit writers that run outside event admission, so
/// `__queue__` and `__reload__` bursts stay bounded even when no event
/// matches a rule. Best-effort: the audit row is the record, retention will
/// run again on the next write.
fn prune_audit_rows(db: &thegn_core::db::Db, retention: usize) {
    if let Err(error) = db.prune_automation_runs(retention) {
        tracing::warn!(
            target: "thegn::automation",
            %error,
            "failed to prune automation audit rows"
        );
    }
}

async fn run(
    mut rx: mpsc::Receiver<AutomationEvent>,
    cfg: Arc<Config>,
    rules: Vec<thegn_core::automation::AutomationRule>,
    settings: thegn_core::config_automations::AutomationsConfig,
    generation: u64,
) {
    let max_concurrent = settings.max_concurrent;
    run_bounded(&mut rx, max_concurrent, generation, move |event| {
        let cfg = Arc::clone(&cfg);
        let rules = rules.clone();
        let settings = settings.clone();
        async move {
            if let Err(error) = process_event(cfg, rules, settings, event).await {
                tracing::warn!(target: "thegn::automation", error = %error, outcome = "failed", "automation event processing failed");
            }
        }
    })
    .await;
}

/// Process events with at most `max_concurrent` in flight, and return only
/// once every spawned event has finished. The caller drops the runtime when
/// this returns (a config reload replaces the sender), and dropping a runtime
/// cancels its tasks: returning early would abandon in-flight actions with
/// their audit rows left `started` and the `drain` count never settled.
async fn run_bounded<F, Fut>(
    rx: &mut mpsc::Receiver<AutomationEvent>,
    max_concurrent: usize,
    generation: u64,
    handle: F,
) where
    F: Fn(AutomationEvent) -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let Some(_generation_permit) =
        Arc::clone(RUNTIME_ADMISSION.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(1))))
            .acquire_owned()
            .await
            .ok()
    else {
        return;
    };
    let semaphore = Arc::new(tokio::sync::Semaphore::new(max_concurrent));
    while let Some(event) = rx.recv().await {
        let Ok(permit) = Arc::clone(&semaphore).acquire_owned().await else {
            break;
        };
        if RUNTIME_GENERATION.load(Ordering::SeqCst) != generation {
            drop(permit);
            let result = match tokio::task::spawn_blocking(move || audit_superseded(event)).await {
                Ok(result) => result,
                Err(error) => Err(error.into()),
            };
            if let Err(error) = result {
                tracing::warn!(
                    target: "thegn::automation",
                    %error,
                    "failed to audit superseded automation event"
                );
            }
            pending_done();
            continue;
        }
        let work = handle(event);
        tokio::spawn(async move {
            let _permit = permit;
            work.await;
            pending_done();
        });
    }
    if let Ok(all) = u32::try_from(max_concurrent) {
        let _ = semaphore.acquire_many(all).await;
    }
}

/// Retire a buffered event from an older ruleset without dispatching it.
/// These events never acquired an execution slot, so a single event-level
/// audit row records their terminal outcome.
fn audit_superseded(event: AutomationEvent) -> anyhow::Result<()> {
    let db = thegn_core::db::Db::open()?;
    audit_superseded_row(&db, event, audit_retention())
}

fn audit_superseded_row(
    db: &thegn_core::db::Db,
    event: AutomationEvent,
    retention: usize,
) -> anyhow::Result<()> {
    let now = thegn_core::util::now();
    let run_id = db.start_automation_run(&NewAutomationRun {
        rule_id: "__reload__".into(),
        event_id: event.id,
        event_key: event.key.0,
        trigger_kind: event.kind.as_str().into(),
        event_summary: bounded(event.message.as_deref().unwrap_or_default()),
        action_cap: String::new(),
        action_summary: String::new(),
        started_at: now,
        autonomy: None,
    })?;
    db.finish_automation_run(run_id, "dropped", Some("superseded"), None, now)?;
    prune_audit_rows(db, retention);
    Ok(())
}

async fn process_event(
    cfg: Arc<Config>,
    rules: Vec<thegn_core::automation::AutomationRule>,
    settings: thegn_core::config_automations::AutomationsConfig,
    event: AutomationEvent,
) -> anyhow::Result<()> {
    let cfg_for_budget = Arc::clone(&cfg);
    let audit_retention_per_rule = settings.audit_retention_per_rule;
    // Read the headless capability on the caller's thread: it is a platform
    // property, and the test override is thread-local.
    let pickup_hold = crate::autopilot_driver::autopilot_pickup_hold();
    let (event, admissions) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let db = thegn_core::db::Db::open()?;
        let mut event = event;
        enrich_event(&db, &mut event);
        event
            .validate_required_facts()
            .map_err(anyhow::Error::msg)?;
        let mut rules = with_lead_rules(&db, rules);
        let now = thegn_core::util::now();
        let mut held_autopilot = None;
        if let Some(rule) = synthesized_autopilot_rule(&cfg_for_budget, &event) {
            if let Some(reason) = pickup_hold {
                let state = db
                    .automation_state(&rule.id)?
                    .map(|row| {
                        let mut state_map = thegn_core::automation::EvaluationState::new();
                        state_map.insert(
                            rule.id.clone(),
                            thegn_core::automation::RuleState {
                                enabled_override: row.enabled_override,
                                last_fired_at: row.last_fired_at,
                                recent_fires: row.recent_fires,
                                action_fires: row.action_fires,
                                once_keys: row.once_keys,
                            },
                        );
                        state_map
                    })
                    .unwrap_or_default();
                let eligible = thegn_core::automation::evaluate(
                    std::slice::from_ref(&rule),
                    &event,
                    &state,
                    now,
                )
                .iter()
                .any(|decision| {
                    matches!(
                        decision,
                        thegn_core::automation::EvaluationDecision::Planned(_)
                    )
                });
                if eligible {
                    held_autopilot = Some((rule.id.clone(), reason));
                }
            } else {
                rules.push(rule);
            }
        }
        let admissions = admit_matching(
            &db,
            rules,
            &event,
            now,
            audit_retention_per_rule,
            &|kind, pending| {
                crate::automation_budget::admit_with_pending(&db, &cfg_for_budget, kind, pending)
            },
        )?;
        if let Some((rule_id, reason)) = held_autopilot {
            let run_id = db.start_automation_run(&NewAutomationRun {
                rule_id,
                event_id: event.id.clone(),
                event_key: event.key.0.clone(),
                trigger_kind: event.kind.as_str().into(),
                event_summary: bounded(event.message.as_deref().unwrap_or_default()),
                action_cap: "autopilot.run".into(),
                action_summary: "headless capability hold".into(),
                started_at: now,
                autonomy: Some("review".into()),
            })?;
            db.finish_automation_run(run_id, "skipped", Some(&reason), None, now)?;
            db.prune_automation_runs(audit_retention_per_rule)?;
        }
        Ok((event, admissions))
    })
    .await??;

    let sink = LiveAdmissionSink {
        cfg,
        settings,
        event,
    };
    run_admissions(admissions, &sink).await;
    Ok(())
}

/// The per-admission effects of the `process_event` loop, injected so the
/// loop's failure handling is testable without a database or an executor.
trait AdmissionSink: Send + Sync {
    /// Run the action; always yields a terminal outcome (never `started`).
    fn execute(
        &self,
        action: thegn_core::automation::PlannedAction,
        run_id: i64,
    ) -> BoxFuture<'_, (&'static str, Option<String>)>;
    /// Write the run's terminal audit row.
    fn finish(
        &self,
        run_id: i64,
        outcome: &'static str,
        error: Option<String>,
    ) -> BoxFuture<'_, anyhow::Result<()>>;
    /// Publish the terminal audit result to the Lead feed after persistence.
    fn publish(&self, rule_id: &str, run_id: i64, outcome: &'static str);
    /// File the run's inbox notification (`automation` / `automation_failed`).
    fn notify(
        &self,
        action: thegn_core::automation::PlannedAction,
        run_id: i64,
        outcome: &'static str,
        error: Option<String>,
    ) -> BoxFuture<'_, anyhow::Result<()>>;
}

type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// Execute and finish every planned admission of one event. Each admission's
/// `started` row was written at admission, so a persistence failure on one
/// (database busy, say) is logged and the loop continues: returning early
/// would leave every later admission `started`, read as in flight for the
/// crash window (`skipped_live`).
async fn run_admissions(admissions: Vec<AutomationAdmission>, sink: &dyn AdmissionSink) {
    for admission in admissions {
        let AutomationAdmission::Planned { action, run_id } = admission else {
            continue;
        };
        let action = *action;
        tracing::info!(
            target: "thegn::automation",
            rule = %action.rule_id,
            event_key = %action.event_key.0,
            cap = %action.cap,
            run_id,
            outcome = "fired",
            "automation action dispatched"
        );
        let (outcome, error) = sink.execute(action.clone(), run_id).await;
        let persisted = match sink.finish(run_id, outcome, error.clone()).await {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(
                    target: "thegn::automation",
                    rule = %action.rule_id,
                    run_id,
                    outcome,
                    error = %format!("{error:#}"),
                    "failed to persist the automation run outcome"
                );
                false
            }
        };
        if persisted {
            sink.publish(&action.rule_id, run_id, outcome);
        }
        tracing::info!(
            target: "thegn::automation",
            rule = %action.rule_id,
            event_key = %action.event_key.0,
            cap = %action.cap,
            run_id,
            outcome,
            "automation action completed"
        );
        if outcome == "succeeded" && action.cap == "notify.push" {
            continue;
        }
        let rule = action.rule_id.clone();
        if let Err(error) = sink.notify(action, run_id, outcome, error).await {
            tracing::warn!(
                target: "thegn::automation",
                rule = %rule,
                run_id,
                outcome,
                error = %format!("{error:#}"),
                "failed to file the automation run notification"
            );
        }
    }
}

struct LiveAdmissionSink {
    cfg: Arc<Config>,
    settings: thegn_core::config_automations::AutomationsConfig,
    event: AutomationEvent,
}

impl AdmissionSink for LiveAdmissionSink {
    fn execute(
        &self,
        action: thegn_core::automation::PlannedAction,
        run_id: i64,
    ) -> BoxFuture<'_, (&'static str, Option<String>)> {
        Box::pin(async move {
            use futures::FutureExt as _;
            let timeout_secs = self.settings.action_timeout_secs;
            let result = std::panic::AssertUnwindSafe(tokio::time::timeout(
                Duration::from_secs(timeout_secs.saturating_add(5)),
                crate::automation_executor::execute(
                    Arc::clone(&self.cfg),
                    self.event.clone(),
                    action,
                    run_id,
                    timeout_secs,
                ),
            ))
            .catch_unwind()
            .await;
            match result {
                Ok(Ok(Ok(()))) => ("succeeded", None),
                Ok(Ok(Err(error)))
                    if error
                        .downcast_ref::<crate::automation_executor::ActionTimedOut>()
                        .is_some() =>
                {
                    ("timed_out", Some(bounded(&format!("{error:#}"))))
                }
                Ok(Ok(Err(error))) => ("failed", Some(bounded(&format!("{error:#}")))),
                Ok(Err(_)) => ("timed_out", Some(format!("deadline {timeout_secs}s"))),
                // The action could not run to an outcome: finish its row
                // `failed` rather than leave it `started`.
                Err(_) => ("failed", Some("action panicked".into())),
            }
        })
    }

    fn finish(
        &self,
        run_id: i64,
        outcome: &'static str,
        error: Option<String>,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        let retention = self.settings.audit_retention_per_rule;
        Box::pin(async move {
            tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                let db = thegn_core::db::Db::open()?;
                db.finish_automation_run(
                    run_id,
                    outcome,
                    None,
                    error.as_deref(),
                    thegn_core::util::now(),
                )?;
                let _ = db.prune_automation_runs(retention);
                Ok(())
            })
            .await?
        })
    }

    fn notify(
        &self,
        action: thegn_core::automation::PlannedAction,
        run_id: i64,
        outcome: &'static str,
        error: Option<String>,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        let worktree = self.event.worktree.clone().unwrap_or_default();
        let root_event_id = self
            .event
            .origin
            .as_ref()
            .map_or_else(|| self.event.id.clone(), |o| o.root_event_id.clone());
        Box::pin(async move {
            let rule_id = action.rule_id;
            let (kind, message) = if outcome == "succeeded" {
                ("automation", format!("{rule_id}: {} succeeded", action.cap))
            } else {
                (
                    "automation_failed",
                    bounded(&format!(
                        "{rule_id}: {}",
                        error.unwrap_or_else(|| outcome.into())
                    )),
                )
            };
            tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                let db = thegn_core::db::Db::open()?;
                crate::automation_events::emit_with_facts(
                    &db,
                    kind,
                    &format!("automation:{rule_id}"),
                    &message,
                    &worktree,
                    crate::automation_events::EventFacts {
                        origin: Some(thegn_core::automation::AutomationOrigin {
                            root_event_id,
                            rule_id,
                            run_id: run_id.to_string(),
                        }),
                        ..Default::default()
                    },
                )?;
                Ok(())
            })
            .await?
        })
    }

    fn publish(&self, rule_id: &str, run_id: i64, outcome: &'static str) {
        crate::daemon::lead_caps::feed::automation_run(rule_id, run_id, outcome);
    }
}

/// Build the repo's `[autopilot]` policy as the same `issue_matched` rule
/// consumed by every other intake. Keep the legacy eligibility predicate
/// exact: tracker assignee provenance, the configured status, and the exact
/// trigger-label spelling must all match.
fn synthesized_autopilot_rule(
    cfg: &Config,
    event: &thegn_core::automation::AutomationEvent,
) -> Option<thegn_core::automation::AutomationRule> {
    use thegn_core::automation::{
        ActionTemplate, AutomationEventKind, AutomationPredicate, AutomationRule,
    };
    use thegn_core::automation_autonomy::Autonomy;
    let repo = event.repo.as_deref()?;
    let repo_path = std::path::Path::new(repo);
    let repo_root =
        thegn_core::repo::main_worktree(repo_path).unwrap_or_else(|| repo_path.to_path_buf());
    let policy = cfg.repo_autopilot(&repo_root);
    let issue = event.issue.as_ref()?;
    if !policy.enabled
        || event.kind != AutomationEventKind::IssueMatched
        || !issue.assigned_to_me
        || issue.status != policy.pickup_status.as_str()
        || !issue
            .labels
            .iter()
            .any(|label| label == &policy.trigger_label)
    {
        return None;
    }
    Some(AutomationRule {
        id: crate::autopilot_driver::autopilot_rule_id(&repo_root),
        enabled: true,
        event: AutomationEventKind::IssueMatched,
        predicate: AutomationPredicate::default(),
        action: ActionTemplate {
            cap: "autopilot.run".into(),
            params: BTreeMap::new(),
        },
        debounce_secs: 0,
        idle_secs: None,
        once_per_key: true,
        max_per_hour: u16::MAX,
        max_action_per_hour: u16::MAX,
        schedule: None,
        autonomy: Autonomy::Review,
    })
}

/// Admission behind the kill switch (THE-2192). Paused: evaluate purely and
/// audit every would-be plan as `SkipReason::Paused` through the same audit
/// table admission writes skips to, persist no ledger transition, and admit
/// nothing, so no action executes. A resumed runtime therefore still sees an
/// event it skipped while paused as fresh (`once_per_key` was not consumed).
fn admit_unless_paused(
    db: &thegn_core::db::Db,
    rules: &[thegn_core::automation::AutomationRule],
    event: &AutomationEvent,
    now: i64,
) -> anyhow::Result<Vec<AutomationAdmission>> {
    if thegn_core::automation_control::paused_fail_closed(db) {
        let audited = db.audit_paused_automation_event(rules, event, now)?;
        if audited > 0 {
            tracing::info!(
                target: "thegn::automation",
                event_key = %event.key.0,
                audited,
                outcome = "paused",
                "automations paused; matching rules skipped"
            );
        }
        return Ok(Vec::new());
    }
    db.admit_automation_event(rules, event, now)
}

/// Budget, admit and prune one enriched event against the assembled rules.
/// An event no rule matches writes no audit row on any path (admission,
/// pause and budget audits all filter on `rule_matches_event`), so it skips
/// the process-wide budget lock, the `BEGIN IMMEDIATE` admission transaction
/// and the per-rule ledger reads: most daemon facts (session exits, activity,
/// notifications) match no rule. It still runs the retention prune outside
/// that lock so over-retention rows, aged spawn rows and lowered retention
/// settings stay bounded during unmatched traffic.
fn admit_matching(
    db: &thegn_core::db::Db,
    rules: Vec<thegn_core::automation::AutomationRule>,
    event: &AutomationEvent,
    now: i64,
    retention: usize,
    admit: &BudgetAdmit<'_>,
) -> anyhow::Result<Vec<AutomationAdmission>> {
    if !rules
        .iter()
        .any(|rule| thegn_core::automation::rule_matches_event(rule, event))
    {
        db.prune_automation_runs(retention)?;
        return Ok(Vec::new());
    }
    // One budget check per event, BEFORE admission, under a process-wide
    // lock held through admission: admission writes each planned run's
    // `started` row, which the next event's usage read counts, so two
    // events processed concurrently cannot both see the same free slot.
    let _admission = budget_admission_guard();
    let rules = refuse_over_budget(db, rules, event, now, admit)?;
    admit_and_prune(db, &rules, event, now, retention)
}

fn admit_and_prune(
    db: &thegn_core::db::Db,
    rules: &[thegn_core::automation::AutomationRule],
    event: &AutomationEvent,
    now: i64,
    retention: usize,
) -> anyhow::Result<Vec<AutomationAdmission>> {
    let admissions = admit_unless_paused(db, rules, event, now)?;
    db.prune_automation_runs(retention)?;
    Ok(admissions)
}

/// Which automation budget a planned action draws on (6e): a
/// `pipeline.start` above `propose` and `autopilot.run` start a lane;
/// `sessions.open` and `lead.wake` are sessions. Everything else is
/// unbudgeted.
pub(crate) fn budget_kind(
    cap: &str,
    autonomy: thegn_core::automation_autonomy::Autonomy,
) -> Option<thegn_core::automation_budget::SpawnKind> {
    use thegn_core::automation_autonomy::Autonomy;
    use thegn_core::automation_budget::SpawnKind;
    match cap.trim() {
        "pipeline.start" if autonomy != Autonomy::Propose => Some(SpawnKind::NewLane),
        // An autopilot run claims an issue and opens a lane (THE-2196).
        "autopilot.run" => Some(SpawnKind::NewLane),
        "sessions.open" | "lead.wake" => Some(SpawnKind::Session),
        _ => None,
    }
}

/// Hold every rule to the automation budgets (6e) BEFORE admission, like
/// the paused path: a rule whose action draws on a refused budget is audited
/// as `skipped` / `budget` with NO ledger transition (its `once_per_key` key
/// and rate-limit slots stay unspent) and is dropped from the rules admitted.
/// When any refusal was audited, the first of a UTC day also files one
/// `automation_budget` notification. `admit` is injected so the policy is
/// testable without a config; its second argument is the usage the rules
/// already kept for THIS event will add, so several budgeted rules on one
/// event cannot each take the same last slot. Returns the kept rules.
pub(crate) fn refuse_over_budget(
    db: &thegn_core::db::Db,
    rules: Vec<thegn_core::automation::AutomationRule>,
    event: &AutomationEvent,
    now: i64,
    admit: &BudgetAdmit<'_>,
) -> anyhow::Result<Vec<thegn_core::automation::AutomationRule>> {
    use thegn_core::automation_budget::{BudgetUsage, SpawnKind};
    let mut state = thegn_core::automation::EvaluationState::new();
    for rule in &rules {
        // An unreadable row must not abort the pass: the ledger check below
        // keeps that rule out of the budget and admission fails it closed.
        if let Ok(Some(row)) = db.automation_state(&rule.id) {
            state.insert(
                rule.id.clone(),
                thegn_core::automation::RuleState {
                    enabled_override: row.enabled_override,
                    last_fired_at: row.last_fired_at,
                    recent_fires: row.recent_fires,
                    action_fires: row.action_fires,
                    once_keys: row.once_keys,
                },
            );
        }
    }
    let eligible: std::collections::BTreeSet<String> =
        thegn_core::automation::evaluate(&rules, event, &state, now)
            .into_iter()
            .filter_map(|decision| match decision {
                thegn_core::automation::EvaluationDecision::Planned(action) => Some(action.rule_id),
                thegn_core::automation::EvaluationDecision::Skipped { .. } => None,
            })
            .collect();
    let mut pending = BudgetUsage::default();
    let mut refused = Vec::new();
    let mut kept = Vec::new();
    for rule in rules {
        if !eligible.contains(&rule.id) {
            kept.push(rule);
            continue;
        }
        let Some(kind) = budget_kind(&rule.action.cap, rule.autonomy) else {
            kept.push(rule);
            continue;
        };
        if !db.automation_rule_ledger_readable(&rule.id)? {
            // Admission will fail closed and audit this rule. It cannot spend
            // a reservation that would otherwise refuse a healthy rule.
            kept.push(rule);
            continue;
        }
        if admit(kind, &pending).is_err() {
            refused.push(rule);
            continue;
        }
        pending.spawns_24h = pending.spawns_24h.saturating_add(1);
        if kind == SpawnKind::NewLane {
            pending.active_lanes = pending.active_lanes.saturating_add(1);
        }
        kept.push(rule);
    }
    if refused.is_empty() {
        return Ok(kept);
    }
    let audited = db.audit_skipped_automation_event(
        &refused,
        event,
        now,
        thegn_core::automation::SkipReason::Budget,
    )?;
    if audited > 0 {
        tracing::info!(
            target: "thegn::automation",
            event_key = %event.key.0,
            audited,
            outcome = "skipped",
            skip_reason = "budget",
            "automation budget refused a spawn"
        );
        notify_budget_refusal(db, now);
    }
    Ok(kept)
}

/// The injected budget policy of `refuse_over_budget`: one spawn of a kind
/// on top of the usage this event's kept rules already add.
pub(crate) type BudgetAdmit<'a> = dyn Fn(
        thegn_core::automation_budget::SpawnKind,
        &thegn_core::automation_budget::BudgetUsage,
    ) -> Result<(), thegn_core::automation_budget::BudgetRefusal>
    + 'a;

/// File the once-a-day `automation_budget` notification. Best-effort: the
/// audit rows are the record; the notification only tells the owner (the
/// message is fixed per day, so `put_notification_once` dedupes on it).
fn notify_budget_refusal(db: &thegn_core::db::Db, now: i64) {
    use thegn_core::store::NotificationStore;
    let day = chrono::DateTime::from_timestamp(now, 0).map_or_else(
        || "unknown".to_string(),
        |at| at.format("%Y-%m-%d").to_string(),
    );
    if let Err(error) = db.put_notification_once(
        "automation_budget",
        &format!("budget:{day}"),
        &format!(
            "Automation budget reached on {day}: automation spawns are skipped (audited \
             `budget`) until usage falls ([automations] max_concurrent_lanes / max_spawns_per_day)"
        ),
        "",
    ) {
        tracing::warn!(target: "thegn::automation", %error, "failed to file the budget notification");
    }
}

/// The config rules plus the enabled, still-valid Lead-authored rules
/// (THE-2181). Every stored row is re-validated and `merge_rules` filters the
/// action allowlist again, so a stored rule can never reach `merge.add` or
/// `tools.run`. A DB error keeps the config rules only.
pub(crate) fn with_lead_rules(
    db: &thegn_core::db::Db,
    rules: Vec<thegn_core::automation::AutomationRule>,
) -> Vec<thegn_core::automation::AutomationRule> {
    use thegn_core::store::AutomationRuleStore;
    let rows = match db.lead_rules() {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(
                target: "thegn::automation",
                %error,
                "failed to read Lead-authored automation rules; using config rules only"
            );
            return rules;
        }
    };
    if rows.is_empty() {
        return rules;
    }
    let config_names: Vec<String> = rules.iter().map(|rule| rule.id.clone()).collect();
    // b155 (6c): rules the owner armed compile as LeadApproved.
    let armed = crate::automation_arming::armed_set(db, thegn_core::util::now_ms());
    let (lead, invalid) =
        thegn_core::automation_authoring::compile_lead_rows_armed(&rows, &config_names, &armed);
    for (rule, errors) in invalid {
        tracing::warn!(
            target: "thegn::automation",
            rule = %rule,
            errors = %errors.join("; "),
            "skipping an invalid Lead-authored automation rule"
        );
    }
    // Re-capped again here: only an armed pipeline.start keeps its level.
    thegn_core::automation_authoring::merge_rules_armed(rules, lead, &armed)
}

fn bounded(value: &str) -> String {
    value.chars().take(512).collect()
}

fn same_worktree(stored: &str, worktree: &str, resolved: Option<&str>) -> bool {
    stored == worktree
        || resolved.is_some_and(|resolved| {
            crate::monitor_pipeline::resolved_worktree(stored).as_deref() == Some(resolved)
        })
}

fn enrich_event(db: &thegn_core::db::Db, event: &mut AutomationEvent) {
    use thegn_core::store::{NotificationStore, WorkspaceStore};
    let Some(worktree) = event.worktree.as_deref() else {
        return;
    };
    let resolved = crate::monitor_pipeline::resolved_worktree(worktree);
    let row = db.worktrees().ok().and_then(|rows| {
        if let Some(exact) = rows.iter().find(|row| row.worktree == worktree) {
            Some(exact.clone())
        } else {
            let mut matches = rows.into_iter().filter(|row| {
                std::path::Path::new(&row.worktree).is_absolute()
                    && !thegn_core::remote::GitLoc::from_db(&row.worktree, Some(&row.location))
                        .is_remote()
                    && same_worktree(&row.worktree, worktree, resolved.as_deref())
            });
            let first = matches.next()?;
            if matches.all(|row| row.repo_root == first.repo_root) {
                Some(first)
            } else {
                tracing::debug!(
                    target: "thegn::automation",
                    worktree,
                    "worktree alias matches registry rows from multiple repositories"
                );
                None
            }
        }
    });
    if let Some(row) = row {
        if event.repo.is_none() {
            event.repo = Some(row.repo_root.clone());
        }
        if event.branch.is_none() && !row.branch.is_empty() {
            event.branch = Some(row.branch);
        }
        if event.workspace.is_none() {
            event.workspace = db.workspaces().ok().and_then(|rows| {
                rows.into_iter()
                    .find(|workspace| workspace.repo_path == row.repo_root)
                    .map(|workspace| workspace.name)
            });
        }
    }
    if event.agent_role.is_none() {
        event.agent_role = if let Some(session) = event.session_id.as_deref() {
            db.dispatch_by_session(session)
                .ok()
                .flatten()
                .filter(|dispatch| {
                    same_worktree(&dispatch.worktree_path, worktree, resolved.as_deref())
                })
                .and_then(|dispatch| dispatch.stage)
        } else {
            db.dispatch_for_worktree(worktree)
                .ok()
                .flatten()
                .or_else(|| {
                    resolved
                        .as_deref()
                        .filter(|resolved| *resolved != worktree)
                        .and_then(|resolved| db.dispatch_for_worktree(resolved).ok().flatten())
                })
                .and_then(|id| db.get_dispatch(id).ok().flatten())
                .and_then(|dispatch| dispatch.stage)
        };
    }
}

/// THE-2021: after the last daemon session of a provider-located worktree
/// exits, pull the sandbox's commits back once, on the blocking pool (never
/// the event task). Single-flight per worktree. The summary goes to
/// `thegn::git_audit`; a kept ref or a failure is also submitted as one
/// automation fact.
fn spawn_exit_pull_back(
    boot: &Arc<Config>,
    worktree: &str,
    session: &str,
    other_live_sessions: usize,
) {
    if other_live_sessions > 0 {
        return;
    }
    let boot = Arc::clone(boot);
    let worktree = worktree.to_string();
    let session = session.to_string();
    tokio::task::spawn_blocking(move || {
        let pulled = exit_pull_back_blocking(&boot, &worktree);
        // THE-4128: a timed-out `agent run` may have asked for a stop.
        let admitted = crate::config_startup::display();
        let cfg = admitted.as_deref().map_or(boot.as_ref(), |a| a.config());
        consume_stop_after_exit(cfg, &worktree, &session, pulled);
    });
}

/// THE-4128: the timed-out `agent run` asked for a stop once its session
/// exits. Claims the intent (compare-and-delete, so at most one consumer acts),
/// then parks the sandbox; the safety pull runs unless `pulled`. Returns whether
/// the intent was claimed. Blocking.
fn consume_stop_after_exit(cfg: &Config, worktree: &str, session: &str, pulled: bool) -> bool {
    let claimed = thegn_core::db::Db::open()
        .and_then(|db| crate::cmd::agent_spawn::claim_stop_after_exit(&db, worktree, session))
        .unwrap_or(false);
    if !claimed {
        return false;
    }
    let Some(target) = crate::cmd::agent_spawn::stop_target_blocking(cfg, worktree) else {
        return true;
    };
    if !crate::cmd::agent_spawn::should_stop_after_run(target.kind, false, 0, true) {
        return true;
    }
    match crate::cmd::agent_spawn::park_target_blocking(cfg, worktree, target, pulled) {
        Ok(()) => {
            tracing::info!(target: "thegn::git_audit", worktree = %worktree, "stopped sandbox after the timed-out run's session exited");
        }
        Err(error) => {
            tracing::warn!(target: "thegn::git_audit", worktree = %worktree, error = %format!("{error:#}"), "stop after timed-out run failed");
            crate::automation_events::submit_fact(
                thegn_core::automation::AutomationEventKind::Notification,
                format!("worktree:{worktree}:stop-after-exit"),
                Some(worktree.to_string()),
                Some(bounded(&format!(
                    "stop after timed-out run failed: {error:#}"
                ))),
                crate::automation_events::EventFacts::default(),
            );
        }
    }
    true
}

/// The blocking body of the session-exit pull-back. `true` only when a
/// provider pull-back completed.
fn exit_pull_back_blocking(boot: &Arc<Config>, worktree: &str) -> bool {
    let worktree = worktree.to_string();
    {
        use thegn_core::store::WorkspaceStore;
        let flight = crate::provider_git::try_begin_pull(&worktree);
        let location_is_provider = thegn_core::db::Db::open()
            .and_then(|db| db.location_for(&worktree))
            .is_ok_and(|stored| {
                crate::provider_git::is_provider_location(&worktree, stored.as_deref())
            });
        if !crate::provider_git::should_pull_on_exit(location_is_provider, 0, flight.is_none()) {
            return false;
        }
        // The currently admitted config (hot reloads included), else boot.
        let admitted = crate::config_startup::display();
        let cfg = admitted.as_deref().map_or(boot.as_ref(), |a| a.config());
        if crate::cmd::env::resolve_for(cfg, Some(worktree.clone()))
            .ok()
            .and_then(|env| cfg.env.get(&env.name).map(|e| e.provider.provider.clone()))
            .is_some_and(|p| !thegn_core::config::EnvProviderKind::of(&p).exit_pull_back_enabled())
        {
            tracing::debug!(target: "thegn::git_audit", worktree = %worktree, "session-exit pull-back skipped: provider is not resumed in the background; left to `thegn env pull`");
            return false;
        }
        let mut pulled = false;
        let notice = match crate::provider_git::pull_back_if_provider(cfg, &worktree) {
            Ok(None) => {
                pulled = true;
                None
            }
            Ok(Some(report)) => {
                pulled = true;
                tracing::info!(target: "thegn::git_audit", worktree = %worktree, summary = %report.summary(), "session-exit pull-back");
                match &report.outcome {
                    crate::provider_git::PullOutcome::Diverged { kept_ref, .. }
                    | crate::provider_git::PullOutcome::LocalDirty { kept_ref } => {
                        Some(format!("pull-back kept {kept_ref}: {}", report.summary()))
                    }
                    _ => None,
                }
            }
            Err(error) => {
                tracing::warn!(target: "thegn::git_audit", worktree = %worktree, error = %format!("{error:#}"), "session-exit pull-back failed");
                Some(format!("pull-back failed: {error:#}"))
            }
        };
        drop(flight);
        if let Some(notice) = notice {
            crate::automation_events::submit_fact(
                thegn_core::automation::AutomationEventKind::Notification,
                format!("worktree:{worktree}:pull-back"),
                Some(worktree.clone()),
                Some(bounded(&notice)),
                crate::automation_events::EventFacts::default(),
            );
        }
        pulled
    }
}

/// Lifecycle state used to reconcile a lagged event feed. Recent exits carry
/// authoritative facts from the daemon graveyard; an id in neither set may
/// still be in the launch window and must keep its automation origin.
#[derive(Clone, Debug, Default)]
pub struct SessionLifecycle {
    /// Sessions still present in the daemon's live table.
    pub live: std::collections::BTreeSet<String>,
    /// Recent exits retained in the daemon graveyard.
    pub exited: BTreeMap<String, SessionExitFacts>,
}

/// Authoritative facts retained for one recently exited session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionExitFacts {
    /// The PTY child's exit code, if available.
    pub code: Option<i32>,
    /// The worktree associated with the session at launch.
    pub worktree: Option<String>,
}

/// Asynchronous source of the daemon's session lifecycle state.
pub type LiveSessions = Arc<dyn Fn() -> BoxFuture<'static, SessionLifecycle> + Send + Sync>;

/// The subscriber's view of one session: worktree, error flag, last state.
type SessionView = (Option<String>, bool, String);

/// How long to wait before retrying lifecycle reads after a lag. Origins are
/// registered before PTY open, and exits are tombstoned before live-table
/// removal, so this separates a slow launch from a completed teardown.
const ORPHAN_ORIGIN_GRACE: Duration = Duration::from_secs(30);

/// How many frames after a lag reconcile a late `SessionExit` for a session
/// it already exited is still recognised (and ignored, not exited twice).
/// The actor emits the exit frame before leaving the session table, so that
/// frame may still sit in the broadcast when the live list is read; it is
/// delivered within the broadcast's capacity (1024) or lost to a new lag.
const RECONCILED_EXIT_HORIZON: u64 = 4096;

/// Sessions this subscriber already exited: the frame position and the
/// wall-clock Unix milliseconds at which it did so. The timestamp uses the
/// same clock the daemon buries and reads tombstones with, so retention can
/// follow the graveyard's expiry rule.
type ReconciledExits = BTreeMap<String, (u64, i64)>;

/// Forget an exited session only once both its late `SessionExit` frame can
/// no longer arrive (`RECONCILED_EXIT_HORIZON`) and its tombstone can no
/// longer be replayed by a lag reconcile. Tombstone expiry is measured on the
/// same Unix-millisecond clock as `thegn_core::graveyard`, including its
/// treatment of backward wall-clock skew as unexpired.
fn retain_reconciled(reconciled: &mut ReconciledExits, position: u64, now_ms: i64) {
    reconciled.retain(|_, (at, exited_ms)| {
        position.saturating_sub(*at) <= RECONCILED_EXIT_HORIZON
            || now_ms.saturating_sub(*exited_ms) <= crate::daemon::tombstone::TOMBSTONE_TTL_MS
    });
}

/// Recent exits and sessions whose lifecycle needs another read after the
/// orphan grace period.
#[derive(Debug, Default, PartialEq, Eq)]
struct LagReconcile {
    exited: Vec<(String, SessionExitFacts)>,
    recheck_sessions: std::collections::BTreeSet<String>,
}

fn reconcile_lagged(
    sessions: &BTreeMap<String, SessionView>,
    origins: &std::collections::BTreeSet<String>,
    lifecycle: &SessionLifecycle,
) -> LagReconcile {
    LagReconcile {
        exited: lifecycle
            .exited
            .iter()
            .map(|(session, facts)| (session.clone(), facts.clone()))
            .collect(),
        recheck_sessions: sessions
            .keys()
            .chain(origins.iter())
            .filter(|session| !lifecycle.exited.contains_key(*session))
            .cloned()
            .collect(),
    }
}

/// Drop a session whose exit is now handled from any pending orphan re-check
/// so its grace timer cannot run the same exit actions again.
fn clear_orphan_pending(
    orphan_check: &mut Option<(tokio::time::Instant, std::collections::BTreeSet<String>)>,
    session: &str,
) {
    let empty = if let Some((_, pending)) = orphan_check.as_mut() {
        pending.remove(session);
        pending.is_empty()
    } else {
        false
    };
    if empty {
        *orphan_check = None;
    }
}

/// Split a due orphan re-check into exits whose tombstones are now readable
/// and sessions that still need another read. A session already handled
/// through a lag reconcile or exit frame is dropped instead of exited twice.
fn resolve_orphans(
    pending: std::collections::BTreeSet<String>,
    lifecycle: &SessionLifecycle,
    reconciled: &ReconciledExits,
    sessions: &BTreeMap<String, SessionView>,
    origins: &std::collections::BTreeSet<String>,
) -> (
    Vec<(String, SessionExitFacts)>,
    std::collections::BTreeSet<String>,
) {
    let mut exited = Vec::new();
    let mut still_unresolved = std::collections::BTreeSet::new();
    for session in pending {
        if reconciled.contains_key(&session) {
            continue;
        }
        if let Some(facts) = lifecycle.exited.get(&session) {
            exited.push((session, facts.clone()));
        } else if lifecycle.live.contains(&session)
            || sessions.contains_key(&session)
            || origins.contains(&session)
        {
            still_unresolved.insert(session);
        }
    }
    (exited, still_unresolved)
}

/// One session exit, from its frame or authoritative daemon exit record.
fn on_session_exit(
    boot: &Arc<Config>,
    sessions: &mut BTreeMap<String, SessionView>,
    session: &str,
    code: Option<i32>,
    fallback_worktree: Option<String>,
) {
    let (mut worktree, error_was_active, final_state) =
        sessions
            .remove(session)
            .unwrap_or((None, false, String::new()));
    if worktree.is_none() {
        worktree = fallback_worktree;
    }
    if let Some(wt) = worktree.as_deref() {
        let others = sessions
            .values()
            .filter(|(other, _, _)| other.as_deref() == Some(wt))
            .count();
        spawn_exit_pull_back(boot, wt, session, others);
    }
    let origin = take_session_origin(session);
    let order = session_exit_fact_order(code, &final_state, error_was_active);
    if let Some(kind) = order.first() {
        crate::automation_events::submit_fact(
            *kind,
            format!("session:{session}:exit"),
            worktree.clone(),
            Some(format!(
                "session exited ({})",
                code.map_or_else(|| "unknown".into(), |c| c.to_string())
            )),
            crate::automation_events::EventFacts {
                session_id: Some(session.to_string()),
                origin: origin.clone(),
                ..Default::default()
            },
        );
    }
    // Every exit, whatever the role or final state.
    submit(thegn_core::automation::session_exited_event(
        session,
        worktree,
        code,
        origin,
        thegn_core::util::now(),
    ));
}

fn session_exit_fact_order(
    code: Option<i32>,
    final_state: &str,
    error_was_active: bool,
) -> Vec<thegn_core::automation::AutomationEventKind> {
    use thegn_core::automation::AutomationEventKind;
    let succeeded = code.unwrap_or(1) == 0;
    let mut order = Vec::with_capacity(2);
    if !((succeeded && final_state == "done") || (!succeeded && error_was_active)) {
        order.push(if succeeded {
            AutomationEventKind::AgentFinished
        } else {
            AutomationEventKind::AgentFailed
        });
    }
    order.push(AutomationEventKind::SessionExited);
    order
}

/// Subscribe once at the daemon service edge. Activity transitions are already
/// coalesced by `SessionActor`; this adapter never inspects PTY text. When the
/// bounded broadcast overruns (`Lagged`), the skipped frames may include
/// session exits, so the subscriber reconciles tracked sessions and recent
/// daemon exit records, then rechecks sessions whose exit may still be in
/// progress (THE-3415).
pub fn subscribe_daemon_events(
    mut rx: tokio::sync::broadcast::Receiver<Arc<thegn_core::control_wire::EventFrame>>,
    cfg: &Config,
    live_sessions: LiveSessions,
) {
    use thegn_core::automation::AutomationEventKind;
    use thegn_core::control_wire::EventFrame;
    use thegn_svc::control::SessionActivityEvent;

    let idle_rules: Vec<(String, u64)> = cfg
        .effective_automations()
        .compiled_rules()
        .unwrap_or_default()
        .into_iter()
        .filter(|rule| rule.enabled && rule.event == AutomationEventKind::WorktreeIdle)
        .filter_map(|rule| rule.idle_secs.map(|after| (rule.id, after)))
        .collect();
    let boot = Arc::new(cfg.clone());
    tokio::spawn(async move {
        let mut sessions = BTreeMap::<String, SessionView>::new();
        let mut idle_deadlines = BTreeMap::<
            (String, String),
            (
                tokio::time::Instant,
                Option<thegn_core::automation::AutomationOrigin>,
            ),
        >::new();
        // Frames seen or skipped so far, and the sessions a lag reconcile
        // exited (with the position and time it did so at).
        let mut position: u64 = 0;
        let mut reconciled = ReconciledExits::new();
        let mut orphan_check: Option<(tokio::time::Instant, std::collections::BTreeSet<String>)> =
            None;
        loop {
            let next_deadline = idle_deadlines
                .values()
                .map(|(deadline, _)| *deadline)
                .chain(orphan_check.as_ref().map(|(deadline, _)| *deadline))
                .min();
            tokio::select! {
                frame = rx.recv() => {
                    let frame = match frame {
                        Ok(frame) => frame,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                            position = position.saturating_add(missed);
                            // Origins first: one registered after this read
                            // cannot be mistaken for an orphan.
                            let origins = origin_session_ids();
                            let lifecycle = live_sessions().await;
                            let lag = reconcile_lagged(&sessions, &origins, &lifecycle);
                            tracing::warn!(
                                target: "thegn::automation",
                                missed,
                                exited = lag.exited.len(),
                                recheck_sessions = lag.recheck_sessions.len(),
                                "daemon event feed lagged; reconciling sessions from the live list"
                            );
                            for (session, facts) in lag.exited {
                                clear_orphan_pending(&mut orphan_check, &session);
                                if reconciled.contains_key(&session) {
                                    continue;
                                }
                                on_session_exit(
                                    &boot,
                                    &mut sessions,
                                    &session,
                                    facts.code,
                                    facts.worktree,
                                );
                                reconciled.insert(
                                    session,
                                    (position, thegn_core::util::now_ms()),
                                );
                            }
                            if !lag.recheck_sessions.is_empty() {
                                let deadline = tokio::time::Instant::now() + ORPHAN_ORIGIN_GRACE;
                                let (_, pending) = orphan_check.get_or_insert_with(|| (deadline, Default::default()));
                                pending.extend(lag.recheck_sessions);
                            }
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    };
                    position = position.saturating_add(1);
                    retain_reconciled(&mut reconciled, position, thegn_core::util::now_ms());
                    match frame.as_ref() {
                        EventFrame::Activity { json } => {
                            let Ok(activity) = serde_json::from_str::<SessionActivityEvent>(json) else { continue };
                            if reconciled.contains_key(&activity.session) {
                                continue;
                            }
                            let previous_error = sessions.get(&activity.session).is_some_and(|(_, error, _)| *error);
                            let origin = session_origin(&activity.session);
                            sessions.insert(activity.session.clone(), (activity.worktree.clone(), activity.error_active, activity.state.clone()));
                            let facts = crate::automation_events::EventFacts { session_id: Some(activity.session.clone()), origin: origin.clone(), ..Default::default() };
                            if activity.state == "blocked" {
                                crate::automation_events::submit_fact(AutomationEventKind::AgentNeedsYou, format!("session:{}:blocked:{}", activity.session, activity.since_ms), activity.worktree.clone(), activity.message.clone(), facts.clone());
                            }
                            if activity.state == "done" {
                                crate::automation_events::submit_fact(AutomationEventKind::AgentFinished, format!("session:{}:done:{}", activity.session, activity.since_ms), activity.worktree.clone(), activity.message.clone(), facts.clone());
                            }
                            if activity.error_active && !previous_error {
                                crate::automation_events::submit_fact(AutomationEventKind::AgentFailed, format!("session:{}:error:{}", activity.session, activity.since_ms), activity.worktree.clone(), activity.message.clone(), facts);
                            }
                            if let Some(worktree) = activity.worktree {
                                let elapsed_ms = thegn_core::util::now()
                                    .saturating_mul(1_000)
                                    .saturating_sub(activity.since_ms)
                                    .max(0) as u64;
                                for (rule_id, after) in &idle_rules {
                                    let remaining_ms = after.saturating_mul(1_000).saturating_sub(elapsed_ms);
                                    idle_deadlines.insert(
                                        (worktree.clone(), rule_id.clone()),
                                        (tokio::time::Instant::now() + Duration::from_millis(remaining_ms), origin.clone()),
                                    );
                                }
                            }
                        }
                        EventFrame::SessionExit { session, code } => {
                            clear_orphan_pending(&mut orphan_check, session);
                            // Already exited by a lag reconcile: the frame
                            // was still in the broadcast when it ran.
                            if reconciled.contains_key(session) {
                                continue;
                            }
                            on_session_exit(&boot, &mut sessions, session, *code, None);
                            reconciled.insert(
                                session.clone(),
                                (position, thegn_core::util::now_ms()),
                            );
                        }
                        _ => {}
                    }
                }
                _ = async {
                    if let Some(deadline) = next_deadline { tokio::time::sleep_until(deadline).await } else { std::future::pending::<()>().await }
                } => {
                    let now = tokio::time::Instant::now();
                    if let Some((_, pending)) = orphan_check.take_if(|(deadline, _)| *deadline <= now) {
                        let lifecycle = live_sessions().await;
                        let origins = origin_session_ids();
                        let (exited, still_unresolved) =
                            resolve_orphans(pending, &lifecycle, &reconciled, &sessions, &origins);
                        for (session, facts) in exited {
                            on_session_exit(
                                &boot,
                                &mut sessions,
                                &session,
                                facts.code,
                                facts.worktree,
                            );
                            reconciled.insert(
                                session,
                                (position, thegn_core::util::now_ms()),
                            );
                        }
                        if !still_unresolved.is_empty() {
                            orphan_check = Some((
                                now + ORPHAN_ORIGIN_GRACE,
                                still_unresolved,
                            ));
                        }
                    }
                    let due: Vec<(String, String)> = idle_deadlines.iter().filter(|(_, (deadline, _))| *deadline <= now).map(|(key, _)| key.clone()).collect();
                    for (worktree, rule_id) in due {
                        let origin = idle_deadlines.remove(&(worktree.clone(), rule_id.clone())).and_then(|(_, origin)| origin);
                        let occurred_at = thegn_core::util::now();
                        submit(AutomationEvent {
                            id: format!("worktree:{worktree}:idle:{rule_id}:{occurred_at}"),
                            occurred_at,
                            key: thegn_core::automation::EventKey(format!("worktree:{worktree}:idle:{rule_id}")),
                            kind: AutomationEventKind::WorktreeIdle,
                            target_rule: Some(rule_id),
                            workspace: None,
                            repo: None,
                            worktree: Some(worktree),
                            branch: None,
                            agent_role: None,
                            notification_kind: None,
                            priority: None,
                            source_ref: None,
                            message: None,
                            session_id: None,
                            pr_checks_passed: None,
                            pr_review_requested: None,
                            pr_merged: None,
                            origin,
                            issue: None,
                            exit_code: None,
                            inbox: None,
                        });
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    static ORIGIN_TEST_LOCK: Mutex<()> = Mutex::new(());
    use thegn_core::store::{AutomationStore, AutopilotStore, NotificationStore, WorkspaceStore};

    static RUNTIME_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn autopilot_fixture() -> AutomationEvent {
        serde_json::from_str(include_str!(
            "../../../test/fixtures/automation/autopilot_issue_matched.json"
        ))
        .expect("deterministic issue event fixture")
    }

    fn issue_rule(id: &str, cap: &str) -> thegn_core::automation::AutomationRule {
        thegn_core::automation::AutomationRule {
            id: id.into(),
            enabled: true,
            event: thegn_core::automation::AutomationEventKind::IssueMatched,
            predicate: thegn_core::automation::AutomationPredicate::default(),
            action: thegn_core::automation::ActionTemplate {
                cap: cap.into(),
                params: BTreeMap::new(),
            },
            debounce_secs: 0,
            idle_secs: None,
            once_per_key: false,
            max_per_hour: 30,
            max_action_per_hour: 30,
            schedule: None,
            autonomy: thegn_core::automation_autonomy::Autonomy::Review,
        }
    }

    /// THE-4128 consumer half: a recorded intent is claimed once, by its own
    /// session only. A non-remote worktree resolves no stop target, so no
    /// provider call runs; there is no fake provider hook to assert a single
    /// `suspend`, so this pins the claim-once / clear-intent contract.
    #[test]
    fn consume_stop_after_exit_claims_recorded_intent_once() {
        let _state = crate::testenv::IsolatedState::new();
        let db = thegn_core::db::Db::open().expect("open db");
        db.set_ui_state(
            crate::cmd::agent_spawn::STOP_AFTER_EXIT_SCOPE,
            "/wt/a",
            "s1",
        )
        .expect("record intent");
        let cfg = Config::default();
        assert!(
            !consume_stop_after_exit(&cfg, "/wt/a", "s2", true),
            "another session's exit must not claim the intent"
        );
        assert!(
            db.get_ui_state(crate::cmd::agent_spawn::STOP_AFTER_EXIT_SCOPE, "/wt/a")
                .expect("get")
                .is_some()
        );
        assert!(consume_stop_after_exit(&cfg, "/wt/a", "s1", true));
        assert!(
            db.get_ui_state(crate::cmd::agent_spawn::STOP_AFTER_EXIT_SCOPE, "/wt/a")
                .expect("get")
                .is_none()
        );
        assert!(
            !consume_stop_after_exit(&cfg, "/wt/a", "s1", true),
            "the intent has a single consumer"
        );
    }

    #[test]
    fn consume_stop_after_exit_without_intent_is_inert() {
        let _state = crate::testenv::IsolatedState::new();
        assert!(!consume_stop_after_exit(
            &Config::default(),
            "/wt/none",
            "s1",
            false
        ));
    }

    #[test]
    fn autopilot_rule_preserves_policy_and_review_ceiling() {
        let mut cfg = Config::default();
        cfg.autopilot.enabled = true;
        let event = autopilot_fixture();
        let rule = synthesized_autopilot_rule(&cfg, &event).expect("eligible fixture issue");
        assert_eq!(rule.id, "autopilot:autopilot-fixture");
        assert_eq!(rule.action.cap, "autopilot.run");
        assert_eq!(
            rule.autonomy,
            thegn_core::automation_autonomy::Autonomy::Review
        );
        assert!(rule.once_per_key);

        let mut changed = event.clone();
        changed.issue.as_mut().unwrap().labels[0] = "Agent-Ready".into();
        assert!(synthesized_autopilot_rule(&cfg, &changed).is_none());
        let mut unassigned = event;
        unassigned.issue.as_mut().unwrap().assigned_to_me = false;
        assert!(synthesized_autopilot_rule(&cfg, &unassigned).is_none());
    }

    #[test]
    fn autopilot_fixture_replay_after_restart_is_deduplicated() {
        let mut cfg = Config::default();
        cfg.autopilot.enabled = true;
        let event = autopilot_fixture();
        let rule = synthesized_autopilot_rule(&cfg, &event).expect("eligible fixture issue");
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("autopilot-fixture.db");
        {
            let db = thegn_core::db::Db::open_at(&path).unwrap();
            let pending_key = thegn_core::autopilot::AutopilotIssueKey::new(
                "linear",
                "fixture-account",
                "linear:fixture-pending",
            );
            db.claim_autopilot_slots(
                &pending_key,
                "/isolated/autopilot-fixture",
                1,
                1,
                false,
                1_700_000_000_000,
            )
            .unwrap();
            let planned = db
                .admit_automation_event(std::slice::from_ref(&rule), &event, 1_700_000_000)
                .unwrap();
            assert!(matches!(
                planned.as_slice(),
                [AutomationAdmission::Planned { .. }]
            ));
            let row = db.automation_runs(Some(&rule.id), 1).unwrap().remove(0);
            assert_eq!(row.autonomy.as_deref(), Some("review"));
        }
        let db = thegn_core::db::Db::open_at(&path).unwrap();
        let replay = db
            .admit_automation_event(std::slice::from_ref(&rule), &event, 1_700_000_001)
            .unwrap();
        assert!(matches!(
            replay.as_slice(),
            [AutomationAdmission::Skipped { .. }]
        ));
        let rows = db.automation_runs(Some(&rule.id), 10).unwrap();
        assert_eq!(
            rows.len(),
            2,
            "one scheduled run and one deduplicated replay"
        );
        assert_eq!(
            rows.iter().filter(|row| row.outcome == "started").count(),
            1
        );
        let pending = db
            .list_autopilot_runs("/isolated/autopilot-fixture", 10)
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].state,
            thegn_core::autopilot::AutopilotState::Claimed
        );
        let pending_key = thegn_core::autopilot::AutopilotIssueKey::new(
            "linear",
            "fixture-account",
            "linear:fixture-pending",
        );
        assert!(matches!(
            db.claim_autopilot_slots(
                &pending_key,
                "/isolated/autopilot-fixture",
                1,
                // Headroom above the first attempt, so the existing row reads as
                // an in-flight duplicate rather than an exhausted retry budget.
                2,
                false,
                1_700_000_000_001,
            )
            .unwrap(),
            thegn_core::store::ClaimOutcome::AlreadyClaimed
        ));
    }

    #[tokio::test]
    async fn unsupported_autopilot_rule_is_audited_before_admission_without_spending_state() {
        let _state = crate::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.autopilot.enabled = true;
        let mut event = autopilot_fixture();
        event.repo = Some(dir.path().to_string_lossy().into_owned());
        let rule_id = crate::autopilot_driver::autopilot_rule_id(dir.path());
        let db = thegn_core::db::Db::open().unwrap();
        let before_state = db.automation_state(&rule_id).unwrap();
        let before_claims = db
            .list_autopilot_runs(&event.repo.clone().unwrap(), 20)
            .unwrap();
        let before_budget = db
            .automation_budget_usage(thegn_core::util::now_ms())
            .unwrap();
        drop(db);

        let _unsupported = crate::agent_run::force_headless_unsupported();
        process_event(
            Arc::new(cfg),
            Vec::new(),
            thegn_core::config_automations::AutomationsConfig::default(),
            event.clone(),
        )
        .await
        .unwrap();

        let db = thegn_core::db::Db::open().unwrap();
        assert_eq!(db.automation_state(&rule_id).unwrap(), before_state);
        assert_eq!(
            db.list_autopilot_runs(&event.repo.clone().unwrap(), 20)
                .unwrap(),
            before_claims
        );
        assert_eq!(
            db.automation_budget_usage(thegn_core::util::now_ms())
                .unwrap(),
            before_budget
        );
        let audit = db.automation_runs(Some(&rule_id), 1).unwrap();
        assert_eq!(audit[0].outcome, "skipped");
        assert_eq!(
            audit[0].headless_capability_code,
            Some(thegn_core::agent_task::HeadlessCapabilityCode::UnsupportedHeadlessPlatform)
        );
        assert!(
            audit[0]
                .skip_reason
                .as_deref()
                .unwrap_or_default()
                .contains("autopilot pickup held")
        );
    }

    #[test]
    fn summaries_are_bounded() {
        assert_eq!(bounded(&"x".repeat(600)).len(), 512);
    }

    #[test]
    fn corrupt_lane_rule_does_not_reserve_the_last_budget_slot() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("automation.db");
        let db = thegn_core::db::Db::open_at(&path).unwrap();
        let bad = issue_rule("bad", "autopilot.run");
        let healthy = issue_rule("healthy", "autopilot.run");
        for rule in [&bad, &healthy] {
            db.put_automation_state(&thegn_core::store::AutomationStateRow {
                rule_id: rule.id.clone(),
                updated_at: 1_700_000_000,
                ..Default::default()
            })
            .unwrap();
        }
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE automation_state SET once_keys_json='not json' WHERE rule_id='bad'",
                [],
            )
            .unwrap();
        let event = autopilot_fixture();
        let now = event.occurred_at;
        let admit = |kind, pending: &thegn_core::automation_budget::BudgetUsage| {
            if kind == thegn_core::automation_budget::SpawnKind::NewLane
                && pending.active_lanes >= 1
            {
                Err(
                    thegn_core::automation_budget::BudgetRefusal::ConcurrentLanes {
                        limit: 1,
                        active: pending.active_lanes,
                    },
                )
            } else {
                Ok(())
            }
        };
        let budgeted = refuse_over_budget(&db, vec![bad, healthy], &event, now, &admit).unwrap();
        assert_eq!(budgeted.len(), 2, "corrupt rule must not reserve the slot");
        let admissions = admit_and_prune(&db, &budgeted, &event, now, 20).unwrap();
        assert_eq!(admissions.len(), 2);
        assert_eq!(
            db.automation_runs(Some("bad"), 1).unwrap()[0].outcome,
            "failed"
        );
        assert_eq!(
            db.automation_runs(Some("healthy"), 1).unwrap()[0].outcome,
            "started"
        );
    }

    /// Three finished, prunable audit rows for `rule_id`.
    fn seed_finished_runs(db: &thegn_core::db::Db, rule_id: &str) {
        for started_at in [100, 101, 102] {
            let run_id = db
                .start_automation_run(&NewAutomationRun {
                    rule_id: rule_id.into(),
                    event_id: format!("seed-{started_at}"),
                    event_key: format!("seed-{started_at}"),
                    trigger_kind: "issue_matched".into(),
                    event_summary: String::new(),
                    action_cap: String::new(),
                    action_summary: String::new(),
                    started_at,
                    autonomy: None,
                })
                .unwrap();
            db.finish_automation_run(run_id, "succeeded", None, None, started_at)
                .unwrap();
        }
    }

    /// HUNT2-perf-host-9: an event no rule matches skips the budget check and
    /// the budget/admission lock entirely. Holding the lock while the unmatched
    /// event runs proves the fast path never enters admission.
    #[test]
    fn unmatched_event_skips_budget_lock_and_admission() {
        let rule = issue_rule("a", "notify.push");
        let mut event = autopilot_fixture();
        event.kind = thegn_core::automation::AutomationEventKind::AgentFinished;
        assert!(!thegn_core::automation::rule_matches_event(&rule, &event));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let guard = budget_admission_guard();
        let handle = std::thread::spawn(move || {
            let db = thegn_core::db::Db::open_memory().unwrap();
            let budget_calls = std::cell::Cell::new(0_u32);
            let admit = |_, _: &thegn_core::automation_budget::BudgetUsage| {
                budget_calls.set(budget_calls.get() + 1);
                Ok(())
            };
            started_tx.send(()).unwrap();
            let admissions =
                admit_matching(&db, vec![rule], &event, event.occurred_at, 1, &admit).unwrap();
            result_tx
                .send((admissions.len(), budget_calls.get()))
                .unwrap();
        });
        started_rx.recv().unwrap();
        let result = result_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("unmatched event must not wait for the budget/admission lock");
        assert_eq!(result, (0, 0));
        drop(guard);
        handle.join().unwrap();
    }

    /// Unmatched traffic still prunes over-retention rows to the configured
    /// bound, including finished spawn rows already aged past the 24 h budget
    /// window and a lowered retention setting.
    #[test]
    fn unmatched_event_prunes_retention() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        let rule = issue_rule("a", "notify.push");
        seed_finished_runs(&db, &rule.id);
        let mut event = autopilot_fixture();
        event.kind = thegn_core::automation::AutomationEventKind::AgentFinished;
        let admit = |_, _: &thegn_core::automation_budget::BudgetUsage| Ok(());
        let admissions =
            admit_matching(&db, vec![rule], &event, event.occurred_at, 1, &admit).unwrap();
        assert!(admissions.is_empty());
        let rows = db.automation_runs(Some("a"), 10).unwrap();
        assert_eq!(rows.len(), 1, "unmatched traffic still prunes to retention");
        assert_eq!(rows[0].started_at, 102, "the newest row is kept");

        for started_at in [100, 101, 102] {
            let run_id = db
                .start_automation_run(&NewAutomationRun {
                    rule_id: "spawn".into(),
                    event_id: format!("spawn-{started_at}"),
                    event_key: format!("spawn-{started_at}"),
                    trigger_kind: "issue_matched".into(),
                    event_summary: String::new(),
                    action_cap: "autopilot.run".into(),
                    action_summary: String::new(),
                    started_at,
                    autonomy: None,
                })
                .unwrap();
            db.finish_automation_run(run_id, "succeeded", None, None, started_at)
                .unwrap();
        }
        let mut event = autopilot_fixture();
        event.kind = thegn_core::automation::AutomationEventKind::AgentFinished;
        let rule = issue_rule("other", "notify.push");
        admit_matching(&db, vec![rule], &event, event.occurred_at, 1, &admit).unwrap();
        assert_eq!(
            db.automation_runs(Some("spawn"), 10).unwrap().len(),
            1,
            "finished spawn rows past the 24 h window are pruned"
        );
    }

    /// Overflow (`__queue__`) and reload-superseded (`__reload__`) audit rows
    /// are written outside event admission, so their writers prune to the
    /// configured per-rule retention themselves.
    #[test]
    fn overflow_and_superseded_audits_obey_retention() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        seed_finished_runs(&db, "__queue__");
        seed_finished_runs(&db, "__reload__");
        let mut event = autopilot_fixture();
        event.kind = thegn_core::automation::AutomationEventKind::AgentFinished;
        audit_dropped_row(&db, event.clone(), QUEUE_OVERFLOW, 2).unwrap();
        audit_superseded_row(&db, event, 2).unwrap();
        let queue_rows = db.automation_runs(Some("__queue__"), 10).unwrap();
        assert_eq!(queue_rows.len(), 2);
        assert_eq!(queue_rows[0].outcome, "dropped");
        assert_eq!(queue_rows[0].skip_reason.as_deref(), Some(QUEUE_OVERFLOW));
        let reload_rows = db.automation_runs(Some("__reload__"), 10).unwrap();
        assert_eq!(reload_rows.len(), 2);
        assert_eq!(reload_rows[0].outcome, "dropped");
        assert_eq!(reload_rows[0].skip_reason.as_deref(), Some("superseded"));
    }

    #[test]
    fn matched_event_still_admits_and_prunes() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        let rule = issue_rule("a", "notify.push");
        seed_finished_runs(&db, &rule.id);
        let event = autopilot_fixture();
        let admit = |_, _: &thegn_core::automation_budget::BudgetUsage| Ok(());
        let admissions =
            admit_matching(&db, vec![rule], &event, event.occurred_at, 1, &admit).unwrap();
        assert!(matches!(
            admissions.as_slice(),
            [AutomationAdmission::Planned { .. }]
        ));
        let rows = db.automation_runs(Some("a"), 10).unwrap();
        assert_eq!(rows.len(), 1, "retention 1 keeps only the new run");
        assert_eq!(rows[0].outcome, "started");
    }

    #[test]
    fn corrupt_ledger_audits_obey_configured_retention_without_plans() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("automation.db");
        let db = thegn_core::db::Db::open_at(&path).unwrap();
        let rule = issue_rule("bad", "notify.push");
        db.put_automation_state(&thegn_core::store::AutomationStateRow {
            rule_id: rule.id.clone(),
            updated_at: 1_700_000_000,
            ..Default::default()
        })
        .unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE automation_state SET once_keys_json='not json' WHERE rule_id='bad'",
                [],
            )
            .unwrap();
        for index in 0..5 {
            let mut event = autopilot_fixture();
            event.id = format!("corrupt-event-{index}");
            event.key = thegn_core::automation::EventKey(event.id.clone());
            admit_and_prune(
                &db,
                std::slice::from_ref(&rule),
                &event,
                event.occurred_at,
                2,
            )
            .unwrap();
        }
        let rows = db.automation_runs(Some("bad"), 20).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.outcome == "failed"));
    }

    #[test]
    fn daemon_session_fact_is_enriched_from_workspace_and_dispatch_records() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_workspace("/repo", "product", "repo").unwrap();
        db.put_worktree("product/feature", "/repo", "/wt", "tg/feature", None, None)
            .unwrap();
        db.put_agent_dispatch(thegn_core::issue::NewDispatch {
            issue_id: "THE-21",
            worktree_path: "/wt",
            agent_name: "codex",
            stage: Some("code"),
            parent_id: None,
            session_id: Some("session-1"),
            artifact_path: None,
            chunk_path: None,
        })
        .unwrap();
        let mut event = AutomationEvent {
            id: "session-1:done".into(),
            occurred_at: 1,
            key: thegn_core::automation::EventKey("session-1:done".into()),
            kind: thegn_core::automation::AutomationEventKind::AgentFinished,
            target_rule: None,
            workspace: None,
            repo: None,
            worktree: Some("/wt".into()),
            branch: None,
            agent_role: None,
            notification_kind: None,
            priority: None,
            source_ref: None,
            message: None,
            session_id: Some("session-1".into()),
            pr_checks_passed: None,
            pr_review_requested: None,
            pr_merged: None,
            origin: None,
            issue: None,
            exit_code: None,
            inbox: None,
        };
        enrich_event(&db, &mut event);
        assert_eq!(event.workspace.as_deref(), Some("product"));
        assert_eq!(event.repo.as_deref(), Some("/repo"));
        assert_eq!(event.branch.as_deref(), Some("tg/feature"));
        assert_eq!(event.agent_role.as_deref(), Some("code"));
    }

    fn event_for_dispatch(worktree: &str, session_id: Option<&str>) -> AutomationEvent {
        let id = "dispatch-event";
        AutomationEvent {
            id: id.into(),
            occurred_at: 1,
            key: thegn_core::automation::EventKey(id.into()),
            kind: thegn_core::automation::AutomationEventKind::AgentFinished,
            target_rule: None,
            workspace: None,
            repo: None,
            worktree: Some(worktree.into()),
            branch: None,
            agent_role: None,
            notification_kind: None,
            priority: None,
            source_ref: None,
            message: None,
            session_id: session_id.map(str::to_owned),
            pr_checks_passed: None,
            pr_review_requested: None,
            pr_merged: None,
            origin: None,
            issue: None,
            exit_code: None,
            inbox: None,
        }
    }

    fn put_dispatch(db: &thegn_core::db::Db, worktree: &str, session_id: &str, stage: &str) -> i64 {
        db.put_agent_dispatch(thegn_core::issue::NewDispatch {
            issue_id: "THE-259",
            worktree_path: worktree,
            agent_name: "codex",
            stage: Some(stage),
            parent_id: None,
            session_id: Some(session_id),
            artifact_path: None,
            chunk_path: None,
        })
        .unwrap()
    }

    #[test]
    fn worktree_enrichment_matches_a_registered_worktree_through_a_symlink_alias() {
        let temp = thegn_core::testenv::symlinked_tempdir();
        if temp.path() == temp.real_path() {
            return;
        }
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_workspace("/repo", "product", "repo").unwrap();
        db.put_worktree(
            "product/feature",
            "/repo",
            &temp.real_path().display().to_string(),
            "tg/feature",
            None,
            None,
        )
        .unwrap();

        let mut event = event_for_dispatch(&temp.path().display().to_string(), None);
        enrich_event(&db, &mut event);
        assert_eq!(event.workspace.as_deref(), Some("product"));
        assert_eq!(event.repo.as_deref(), Some("/repo"));
        assert_eq!(event.branch.as_deref(), Some("tg/feature"));
    }

    #[test]
    fn worktree_enrichment_does_not_resolve_remote_registry_paths_locally() {
        let temp = thegn_core::testenv::symlinked_tempdir();
        if temp.path() == temp.real_path() {
            return;
        }
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_workspace("/repo", "product", "repo").unwrap();
        let remote_location = thegn_core::remote::GitLoc::remote_db_string(
            "example.invalid",
            22,
            false,
            &temp.real_path().display().to_string(),
        );
        db.put_worktree(
            "product/remote",
            "/repo",
            &temp.real_path().display().to_string(),
            "tg/remote",
            Some(&remote_location),
            None,
        )
        .unwrap();

        let mut event = event_for_dispatch(&temp.path().display().to_string(), None);
        enrich_event(&db, &mut event);
        assert_eq!(event.repo, None);
        assert_eq!(event.branch, None);
        assert_eq!(event.workspace, None);
    }

    #[test]
    fn session_dispatch_enrichment_accepts_its_row_under_an_alias_spelling() {
        let temp = thegn_core::testenv::symlinked_tempdir();
        if temp.path() == temp.real_path() {
            return;
        }
        let db = thegn_core::db::Db::open_memory().unwrap();
        put_dispatch(
            &db,
            &temp.real_path().display().to_string(),
            "s-alias",
            "code",
        );

        let mut event = event_for_dispatch(&temp.path().display().to_string(), Some("s-alias"));
        enrich_event(&db, &mut event);
        assert_eq!(event.agent_role.as_deref(), Some("code"));
    }

    #[test]
    fn worktree_dispatch_enrichment_falls_back_to_the_resolved_path() {
        let temp = thegn_core::testenv::symlinked_tempdir();
        if temp.path() == temp.real_path() {
            return;
        }
        let db = thegn_core::db::Db::open_memory().unwrap();
        put_dispatch(
            &db,
            &temp.real_path().display().to_string(),
            "s-any",
            "review",
        );

        let mut event = event_for_dispatch(&temp.path().display().to_string(), None);
        enrich_event(&db, &mut event);
        assert_eq!(event.agent_role.as_deref(), Some("review"));
    }

    #[test]
    fn session_dispatch_enrichment_rejects_an_alias_of_another_worktree() {
        let a = thegn_core::testenv::symlinked_tempdir();
        let b = thegn_core::testenv::symlinked_tempdir();
        if a.path() == a.real_path() || b.path() == b.real_path() {
            return;
        }
        let db = thegn_core::db::Db::open_memory().unwrap();
        put_dispatch(&db, &b.real_path().display().to_string(), "s-x", "wrong");

        let mut event = event_for_dispatch(&a.path().display().to_string(), Some("s-x"));
        enrich_event(&db, &mut event);
        assert_eq!(event.agent_role, None);
    }

    #[test]
    fn ambiguous_alias_registry_match_enriches_nothing() {
        let temp = thegn_core::testenv::symlinked_tempdir();
        if temp.path() == temp.real_path() {
            return;
        }
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree(
            "t/one",
            "/repo-one",
            &temp.path().display().to_string(),
            "b1",
            None,
            None,
        )
        .unwrap();
        db.put_worktree(
            "t/two",
            "/repo-two",
            &temp.real_path().display().to_string(),
            "b2",
            None,
            None,
        )
        .unwrap();
        let event_path = format!("{}/.", temp.real_path().display());

        let mut event = event_for_dispatch(&event_path, None);
        enrich_event(&db, &mut event);
        assert_eq!(event.repo, None);
        assert_eq!(event.branch, None);
    }

    #[test]
    fn session_dispatch_enrichment_uses_its_row_instead_of_a_newer_worktree_row() {
        let dir = tempfile::tempdir().unwrap();
        let db = thegn_core::db::Db::open_at(&dir.path().join("automation.db")).unwrap();
        put_dispatch(&db, "/wt", "session-requested", "requested-stage");
        put_dispatch(&db, "/wt", "other-session", "newer-stage");

        let mut event = event_for_dispatch("/wt", Some("session-requested"));
        enrich_event(&db, &mut event);
        assert_eq!(event.agent_role.as_deref(), Some("requested-stage"));
    }

    #[test]
    fn session_dispatch_enrichment_rejects_a_session_row_in_another_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let db = thegn_core::db::Db::open_at(&dir.path().join("automation.db")).unwrap();
        put_dispatch(&db, "/wt", "session-requested", "older-stage");
        put_dispatch(&db, "/wt/other", "session-requested", "wrong-stage");

        let mut event = event_for_dispatch("/wt", Some("session-requested"));
        enrich_event(&db, &mut event);
        assert_eq!(event.agent_role, None);
    }

    #[test]
    fn lead_rules_merge_after_config_and_never_escalate() {
        use thegn_core::config_automations::{AutomationActionConfig, AutomationRuleConfig};
        use thegn_core::store::AutomationRuleStore;
        let rule = |name: &str, cap: &str, field: &str| {
            let mut then = AutomationActionConfig {
                cap: cap.into(),
                ..AutomationActionConfig::default()
            };
            match field {
                "body" => then.body = Some("done".into()),
                "name" => then.name = Some("deploy".into()),
                _ => {}
            }
            AutomationRuleConfig {
                name: name.into(),
                when: "agent_finished".into(),
                then,
                ..AutomationRuleConfig::default()
            }
        };
        let config = vec![
            thegn_core::config_automations::compile_one(&rule("cfg", "tools.run", "name")).unwrap(),
        ];
        let db = thegn_core::db::Db::open_memory().unwrap();
        assert_eq!(with_lead_rules(&db, config.clone()), config);
        for (id, cap, field) in [
            ("lead:ok", "notify.push", "body"),
            ("lead:tool", "tools.run", "name"),
            ("lead:merge", "merge.add", ""),
        ] {
            let body = serde_json::to_string(&rule(id, cap, field)).unwrap();
            db.put_lead_rule(id, &body, "lead", 1).unwrap();
        }
        let merged = with_lead_rules(&db, config.clone());
        let ids: Vec<&str> = merged.iter().map(|rule| rule.id.as_str()).collect();
        assert_eq!(ids, ["cfg", "lead:ok"]);
        db.set_lead_rule_enabled("lead:ok", false).unwrap();
        assert_eq!(with_lead_rules(&db, config.clone()), config);
    }

    fn notify_rule(id: &str) -> thegn_core::automation::AutomationRule {
        thegn_core::automation::AutomationRule {
            id: id.into(),
            enabled: true,
            event: thegn_core::automation::AutomationEventKind::AgentFinished,
            predicate: thegn_core::automation::AutomationPredicate::default(),
            action: thegn_core::automation::ActionTemplate {
                cap: "notify.push".into(),
                params: BTreeMap::from([("body".into(), "done".into())]),
            },
            debounce_secs: 0,
            idle_secs: None,
            once_per_key: true,
            max_per_hour: 30,
            max_action_per_hour: 30,
            schedule: None,
            autonomy: thegn_core::automation_autonomy::Autonomy::Review,
        }
    }

    #[test]
    fn a_paused_runtime_admits_nothing_and_audits_paused() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        let rules = vec![notify_rule("r")];
        let event = event_for_dispatch("/wt", None);
        thegn_core::automation_control::set_paused(&db, true).unwrap();
        let admitted = admit_unless_paused(&db, &rules, &event, 100).unwrap();
        assert!(admitted.is_empty(), "{admitted:?}");
        let rows = db.automation_runs(Some("r"), 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].outcome, "skipped");
        assert_eq!(rows[0].skip_reason.as_deref(), Some("paused"));

        thegn_core::automation_control::set_paused(&db, false).unwrap();
        let admitted = admit_unless_paused(&db, &rules, &event, 101).unwrap();
        assert!(matches!(
            admitted.as_slice(),
            [AutomationAdmission::Planned { .. }]
        ));
    }

    #[test]
    fn budget_kind_table() {
        use thegn_core::automation_autonomy::Autonomy::{Merge, Propose, Review};
        use thegn_core::automation_budget::SpawnKind;
        assert_eq!(
            budget_kind("pipeline.start", Review),
            Some(SpawnKind::NewLane)
        );
        assert_eq!(
            budget_kind("pipeline.start", Merge),
            Some(SpawnKind::NewLane)
        );
        assert_eq!(
            budget_kind("pipeline.start", Propose),
            None,
            "propose spawns nothing"
        );
        assert_eq!(
            budget_kind("sessions.open", Review),
            Some(SpawnKind::Session)
        );
        assert_eq!(budget_kind("lead.wake", Propose), Some(SpawnKind::Session));
        assert_eq!(
            budget_kind("autopilot.run", Review),
            Some(SpawnKind::NewLane)
        );
        assert_eq!(budget_kind("notify.push", Merge), None);
    }

    #[test]
    fn a_budget_refusal_is_audited_budget_and_notifies_once_a_day() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        let mut session = notify_rule("s");
        session.action.cap = "sessions.open".into();
        let rules = vec![session, notify_rule("n")];
        let event = event_for_dispatch("/wt", None);
        let refuse = |_kind: thegn_core::automation_budget::SpawnKind,
                      _pending: &thegn_core::automation_budget::BudgetUsage|
         -> Result<(), thegn_core::automation_budget::BudgetRefusal> {
            Err(thegn_core::automation_budget::BudgetRefusal::SpawnsPerDay {
                limit: 12,
                used: 12,
            })
        };
        let now = 1_763_337_600; // 2025-11-17T00:00:00Z
        let state_before = db.automation_state("s").unwrap();
        let kept = refuse_over_budget(&db, rules.clone(), &event, now, &refuse).unwrap();
        // The notify rule is unbudgeted and kept; the session rule is refused.
        let ids: Vec<&str> = kept.iter().map(|rule| rule.id.as_str()).collect();
        assert_eq!(ids, ["n"]);
        let rows = db.automation_runs(Some("s"), 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].outcome, "skipped");
        assert_eq!(rows[0].skip_reason.as_deref(), Some("budget"));
        // The refusal persisted no ledger transition: the once-per-key key
        // and the rate-limit slots are unspent.
        assert_eq!(db.automation_state("s").unwrap(), state_before);
        // A second refusal the same day files no second notification.
        refuse_over_budget(&db, rules.clone(), &event, now + 60, &refuse).unwrap();
        assert_eq!(db.automation_state("s").unwrap(), state_before);
        let budget: Vec<_> = db
            .get_unread_notifications()
            .unwrap()
            .into_iter()
            .filter(|n| n.source_ref == "budget:2025-11-17")
            .collect();
        assert_eq!(budget.len(), 1, "{budget:?}");
        // An admitting budget keeps every rule, and the once-per-key session
        // rule is still fresh for this event after its earlier refusals.
        let kept =
            refuse_over_budget(&db, rules.clone(), &event, now + 120, &|_, _| Ok(())).unwrap();
        assert_eq!(kept, rules);
        let admitted = admit_unless_paused(&db, &kept, &event, now + 120).unwrap();
        let planned = admitted
            .iter()
            .filter(|a| matches!(a, AutomationAdmission::Planned { .. }))
            .count();
        assert_eq!(planned, 2, "{admitted:?}");
    }

    #[test]
    fn an_unmatched_rule_does_not_consume_provisional_spawn_budget() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        let mut unrelated = notify_rule("unrelated");
        unrelated.event = thegn_core::automation::AutomationEventKind::DiskLow;
        unrelated.action.cap = "sessions.open".into();
        let mut matching = notify_rule("matching");
        matching.action.cap = "sessions.open".into();
        let event = event_for_dispatch("/wt", None);
        let admit = |_kind: thegn_core::automation_budget::SpawnKind,
                     pending: &thegn_core::automation_budget::BudgetUsage|
         -> Result<(), thegn_core::automation_budget::BudgetRefusal> {
            if pending.spawns_24h == 0 {
                Ok(())
            } else {
                Err(thegn_core::automation_budget::BudgetRefusal::SpawnsPerDay {
                    limit: 1,
                    used: pending.spawns_24h,
                })
            }
        };
        let kept = refuse_over_budget(
            &db,
            vec![unrelated.clone(), matching.clone()],
            &event,
            100,
            &admit,
        )
        .unwrap();
        assert_eq!(kept, [unrelated, matching]);
        assert!(db.automation_runs(None, 10).unwrap().is_empty());
    }

    #[test]
    fn many_budgeted_rules_on_one_event_cannot_spawn_past_the_limit() {
        use thegn_core::automation_budget::{BudgetUsage, Budgets, SpawnKind, check};
        let db = thegn_core::db::Db::open_memory().unwrap();
        let rules: Vec<_> = ["a", "b", "c", "d"]
            .into_iter()
            .map(|id| {
                let mut rule = notify_rule(id);
                rule.action.cap = "sessions.open".into();
                rule
            })
            .collect();
        let event = event_for_dispatch("/wt", None);
        // Two spawns left in the day: base usage 10 of 12.
        let budgets = Budgets {
            max_concurrent_lanes: 2,
            max_spawns_per_day: 12,
        };
        let base = BudgetUsage {
            active_lanes: 0,
            all_lanes: 0,
            spawns_24h: 10,
        };
        let admit = |kind: SpawnKind, pending: &BudgetUsage| {
            let usage = BudgetUsage {
                active_lanes: base.active_lanes.saturating_add(pending.active_lanes),
                all_lanes: base.all_lanes,
                spawns_24h: base.spawns_24h.saturating_add(pending.spawns_24h),
            };
            check(&budgets, &usage, kind)
        };
        let kept = refuse_over_budget(&db, rules, &event, 1_763_337_600, &admit).unwrap();
        let ids: Vec<&str> = kept.iter().map(|rule| rule.id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        let skipped: Vec<String> = db
            .automation_runs(None, 10)
            .unwrap()
            .into_iter()
            .filter(|row| row.skip_reason.as_deref() == Some("budget"))
            .map(|row| row.rule_id)
            .collect();
        assert_eq!(skipped.len(), 2, "{skipped:?}");
    }

    #[test]
    fn live_session_tracking_is_per_rule() {
        let _origin_guard = ORIGIN_TEST_LOCK.lock().unwrap();
        let origin = |rule: &str| thegn_core::automation::AutomationOrigin {
            root_event_id: "root".into(),
            rule_id: rule.into(),
            run_id: "1".into(),
        };
        register_session_origin("live-test-session", origin("live-test-rule"));
        assert!(rule_has_live_session("live-test-rule"));
        assert!(!rule_has_live_session("live-test-other-rule"));
        clear_session_origin("live-test-session");
        assert!(!rule_has_live_session("live-test-rule"));
    }

    fn test_origin(rule: &str) -> thegn_core::automation::AutomationOrigin {
        thegn_core::automation::AutomationOrigin {
            root_event_id: "root".into(),
            rule_id: rule.into(),
            run_id: "1".into(),
        }
    }

    fn ids(values: &[&str]) -> std::collections::BTreeSet<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn lag_reconcile_recovers_tombstone_facts_and_untracked_exits() {
        let sessions: BTreeMap<String, SessionView> = [
            (
                "gone",
                (Some("/wt/a".to_string()), false, "busy".to_string()),
            ),
            ("live", (None, false, "idle".to_string())),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let lifecycle = SessionLifecycle {
            live: ids(&["live", "unseen-live"]),
            exited: [
                (
                    "gone".into(),
                    SessionExitFacts {
                        code: Some(7),
                        worktree: Some("/wt/a".into()),
                    },
                ),
                (
                    "untracked-exit".into(),
                    SessionExitFacts {
                        code: None,
                        worktree: Some("/wt/untracked".into()),
                    },
                ),
            ]
            .into_iter()
            .collect(),
        };
        let lag = reconcile_lagged(
            &sessions,
            &ids(&["gone", "live", "unseen-gone", "unseen-live"]),
            &lifecycle,
        );
        assert_eq!(lag.exited[0].0, "gone");
        assert_eq!(lag.exited[0].1.code, Some(7));
        assert_eq!(lag.exited[0].1.worktree.as_deref(), Some("/wt/a"));
        assert_eq!(lag.exited[1].0, "untracked-exit");
        assert_eq!(
            session_exit_fact_order(Some(0), "busy", false),
            vec![
                thegn_core::automation::AutomationEventKind::AgentFinished,
                thegn_core::automation::AutomationEventKind::SessionExited,
            ],
            "retained exits publish the agent result before session_exited"
        );
        assert_eq!(
            session_exit_fact_order(Some(9), "busy", false),
            vec![
                thegn_core::automation::AutomationEventKind::AgentFailed,
                thegn_core::automation::AutomationEventKind::SessionExited,
            ],
            "a lost failure exit retains its code and failure fact order"
        );
        assert_eq!(
            lag.recheck_sessions,
            ids(&["live", "unseen-gone", "unseen-live"])
        );
    }

    /// HUNT2-bug-host-9: an exit handled from its frame is still in the
    /// daemon graveyard for `TOMBSTONE_TTL_MS`. Forgetting it after only
    /// `RECONCILED_EXIT_HORIZON` frames let a later lag reconcile replay it,
    /// filing a second `session_exited` (without its automation origin) and a
    /// second pull-back. Retention follows the graveyard's wall clock rather
    /// than monotonic time, so backward skew keeps both alive together.
    #[tokio::test(start_paused = true)]
    async fn reconciled_exit_outlives_the_frame_horizon_while_its_tombstone_lives() {
        let ttl = crate::daemon::tombstone::TOMBSTONE_TTL_MS;
        let exited_at = 1_700_000_000_000_i64;
        let mut reconciled = ReconciledExits::new();
        reconciled.insert("busy-exit".into(), (10, exited_at));
        let far_frame = 10 + RECONCILED_EXIT_HORIZON + 1;

        retain_reconciled(&mut reconciled, far_frame, exited_at + 60_000);
        assert!(
            reconciled.contains_key("busy-exit"),
            "a tombstone a lag reconcile can still replay keeps the exit remembered"
        );

        // Wall clock rolls back five minutes, then eleven minutes of
        // monotonic time pass (more than the TTL): only six wall minutes
        // elapsed since the exit, and the graveyard still returns the
        // tombstone, so the dedup entry must stay too.
        tokio::time::advance(Duration::from_secs(11 * 60)).await;
        let wall = exited_at - 5 * 60_000 + 11 * 60_000;
        retain_reconciled(&mut reconciled, far_frame, wall);
        assert!(
            reconciled.contains_key("busy-exit"),
            "backward wall-clock skew keeps the dedup entry while the tombstone lives"
        );

        let near_frame = 10 + RECONCILED_EXIT_HORIZON;
        let past_ttl = exited_at + ttl + 1;
        retain_reconciled(&mut reconciled, near_frame, past_ttl);
        assert!(
            reconciled.contains_key("busy-exit"),
            "a late frame inside the horizon is still recognised"
        );

        retain_reconciled(&mut reconciled, far_frame, past_ttl);
        assert!(reconciled.is_empty(), "both bounds passed: forgotten");
    }

    /// HUNT2-bug-host-9: a session left pending by a first lag can have its
    /// exit reconciled by a second lag before the orphan grace timer runs.
    /// The grace re-check must drop that pending id and never exit it again.
    #[tokio::test(start_paused = true)]
    async fn orphan_recheck_does_not_repeat_an_exit_reconciled_by_a_lag() {
        let sessions: BTreeMap<String, SessionView> = [(
            "twice-lagged",
            (Some("/wt/twice".to_string()), false, "busy".to_string()),
        )]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect();
        let origins = ids(&["twice-lagged"]);

        let first_lifecycle = SessionLifecycle {
            live: ids(&["twice-lagged"]),
            exited: BTreeMap::new(),
        };
        let first = reconcile_lagged(&sessions, &origins, &first_lifecycle);
        assert!(first.exited.is_empty());
        assert_eq!(first.recheck_sessions, ids(&["twice-lagged"]));
        let mut orphan_check = Some((tokio::time::Instant::now(), first.recheck_sessions));

        let second_lifecycle = SessionLifecycle {
            live: Default::default(),
            exited: [(
                "twice-lagged".into(),
                SessionExitFacts {
                    code: Some(0),
                    worktree: Some("/wt/twice".into()),
                },
            )]
            .into_iter()
            .collect(),
        };
        let second = reconcile_lagged(&sessions, &origins, &second_lifecycle);
        let mut reconciled = ReconciledExits::new();
        let mut handled = Vec::new();
        for (session, facts) in second.exited {
            clear_orphan_pending(&mut orphan_check, &session);
            if reconciled.contains_key(&session) {
                continue;
            }
            handled.push((session.clone(), facts));
            reconciled.insert(session, (1, thegn_core::util::now_ms()));
        }
        assert_eq!(handled.len(), 1, "the second lag handles the exit once");
        assert_eq!(handled[0].1.code, Some(0));
        assert!(
            orphan_check.is_none(),
            "the pending orphan id is cleared when its exit is handled"
        );

        // Even if a stale id remained pending, the grace re-check shares the
        // deduplication guard and does not handle the exit a second time.
        let (exited, still_unresolved) = resolve_orphans(
            ids(&["twice-lagged"]),
            &second_lifecycle,
            &reconciled,
            &sessions,
            &origins,
        );
        assert!(exited.is_empty());
        assert!(still_unresolved.is_empty());
    }

    /// THE-3415: a burst that overruns the daemon event broadcast must not
    /// leave the origin of a session whose `SessionExit` was skipped, or that
    /// rule's schedule is `skipped_live` until restart. A session that is
    /// still spawning (origin registered, not yet in the live list) keeps it.
    #[tokio::test(start_paused = true)]
    #[allow(
        clippy::await_holding_lock,
        reason = "the std lock only serializes tests sharing the origin registry"
    )]
    async fn lagged_event_feed_drops_origins_of_exited_sessions() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use thegn_core::control_wire::EventFrame;
        let _origin_guard = ORIGIN_TEST_LOCK.lock().unwrap();
        register_session_origin("lag-exited", test_origin("lag-exited-rule"));
        register_session_origin("lag-live", test_origin("lag-live-rule"));
        register_session_origin("lag-spawning", test_origin("lag-spawning-rule"));
        let calls = Arc::new(AtomicUsize::new(0));
        let live: LiveSessions = {
            let calls = Arc::clone(&calls);
            Arc::new(move || {
                let first = calls.fetch_add(1, Ordering::SeqCst) == 0;
                Box::pin(async move {
                    if first {
                        SessionLifecycle {
                            live: ids(&["lag-live"]),
                            exited: [(
                                "lag-exited".into(),
                                SessionExitFacts {
                                    code: Some(0),
                                    worktree: Some("/wt/lag".into()),
                                },
                            )]
                            .into_iter()
                            .collect(),
                        }
                    } else {
                        SessionLifecycle {
                            live: ids(&["lag-live", "lag-spawning"]),
                            exited: [(
                                "lag-exited".into(),
                                SessionExitFacts {
                                    code: Some(0),
                                    worktree: Some("/wt/lag".into()),
                                },
                            )]
                            .into_iter()
                            .collect(),
                        }
                    }
                })
            })
        };
        let (tx, rx) = tokio::sync::broadcast::channel(2);
        tx.send(Arc::new(EventFrame::SessionExit {
            session: "lag-exited".into(),
            code: Some(0),
        }))
        .unwrap();
        for _ in 0..3 {
            tx.send(Arc::new(EventFrame::Sessions)).unwrap();
        }
        subscribe_daemon_events(rx, &Config::default(), live);
        tokio::time::timeout(Duration::from_secs(600), async {
            while rule_has_live_session("lag-exited-rule") {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("the lost exit's origin is dropped after a lag");
        assert!(rule_has_live_session("lag-live-rule"));
        assert!(rule_has_live_session("lag-spawning-rule"));
        // The grace re-check is scheduled after the lag pass; wait for it on
        // the paused clock rather than racing the first read.
        tokio::time::timeout(Duration::from_secs(600), async {
            while calls.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("the grace re-check read the live list");
        assert!(rule_has_live_session("lag-spawning-rule"));
        drop(tx);
        clear_session_origin("lag-live");
        clear_session_origin("lag-spawning");
    }

    /// A lost exit can be reconciled while the actor still occupies the live
    /// table. Its tombstone appears only after teardown, so the scheduled
    /// lifecycle re-check must recover it without requiring another lag.
    #[tokio::test(start_paused = true)]
    #[allow(
        clippy::await_holding_lock,
        reason = "the std lock only serializes tests sharing the origin registry"
    )]
    async fn lag_rechecks_a_live_session_after_teardown_without_another_lag() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use thegn_core::control_wire::EventFrame;
        let _origin_guard = ORIGIN_TEST_LOCK.lock().unwrap();
        register_session_origin("lag-teardown", test_origin("lag-teardown-rule"));
        let calls = Arc::new(AtomicUsize::new(0));
        let live: LiveSessions = {
            let calls = Arc::clone(&calls);
            Arc::new(move || {
                let call = calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    if call == 0 {
                        SessionLifecycle {
                            live: ids(&["lag-teardown"]),
                            exited: BTreeMap::new(),
                        }
                    } else {
                        SessionLifecycle {
                            live: Default::default(),
                            exited: [(
                                "lag-teardown".into(),
                                SessionExitFacts {
                                    code: Some(0),
                                    worktree: Some("/wt/teardown".into()),
                                },
                            )]
                            .into_iter()
                            .collect(),
                        }
                    }
                })
            })
        };
        let (tx, rx) = tokio::sync::broadcast::channel(2);
        for _ in 0..3 {
            tx.send(Arc::new(EventFrame::Sessions)).unwrap();
        }
        subscribe_daemon_events(rx, &Config::default(), live);
        tokio::time::timeout(Duration::from_secs(600), async {
            while rule_has_live_session("lag-teardown-rule") {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("the post-teardown check clears the origin without another lag");
        assert!(calls.load(Ordering::SeqCst) >= 2);
        drop(tx);
    }

    #[derive(Default)]
    struct FlakySink {
        executed: Mutex<Vec<i64>>,
        finished: Mutex<Vec<(i64, &'static str)>>,
        notified: Mutex<Vec<i64>>,
        published: Mutex<Vec<(i64, &'static str)>>,
    }

    impl AdmissionSink for FlakySink {
        fn execute(
            &self,
            _action: thegn_core::automation::PlannedAction,
            run_id: i64,
        ) -> BoxFuture<'_, (&'static str, Option<String>)> {
            self.executed.lock().unwrap().push(run_id);
            Box::pin(async { ("failed", Some("boom".into())) })
        }
        fn finish(
            &self,
            run_id: i64,
            outcome: &'static str,
            _error: Option<String>,
        ) -> BoxFuture<'_, anyhow::Result<()>> {
            self.finished.lock().unwrap().push((run_id, outcome));
            Box::pin(async move {
                anyhow::ensure!(run_id != 1, "database is locked");
                Ok(())
            })
        }
        fn notify(
            &self,
            _action: thegn_core::automation::PlannedAction,
            run_id: i64,
            _outcome: &'static str,
            _error: Option<String>,
        ) -> BoxFuture<'_, anyhow::Result<()>> {
            self.notified.lock().unwrap().push(run_id);
            Box::pin(async move {
                anyhow::ensure!(run_id != 2, "database is locked");
                Ok(())
            })
        }

        fn publish(&self, _rule_id: &str, run_id: i64, outcome: &'static str) {
            self.published.lock().unwrap().push((run_id, outcome));
        }
    }

    /// THE-3415: one admission's failed audit or notification write must not
    /// abandon the event's later admissions (left `started`, read as in
    /// flight for the crash window).
    #[tokio::test]
    async fn persistence_failure_on_one_admission_runs_the_rest() {
        let planned = |run_id: i64| AutomationAdmission::Planned {
            action: Box::new(thegn_core::automation::PlannedAction {
                rule_id: format!("rule-{run_id}"),
                event_id: "event".into(),
                event_key: thegn_core::automation::EventKey("key".into()),
                cap: "notify.push".into(),
                params: BTreeMap::new(),
                transition: thegn_core::automation::StateTransition {
                    rule_id: format!("rule-{run_id}"),
                    state: Default::default(),
                },
                autonomy: Default::default(),
            }),
            run_id,
        };
        let sink = FlakySink::default();
        run_admissions(
            vec![
                planned(1),
                AutomationAdmission::Skipped { run_id: 9 },
                planned(2),
                planned(3),
            ],
            &sink,
        )
        .await;
        assert_eq!(*sink.executed.lock().unwrap(), vec![1, 2, 3]);
        assert_eq!(
            *sink.finished.lock().unwrap(),
            vec![(1, "failed"), (2, "failed"), (3, "failed")]
        );
        assert_eq!(*sink.notified.lock().unwrap(), vec![1, 2, 3]);
        assert_eq!(
            *sink.published.lock().unwrap(),
            vec![(2, "failed"), (3, "failed")],
            "failed terminal writes are not announced as persisted outcomes"
        );
    }

    /// THE-3415: an event refused because the runtime has exited is audited
    /// `runtime_closed`, not `queue_overflow`.
    #[test]
    fn closed_queue_is_audited_as_runtime_closed() {
        let _state = crate::testenv::IsolatedState::new();
        let (tx, rx) = mpsc::channel(4);
        drop(rx);
        let mut event = autopilot_fixture();
        event.id = "closed-event".into();
        try_submit(&tx, event)
            .expect("closed queue starts durable audit")
            .join()
            .expect("audit thread")
            .unwrap();
        let rows = thegn_core::db::Db::open()
            .and_then(|db| db.automation_runs(Some("__queue__"), 10))
            .unwrap();
        assert!(
            rows.iter().any(|row| {
                row.event_id == "closed-event"
                    && row.outcome == "dropped"
                    && row.skip_reason.as_deref() == Some("runtime_closed")
            }),
            "{rows:?}"
        );
    }

    #[test]
    fn a_closed_queue_waits_for_in_flight_events_before_the_runtime_drops() {
        let _serial = RUNTIME_TEST_LOCK.lock().unwrap();
        use std::sync::atomic::{AtomicBool, Ordering};
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let finished = Arc::new(AtomicBool::new(false));
        let (tx, mut rx) = mpsc::channel(4);
        pending_add();
        tx.try_send(AutomationEvent::bare(
            thegn_core::automation::AutomationEventKind::DiskLow,
            "in-flight",
            1,
        ))
        .unwrap();
        // A config reload replaces the sender: the queue closes while the
        // event is still being processed.
        drop(tx);
        let flag = Arc::clone(&finished);
        rt.block_on(run_bounded(
            &mut rx,
            2,
            RUNTIME_GENERATION.load(Ordering::SeqCst),
            move |_event| {
                let flag = Arc::clone(&flag);
                async move {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    flag.store(true, Ordering::SeqCst);
                }
            },
        ));
        // `install`'s thread drops its runtime right after `run` returns.
        drop(rt);
        assert!(
            finished.load(Ordering::SeqCst),
            "an in-flight automation event was cancelled by the runtime drop"
        );
    }

    #[test]
    fn reload_waits_for_the_old_runtime_before_admitting_new_work() {
        let _serial = RUNTIME_TEST_LOCK.lock().unwrap();
        use tokio::sync::Notify;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let generation = RUNTIME_GENERATION.load(Ordering::SeqCst);
        let old_started = Arc::new(Notify::new());
        let release_old = Arc::new(Notify::new());
        let new_started = Arc::new(Notify::new());
        rt.block_on(async {
            let (old_tx, old_rx) = mpsc::channel(2);
            pending_add();
            old_tx
                .try_send(AutomationEvent::bare(
                    thegn_core::automation::AutomationEventKind::DiskLow,
                    "old-action",
                    1,
                ))
                .unwrap();
            drop(old_tx);
            let old_rx = Arc::new(tokio::sync::Mutex::new(old_rx));
            let old_task_rx = Arc::clone(&old_rx);
            let old_start = Arc::clone(&old_started);
            let old_release = Arc::clone(&release_old);
            let old = tokio::spawn(async move {
                let mut rx = old_task_rx.lock().await;
                run_bounded(&mut rx, 1, generation, move |_| {
                    let start = Arc::clone(&old_start);
                    let release = Arc::clone(&old_release);
                    async move {
                        start.notify_one();
                        release.notified().await;
                    }
                })
                .await;
            });
            old_started.notified().await;
            let new_generation = RUNTIME_GENERATION
                .fetch_add(1, Ordering::SeqCst)
                .saturating_add(1);

            let (new_tx, new_rx) = mpsc::channel(2);
            pending_add();
            new_tx
                .try_send(AutomationEvent::bare(
                    thegn_core::automation::AutomationEventKind::DiskLow,
                    "new-action",
                    2,
                ))
                .unwrap();
            let new_rx = Arc::new(tokio::sync::Mutex::new(new_rx));
            let new_task_rx = Arc::clone(&new_rx);
            let new_start = Arc::clone(&new_started);
            let new = tokio::spawn(async move {
                let mut rx = new_task_rx.lock().await;
                run_bounded(&mut rx, 1, new_generation, move |_| {
                    let start = Arc::clone(&new_start);
                    async move { start.notify_one() }
                })
                .await;
            });
            assert!(
                tokio::time::timeout(Duration::from_millis(20), new_started.notified())
                    .await
                    .is_err()
            );
            release_old.notify_one();
            tokio::time::timeout(Duration::from_secs(1), new_started.notified())
                .await
                .unwrap();
            drop(new_tx);
            old.await.unwrap();
            new.await.unwrap();
        });
    }

    #[test]
    fn reload_retires_events_waiting_for_an_old_runtime_permit() {
        let _serial = RUNTIME_TEST_LOCK.lock().unwrap();
        let _state = crate::testenv::IsolatedState::new();
        use tokio::sync::Notify;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let generation = RUNTIME_GENERATION.load(Ordering::SeqCst);
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        rt.block_on(async {
            let (tx, rx) = mpsc::channel(3);
            for (id, at) in [("active", 1), ("queued", 2)] {
                pending_add();
                tx.try_send(AutomationEvent::bare(
                    thegn_core::automation::AutomationEventKind::DiskLow,
                    id,
                    at,
                ))
                .unwrap();
            }
            drop(tx);
            let rx = Arc::new(tokio::sync::Mutex::new(rx));
            let task_rx = Arc::clone(&rx);
            let worker_started = Arc::clone(&started);
            let worker_release = Arc::clone(&release);
            let worker_executions = Arc::clone(&executions);
            let task = tokio::spawn(async move {
                let mut rx = task_rx.lock().await;
                run_bounded(&mut rx, 1, generation, move |_| {
                    let worker_started = Arc::clone(&worker_started);
                    let worker_release = Arc::clone(&worker_release);
                    let worker_executions = Arc::clone(&worker_executions);
                    async move {
                        let count = worker_executions.fetch_add(1, Ordering::SeqCst);
                        if count == 0 {
                            worker_started.notify_one();
                            worker_release.notified().await;
                        }
                    }
                })
                .await;
            });
            started.notified().await;
            tokio::task::yield_now().await;
            RUNTIME_GENERATION.fetch_add(1, Ordering::SeqCst);
            release.notify_one();
            task.await.unwrap();
        });
        assert_eq!(executions.load(Ordering::SeqCst), 1);
        let rows = thegn_core::db::Db::open()
            .unwrap()
            .automation_runs(Some("__reload__"), 10)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].outcome, "dropped");
        assert_eq!(rows[0].skip_reason.as_deref(), Some("superseded"));
    }

    #[test]
    fn runtime_gate_arms_for_a_configured_lead_without_config_rules() {
        assert!(thegn_core::automation_authoring::runtime_armed(
            true, 0, true
        ));
        assert!(!thegn_core::automation_authoring::runtime_armed(
            true, 0, false
        ));
        assert!(!thegn_core::automation_authoring::runtime_armed(
            false, 0, true
        ));
    }

    #[test]
    fn bounded_queue_overflow_writes_a_durable_dropped_audit() {
        let _state = crate::testenv::IsolatedState::new();
        let (tx, _rx) = mpsc::channel(1);
        tx.try_send(AutomationEvent {
            id: "occupy".into(),
            occurred_at: 1,
            key: thegn_core::automation::EventKey("occupy".into()),
            kind: thegn_core::automation::AutomationEventKind::DiskLow,
            target_rule: None,
            workspace: None,
            repo: None,
            worktree: None,
            branch: None,
            agent_role: None,
            notification_kind: None,
            priority: None,
            source_ref: None,
            message: None,
            session_id: None,
            pr_checks_passed: None,
            pr_review_requested: None,
            pr_merged: None,
            origin: None,
            issue: None,
            exit_code: None,
            inbox: None,
        })
        .unwrap();
        let dropped = AutomationEvent {
            id: "dropped-event".into(),
            occurred_at: 2,
            key: thegn_core::automation::EventKey("dropped".into()),
            kind: thegn_core::automation::AutomationEventKind::DiskLow,
            target_rule: None,
            workspace: None,
            repo: None,
            worktree: None,
            branch: None,
            agent_role: None,
            notification_kind: None,
            priority: None,
            source_ref: None,
            message: Some("low disk".into()),
            session_id: None,
            pr_checks_passed: None,
            pr_review_requested: None,
            pr_merged: None,
            origin: None,
            issue: None,
            exit_code: None,
            inbox: None,
        };
        try_submit(&tx, dropped)
            .expect("overflow starts durable audit")
            .join()
            .expect("audit thread")
            .unwrap();
        let rows = thegn_core::db::Db::open()
            .and_then(|db| db.automation_runs(Some("__queue__"), 10))
            .unwrap();
        assert!(
            rows.iter().any(|row| {
                row.event_id == "dropped-event"
                    && row.outcome == "dropped"
                    && row.skip_reason.as_deref() == Some("queue_overflow")
            }),
            "{rows:?}"
        );
    }
}
