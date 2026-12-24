//! The daemon's `schedule_due` producer (THE-2193).
//!
//! A sibling of the `worktree_idle` timer in `subscribe_daemon_events`: one
//! daemon task, spawned only when at least one enabled rule has a schedule,
//! sleeping until the single earliest due time (`automation_schedule::next_due`),
//! re-reading the wall clock at least once a minute, and submitting `automation_schedule::schedule_event` through
//! `automation_runtime::submit`. It exits when no scheduled rule remains.
//! `rearm` (called by `automations.put`/`rm`/`enable`) respawns or nudges it;
//! `armed` keeps `idle_exit_loop` from reaping a daemon that has cron work.
//! The UI process never produces `schedule_due`.
//!
//! No catch-up: due times are always computed from the wall clock now, and an
//! `every` schedule is anchored at task start, so a daemon restart restarts
//! the interval. A run still in flight (or a live automation-opened session)
//! makes the tick `skipped_live` instead of stacking another.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use thegn_core::automation_schedule::{Schedule, next_due, schedule_event};
use thegn_core::config::Config;
use thegn_core::store::AutomationStore;
use tokio::sync::Notify;

static CONFIG: Mutex<Option<Arc<Config>>> = Mutex::new(None);
static RUNNING: AtomicBool = AtomicBool::new(false);
static ARMED: AtomicBool = AtomicBool::new(false);
static REARM: Notify = Notify::const_new();
/// Serialises the rearm notification with an owner's final `RUNNING` release.
static REARM_HANDOFF: Mutex<()> = Mutex::new(());

/// Start the producer if any enabled rule has a schedule. Idle invariant: with
/// no scheduled rule the task exits after one rule load.
pub(crate) fn spawn(cfg: &Config) {
    *CONFIG.lock().expect("schedule config lock") = Some(Arc::new(cfg.clone()));
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        HANDLE.get_or_init(|| handle);
    }
    start();
}

/// The runtime `spawn` ran on. The config reload hook runs on a plain std
/// thread where `Handle::try_current()` fails (THE-4109).
static HANDLE: OnceLock<tokio::runtime::Handle> = OnceLock::new();

fn runtime_handle() -> Option<tokio::runtime::Handle> {
    tokio::runtime::Handle::try_current()
        .ok()
        .or_else(|| HANDLE.get().cloned())
}

/// Point the producer at a reloaded configuration and re-read its rules
/// (THE-4109). A no-op when `spawn` was never called (not the daemon).
pub(crate) fn reconfigure(cfg: Arc<Config>) {
    if replace_config(&CONFIG, cfg) {
        rearm();
    }
}

/// Replace `slot`'s value only when one is set; `true` when replaced.
fn replace_config(slot: &Mutex<Option<Arc<Config>>>, cfg: Arc<Config>) -> bool {
    let mut guard = slot.lock().expect("schedule config lock");
    if guard.is_none() {
        return false;
    }
    *guard = Some(cfg);
    true
}

fn start() {
    let Some(handle) = runtime_handle() else {
        return;
    };
    let _handoff = REARM_HANDOFF.lock().expect("schedule handoff lock");
    start_locked(&handle);
}

fn start_locked(handle: &tokio::runtime::Handle) {
    ARMED.store(true, Ordering::SeqCst);
    if RUNNING.swap(true, Ordering::SeqCst) {
        REARM.notify_one();
        return;
    }
    handle.spawn(run());
}

/// Re-read the rule set after a rule write and respawn or nudge the producer.
/// A no-op when `spawn` was never called (this process is not the daemon).
pub(crate) fn rearm() {
    let _handoff = REARM_HANDOFF.lock().expect("schedule handoff lock");
    if RUNNING.load(Ordering::SeqCst) {
        REARM.notify_one();
    } else if CONFIG.lock().expect("schedule config lock").is_some() {
        let Some(handle) = runtime_handle() else {
            return;
        };
        start_locked(&handle);
    }
}

/// Whether a schedule producer is live (the daemon is not idle while it is).
pub(crate) fn armed() -> bool {
    ARMED.load(Ordering::SeqCst)
}

/// Rules whose next due time is at or before `now`.
fn due_rules(next: &BTreeMap<String, i64>, now: i64) -> Vec<String> {
    next.iter()
        .filter(|(_, due)| **due <= now)
        .map(|(id, _)| id.clone())
        .collect()
}

fn load_rules(cfg: &Config) -> Vec<(String, Schedule)> {
    let effective = cfg.effective_automations();
    if !thegn_core::automation_authoring::runtime_armed(
        effective.enabled,
        effective.rules.len(),
        crate::lead::enabled(cfg),
    ) {
        return Vec::new();
    }
    let Ok(rules) = effective.compiled_rules() else {
        return Vec::new();
    };
    let rules = match thegn_core::db::Db::open() {
        Ok(db) => crate::automation_runtime::with_lead_rules(&db, rules),
        Err(_) => rules,
    };
    rules
        .into_iter()
        .filter(|rule| {
            rule.enabled && rule.event == thegn_core::automation::AutomationEventKind::ScheduleDue
        })
        .filter_map(|rule| rule.schedule.map(|s| (rule.id, s)))
        .collect()
}

async fn reload() -> Vec<(String, Schedule)> {
    reload_from(&CONFIG).await
}

/// `reload` over an explicit config slot, so a test drives the same read the
/// running task does without touching the global `CONFIG`.
async fn reload_from(slot: &Mutex<Option<Arc<Config>>>) -> Vec<(String, Schedule)> {
    let Some(cfg) = slot.lock().expect("schedule config lock").clone() else {
        return Vec::new();
    };
    tokio::task::spawn_blocking(move || load_rules(&cfg))
        .await
        .unwrap_or_default()
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// The longest single sleep before the wall clock is read again. The timer
/// runs on the monotonic clock, which stops while the host is suspended, so
/// one long sleep would add the suspension's length to a slot's lateness (a
/// 9:00 cron slot slept through an overnight suspend fires in the afternoon).
/// Re-reading the wall clock at least once a minute bounds the additional
/// waiting after the host resumes; a slot that came due during the suspension
/// still fires once when it wakes.
const MAX_WAIT_MS: u64 = 60_000;

/// How long to sleep before `earliest_secs` is due: just past it (so the
/// wake reads it as due), but never more than `MAX_WAIT_MS`.
fn wait_ms(earliest_secs: i64, now_ms: i64) -> u64 {
    let until_due = earliest_secs
        .saturating_mul(1000)
        .saturating_sub(now_ms)
        .max(0)
        .unsigned_abs();
    until_due.saturating_add(25).min(MAX_WAIT_MS)
}

fn compute_next(rules: &[(String, Schedule)], now: i64, anchor: i64) -> BTreeMap<String, i64> {
    rules
        .iter()
        .filter_map(|(id, s)| next_due(s, now, anchor, &chrono::Local).map(|due| (id.clone(), due)))
        .collect()
}

/// The slots due at one wake sample and the schedule advanced from that same
/// sample. Deciding whether to fire and what comes next on one `now_secs`
/// read keeps an early capped poll from recomputing past a slot it has not
/// fired yet.
fn wake_advance(
    rules: &[(String, Schedule)],
    next: &BTreeMap<String, i64>,
    now_secs: i64,
    anchor: i64,
) -> (Vec<String>, BTreeMap<String, i64>) {
    (due_rules(next, now_secs), compute_next(rules, now_secs, anchor))
}

async fn run() {
    let anchor = now_ms() / 1000;
    let mut rules = reload().await;
    let mut next = compute_next(&rules, now_ms() / 1000, anchor);
    loop {
        let Some(earliest) = next.values().copied().min() else {
            // Nothing scheduled (or nothing ever due): exit. A rearm that
            // raced the exit is picked up by the zero-wait permit check.
            if exit_or_resume(&RUNNING, &ARMED, &REARM).await {
                rules = reload().await;
                next = compute_next(&rules, now_ms() / 1000, anchor);
                continue;
            }
            return;
        };
        ARMED.store(true, Ordering::SeqCst);
        let wait = wait_ms(earliest, now_ms());
        tokio::select! {
            () = tokio::time::sleep(Duration::from_millis(wait)) => {
                let now_secs = now_ms() / 1000;
                let (due, advanced) = wake_advance(&rules, &next, now_secs, anchor);
                fire(&next, &due, now_secs).await;
                next = advanced;
            }
            () = REARM.notified() => {
                rules = reload().await;
                next = compute_next(&rules, now_ms() / 1000, anchor);
            }
        }
    }
}

/// The exiting producer's hand-off: release `running`, then take any rearm
/// that raced the exit. Returns whether this task should keep running (it
/// re-owns `running`). When the rearm permit is taken but another task already
/// owns `running` (a `rearm` saw it free and started one), the permit was
/// meant for that task: hand it back with `notify_one` so the new task still
/// reloads after that rule write.
async fn exit_or_resume(running: &AtomicBool, armed: &AtomicBool, rearm: &Notify) -> bool {
    {
        let _handoff = REARM_HANDOFF.lock().expect("schedule handoff lock");
        armed.store(false, Ordering::SeqCst);
        running.store(false, Ordering::SeqCst);
    }
    // A `rearm` may start a new task (and another nudge it) right here.
    resume_after_release(running, armed, rearm).await
}

async fn resume_after_release(running: &AtomicBool, armed: &AtomicBool, rearm: &Notify) -> bool {
    let raced = tokio::time::timeout(Duration::ZERO, rearm.notified())
        .await
        .is_ok();
    if !raced {
        return false;
    }
    let _handoff = REARM_HANDOFF.lock().expect("schedule handoff lock");
    if running.swap(true, Ordering::SeqCst) {
        rearm.notify_one();
        return false;
    }
    armed.store(true, Ordering::SeqCst);
    true
}

async fn fire(next: &BTreeMap<String, i64>, due: &[String], now: i64) {
    for rule in due {
        let due_secs = next[rule];
        let id = rule.clone();
        let live = tokio::task::spawn_blocking(move || {
            crate::automation_runtime::rule_has_live_session(&id)
                || thegn_core::db::Db::open()
                    .and_then(|db| db.automation_run_in_flight(&id, now))
                    .unwrap_or(false)
        })
        .await
        .unwrap_or(false);
        if live {
            tracing::info!(
                target: "thegn::automation",
                rule = %rule,
                outcome = "skipped_live",
                "scheduled tick skipped: previous run still live"
            );
            continue;
        }
        crate::automation_runtime::submit(schedule_event(rule, due_secs));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn due_rules_selects_at_or_before_now() {
        let next: BTreeMap<String, i64> = [("a", 100), ("b", 101), ("c", 99)]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        assert_eq!(
            due_rules(&next, 100),
            vec!["a".to_string(), "c".to_string()]
        );
        assert!(due_rules(&next, 98).is_empty());
    }

    /// HUNT2-bug-host-9: a far due time is slept in bounded steps so the
    /// wall clock is re-read after a host suspend instead of firing the slot
    /// as late as the suspension lasted; a near one still wakes just past due.
    #[test]
    fn wait_is_just_past_due_and_bounded() {
        let now = 1_700_000_000_000_i64;
        assert_eq!(wait_ms(1_700_000_010, now), 10_025);
        assert_eq!(wait_ms(1_699_999_990, now), 25, "an overdue slot wakes now");
        assert_eq!(
            wait_ms(1_700_000_000 + 9 * 3600, now),
            MAX_WAIT_MS,
            "a slot hours away is re-checked against the wall clock"
        );
        assert_eq!(wait_ms(i64::MAX, now), MAX_WAIT_MS);
    }

    /// HUNT2-bug-host-9: a capped poll that wakes one second before a due
    /// slot must leave that slot pending. Recomputing on the next loop pass
    /// from a fresh `now` would skip it because `next_due` is strictly after
    /// `now`.
    #[test]
    fn early_capped_wake_keeps_the_due_slot_until_the_wake_that_fires_it() {
        let anchor = 1_700_000_000_i64;
        let due = anchor + 60;
        let rules = vec![(
            "every-minute".to_string(),
            Schedule::Every { secs: 60 },
        )];
        let next = compute_next(&rules, due - 1, anchor);
        assert_eq!(next.get("every-minute"), Some(&due));

        // Wake just before the due second: nothing fires and the outstanding
        // slot survives the recompute.
        let (fired, advanced) = wake_advance(&rules, &next, due - 1, anchor);
        assert!(fired.is_empty());
        assert_eq!(advanced.get("every-minute"), Some(&due));

        // Wake at the due second: the slot fires once and the schedule moves
        // to the next interval from that same sample.
        let (fired, advanced) = wake_advance(&rules, &advanced, due, anchor);
        assert_eq!(fired, vec!["every-minute".to_string()]);
        assert_eq!(advanced.get("every-minute").copied(), Some(due + 60));
    }

    /// THE-3415: both the replacement and the old task can be exiting when
    /// the old task consumes the pending rearm. It must take ownership when
    /// the replacement has already released `running`.
    #[tokio::test]
    async fn exiting_task_reclaims_rearm_after_replacement_exits() {
        let running = AtomicBool::new(false);
        let armed = AtomicBool::new(false);
        let rearm = Notify::new();
        rearm.notify_one();
        assert!(resume_after_release(&running, &armed, &rearm).await);
        assert!(
            running.load(Ordering::SeqCst),
            "the old task takes ownership after the replacement exits"
        );
        assert!(armed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn exiting_task_resumes_on_a_raced_rearm_when_running_is_free() {
        let running = AtomicBool::new(true);
        let armed = AtomicBool::new(true);
        let rearm = Notify::new();
        rearm.notify_one();
        assert!(exit_or_resume(&running, &armed, &rearm).await);
        assert!(running.load(Ordering::SeqCst));
        assert!(armed.load(Ordering::SeqCst));
        assert!(
            tokio::time::timeout(Duration::ZERO, rearm.notified())
                .await
                .is_err(),
            "the permit was consumed by the resuming task"
        );
        let running = AtomicBool::new(true);
        assert!(!exit_or_resume(&running, &armed, &Notify::new()).await);
        assert!(!running.load(Ordering::SeqCst));
        assert!(!armed.load(Ordering::SeqCst));
    }

    /// THE-4109: a reload only swaps a producer that was spawned.
    #[test]
    fn replace_config_only_replaces_a_set_slot() {
        let slot = Mutex::new(None);
        let a = Arc::new(Config::default());
        assert!(!replace_config(&slot, a.clone()));
        assert!(slot.lock().unwrap().is_none());
        *slot.lock().unwrap() = Some(a);
        let mut changed = Config::default();
        changed.automations.enabled = true;
        let b = Arc::new(changed);
        assert!(replace_config(&slot, b.clone()));
        assert!(Arc::ptr_eq(slot.lock().unwrap().as_ref().unwrap(), &b));
    }

    /// THE-4109: a `schedule_due` rule added by a reload gets a due time.
    /// Fails without the fix: the slot would keep the rule-less boot config.
    #[tokio::test]
    async fn a_reloaded_schedule_rule_gets_a_due_time() {
        use thegn_core::config_automations::{AutomationActionConfig, AutomationRuleConfig};
        let _state = crate::testenv::IsolatedState::new();
        let slot = Mutex::new(Some(Arc::new(Config::default())));
        assert!(reload_from(&slot).await.is_empty());
        let mut cfg = Config::default();
        cfg.automations.enabled = true;
        cfg.automations.rules.push(AutomationRuleConfig {
            name: "tick".into(),
            when: "schedule_due".into(),
            every: Some("60s".into()),
            then: AutomationActionConfig {
                cap: "notify.push".into(),
                body: Some("tick".into()),
                ..AutomationActionConfig::default()
            },
            ..AutomationRuleConfig::default()
        });
        assert!(replace_config(&slot, Arc::new(cfg)));
        let rules = reload_from(&slot).await;
        assert_eq!(rules.len(), 1);
        let now = 1_700_000_000_i64;
        let next = compute_next(&rules, now, now);
        assert_eq!(next.get(&rules[0].0), Some(&(now + 60)));
    }

    #[test]
    fn rearm_without_spawn_is_a_no_op() {
        rearm();
        assert!(!armed());
        assert!(!RUNNING.load(Ordering::SeqCst));
    }
}
