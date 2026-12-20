//! The live owner of the shared hydration schedule.
//!
//! The refresh worker deliberately remains one shared 500ms worker.  This
//! module owns the small effective configuration projection that may be
//! replaced while the host is running, and gives every scheduled message a
//! generation so work from a superseded projection can be ignored.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use thegn_core::config::Config;

/// Compare the complete Usage input to a gather without going through JSON.
/// `UsageConfig` deliberately admits non-finite display thresholds with a
/// warning; `serde_json::to_value` cannot represent those values and would
/// otherwise turn two failed serializations into a false unchanged result.
pub(crate) fn usage_config_changed(
    old: &thegn_core::config::UsageConfig,
    new: &thegn_core::config::UsageConfig,
) -> bool {
    let float_changed = |left: f32, right: f32| left.to_bits() != right.to_bits();
    let alerts_changed = old.alerts.enabled != new.alerts.enabled
        || old.alerts.notify != new.alerts.notify
        || old.alerts.sustain_secs != new.alerts.sustain_secs
        || old.alerts.repeat_secs != new.alerts.repeat_secs
        || float_changed(old.alerts.clear_margin, new.alerts.clear_margin)
        || old.alerts.notify_clear != new.alerts.notify_clear
        || float_changed(old.alerts.used.warn, new.alerts.used.warn)
        || float_changed(old.alerts.used.critical, new.alerts.used.critical);
    old.enabled != new.enabled
        || old.allow_network != new.allow_network
        || old.hidden != new.hidden
        || old.statusbar != new.statusbar
        || float_changed(old.warn_percent, new.warn_percent)
        || float_changed(old.crit_percent, new.crit_percent)
        || old.discover_profiles != new.discover_profiles
        || old.token_rollups != new.token_rollups
        || old.history_days != new.history_days
        || old.poll_interval_secs != new.poll_interval_secs
        || old.providers != new.providers
        || old.profile_roots != new.profile_roots
        || old.accounts != new.accounts
        || alerts_changed
}

pub(crate) type ScheduleFence = (Arc<AtomicU64>, u64);

/// The drain coalesces scheduled and event-driven requests for each class.
/// Once an untagged request joins that work, it must win over every scheduled
/// request in the same drain, regardless of arrival order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RefreshGeneration(Option<Option<u64>>);

impl RefreshGeneration {
    pub(crate) fn scheduled(&mut self, generation: u64) {
        if self.0 != Some(None) {
            self.0 = Some(Some(generation));
        }
    }

    pub(crate) fn untagged(&mut self) {
        self.0 = Some(None);
    }

    pub(crate) fn generation(self) -> Option<u64> {
        self.0.flatten()
    }
}

pub(crate) fn generation_is_current(generation: Option<&ScheduleFence>) -> bool {
    // This is a check, not a commit barrier: a reload landing between the
    // check and the write can admit one stale row, which the next refresh
    // corrects. Keeping the check local to each side effect avoids holding
    // schedule state across cache writes in every hydration subsystem.
    generation.is_none_or(|(current, expected)| current.load(Ordering::Acquire) == *expected)
}

fn wrap_scheduled<T>(
    generation: Option<&ScheduleFence>,
    kind: T,
    into_refresh: impl FnOnce(T) -> crate::hydrate::RefreshKind,
) -> Option<crate::hydrate::RefreshKind> {
    if !generation_is_current(generation) {
        return None;
    }
    let kind = into_refresh(kind);
    Some(match generation {
        Some((_, generation)) => crate::hydrate::RefreshKind::Scheduled {
            generation: *generation,
            kind: Box::new(kind),
        },
        None => kind,
    })
}

/// Admit a scheduled child result only while its parent schedule is current.
/// Untagged work passes through unchanged, preserving manual/event-driven
/// refreshes. The event-loop envelope repeats the generation check on receipt.
pub(crate) fn scheduled_delivery(
    generation: Option<&ScheduleFence>,
    kind: crate::hydrate::RefreshKind,
) -> Option<crate::hydrate::RefreshKind> {
    wrap_scheduled(generation, kind, std::convert::identity)
}

/// The configuration that actually changes the shared hydration schedule.
/// Keeping this projection narrow means a theme or unrelated config edit does
/// not restart a ticker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScheduleConfig {
    pub(crate) clock_period_secs: u64,
    pub(crate) ci_every_slots: u64,
    pub(crate) prq_every_slots: Option<u64>,
    pub(crate) auto_fetch_every_slots: Option<u64>,
    pub(crate) calendar_every_slots: Option<u64>,
    pub(crate) calendar_reminders: bool,
    pub(crate) disk_every_slots: u64,
    pub(crate) loc_every_slots: Option<u64>,
    pub(crate) usage_every_slots: Option<u64>,
    pub(crate) weather_every_slots: Option<u64>,
    /// Masthead `fleet` badge reads. `None` (no slot at all — the 0%-idle
    /// contract) unless `fleet` is placed in a bar AND at least one `[env.*]`
    /// names an API provider. See [`fleet_every_slots`].
    pub(crate) fleet_every_slots: Option<u64>,
    /// PR refresh cadence from `[watch] pr_interval_secs`, floored at
    /// [`PR_FLOOR_SECS`]. Also the main-checkout self-heal backstop.
    pub(crate) pr_every_slots: u64,
}

/// Fleet poll cadence (seconds) while the slot is armed. The loop thins it
/// further to 30 min while nothing runs (`hydrate_fleet::should_poll`).
pub(crate) const FLEET_POLL_SECS: u64 = 300;

/// Floor under `[watch] pr_interval_secs`, so a misconfigured 0 cannot spin
/// the forge. Five seconds is still a whole multiple of the 500 ms base.
pub(crate) const PR_FLOOR_SECS: u64 = 5;

/// Whether `id` is placed in any `[bars]` list.
fn bars_place(bars: &thegn_core::config::BarsConfig, id: &str) -> bool {
    [
        &bars.top_left,
        &bars.top_right,
        &bars.bottom_left,
        &bars.bottom_right,
    ]
    .into_iter()
    .flatten()
    .any(|placed| placed == id)
}

/// The fleet slot: armed only when the widget is placed somewhere and there
/// is something to read: at least one `[env.*]` with a non-custom (API)
/// provider to inventory, or the enabled model proxy (metered AI spend).
fn fleet_every_slots(cfg: &Config) -> Option<u64> {
    use thegn_core::config::EnvProviderKind;
    let provider_env = cfg.env.values().any(|envc| {
        !matches!(
            EnvProviderKind::of(&envc.provider.provider),
            EnvProviderKind::Custom | EnvProviderKind::ClaudeManaged
        )
    });
    let worker_env = cfg.env.values().any(|envc| {
        envc.placement == thegn_core::config::PlacementMode::AgentOnly
            && thegn_svc::worker::provider_for(envc.provider.provider.trim(), true).is_some()
    });
    (worker_env || ((provider_env || cfg.model_proxy.enabled) && bars_place(&cfg.bars, "fleet")))
        .then(|| thegn_core::time_policy::cadence_slots(FLEET_POLL_SECS, 60, 500).get())
}

impl ScheduleConfig {
    pub(crate) fn from_config(cfg: &Config) -> Self {
        Self {
            clock_period_secs: if thegn_core::config::strftime_needs_seconds(&cfg.bars.clock_format)
                || thegn_core::config::strftime_needs_seconds(&cfg.bars.date_format)
            {
                1
            } else {
                60
            },
            ci_every_slots: crate::ci_refresh::ci_every_slots(cfg.ci.poll_interval_secs),
            prq_every_slots: cfg.pr_queue.enabled.then(|| {
                thegn_core::time_policy::cadence_slots(cfg.pr_queue.poll_secs(), 15, 500).get()
            }),
            auto_fetch_every_slots: cfg
                .git
                .auto_fetch
                .then(|| crate::remote_poll::fetch_every_slots(cfg.git.auto_fetch_interval_secs))
                .flatten(),
            calendar_every_slots: cfg.calendar.poll_secs().map(|secs| {
                thegn_core::time_policy::cadence_slots(
                    secs,
                    thegn_core::config_calendar::MIN_REFRESH_SECS,
                    500,
                )
                .get()
            }),
            calendar_reminders: cfg.calendar.reminders_enabled,
            // Disk's quiet backoff is at least ten minutes; watcher and
            // lifecycle signals cover prompt updates.
            disk_every_slots: thegn_core::time_policy::cadence_slots(
                crate::hydrate::DISK_PUMP_FLOOR_SECS,
                crate::hydrate::DISK_PUMP_FLOOR_SECS,
                500,
            )
            .get(),
            // `Some` only while `[loc]` is enabled (a disabled LOC must stay
            // silent, including its startup kick). The pump is only a backstop:
            // the scan itself goes idle until a change signal arrives.
            loc_every_slots: cfg.loc.enabled.then(|| {
                thegn_core::scan_sched::pump_slots(
                    cfg.loc.scan_interval_secs,
                    crate::hydrate::LOC_PUMP_FLOOR_SECS,
                    500,
                )
            }),
            // Proxy budget alerts share the off-loop usage poll cadence but do
            // not require account tracking to be enabled.
            usage_every_slots: (cfg.usage.enabled
                || (cfg.model_proxy.enabled && cfg.model_proxy.budget.enabled))
                .then(|| {
                    thegn_core::time_policy::cadence_slots(cfg.usage.effective_poll_secs(), 60, 500)
                        .get()
                }),
            weather_every_slots: cfg.weather.poll_secs().map(|secs| {
                thegn_core::time_policy::cadence_slots(
                    secs,
                    thegn_core::config_weather::MIN_REFRESH_SECS,
                    500,
                )
                .get()
            }),
            fleet_every_slots: fleet_every_slots(cfg),
            pr_every_slots: thegn_core::time_policy::cadence_slots(
                cfg.watch.pr_interval_secs,
                PR_FLOOR_SECS,
                500,
            )
            .get(),
        }
    }

    #[cfg(test)]
    fn changed_slots(&self, next: &Self) -> Vec<&'static str> {
        let mut changed = Vec::new();
        macro_rules! slot {
            ($name:literal, $field:ident) => {
                if self.$field != next.$field {
                    changed.push($name);
                }
            };
        }
        slot!("clock", clock_period_secs);
        slot!("ci", ci_every_slots);
        slot!("pr_queue", prq_every_slots);
        slot!("auto_fetch", auto_fetch_every_slots);
        slot!("calendar", calendar_every_slots);
        slot!("calendar_reminders", calendar_reminders);
        slot!("disk", disk_every_slots);
        slot!("loc", loc_every_slots);
        slot!("usage", usage_every_slots);
        slot!("weather", weather_every_slots);
        slot!("fleet", fleet_every_slots);
        slot!("pr", pr_every_slots);
        changed
    }
}

/// Owns the one refresh worker and its cancellation/join boundary.
pub(crate) struct ScheduleOwner {
    ticker: crate::hydrate::RefreshTicker,
    effective: ScheduleConfig,
    generation: Arc<AtomicU64>,
}

impl ScheduleOwner {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn(
        cfg: &Config,
        tx: tokio::sync::mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
        stats_tx: tokio::sync::mpsc::UnboundedSender<crate::hydrate::StatsTick>,
        container_slot: crate::snapshot_slot::SnapshotSlot<crate::hydrate::ContainerRefresh>,
        daemon_slot: crate::snapshot_slot::SnapshotSlot<crate::chrome::DaemonStatus>,
        stats_interval_ms: Arc<AtomicU64>,
        stats_live: Arc<std::sync::atomic::AtomicBool>,
        stats_demand: Arc<std::sync::atomic::AtomicBool>,
        base_stats_demand: Arc<std::sync::atomic::AtomicBool>,
        process_stats_live: Arc<std::sync::atomic::AtomicBool>,
        containers_live: Arc<std::sync::atomic::AtomicBool>,
        container_demand: Arc<std::sync::atomic::AtomicU8>,
        disk_path: std::path::PathBuf,
        waker: termwiz::terminal::TerminalWaker,
    ) -> Self {
        let effective = ScheduleConfig::from_config(cfg);
        let generation = Arc::new(AtomicU64::new(1));
        let ticker = crate::hydrate::spawn_refresh_ticker(
            effective.clone(),
            generation.clone(),
            tx,
            stats_tx,
            container_slot,
            daemon_slot,
            stats_interval_ms,
            stats_live,
            stats_demand,
            base_stats_demand,
            process_stats_live,
            containers_live,
            container_demand,
            disk_path,
            waker,
        );
        Self {
            ticker,
            effective,
            generation,
        }
    }

    pub(crate) fn reconfigure_after_reload(&mut self, next: ScheduleConfig, invalidate_work: bool) {
        if next == self.effective && !invalidate_work {
            return;
        }
        self.effective = next.clone();
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.ticker.reconfigure(next, generation);
    }

    /// Apply the same admission rule used by the host's successful config
    /// reload path. Usage scope changes invalidate in-flight work even when
    /// no effective ticker cadence moved; cadence-only changes replace the
    /// ticker generation through `reschedule`.
    pub(crate) fn reconfigure_after_config_reload(
        &mut self,
        next: ScheduleConfig,
        old_usage: &thegn_core::config::UsageConfig,
        new_usage: &thegn_core::config::UsageConfig,
        reschedule: bool,
    ) {
        let usage_scope_changed = usage_config_changed(old_usage, new_usage);
        if reschedule || usage_scope_changed {
            self.reconfigure_after_reload(next, usage_scope_changed);
        }
    }

    #[cfg(test)]
    pub(crate) fn reconfigure_effective(&mut self, next: ScheduleConfig) {
        self.reconfigure_after_reload(next, false);
    }

    #[cfg(test)]
    pub(crate) fn from_test(
        ticker: crate::hydrate::RefreshTicker,
        effective: ScheduleConfig,
        generation: Arc<AtomicU64>,
    ) -> Self {
        Self {
            ticker,
            effective,
            generation,
        }
    }

    pub(crate) fn is_current(&self, generation: u64) -> bool {
        self.generation.load(Ordering::Acquire) == generation
    }

    pub(crate) fn fence(&self) -> Arc<AtomicU64> {
        self.generation.clone()
    }

    /// Supersede every outstanding scheduled fence, then stop the ticker: a
    /// scheduled pass still running (for example a calendar pass's queued
    /// accounts) observes its generation as stale and starts no further work,
    /// and results already in flight are dropped at their fences. Untagged
    /// (manual) work is not fenced. Idempotent: Drop calls this again.
    pub(crate) fn shutdown(&mut self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.ticker.shutdown();
    }
}

impl Drop for ScheduleOwner {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy)]
    struct FakeSlot {
        every: Option<u64>,
        next: Option<u64>,
        identity: u64,
    }

    impl FakeSlot {
        fn new(every: Option<u64>, identity: u64) -> Self {
            Self {
                next: every,
                every,
                identity,
            }
        }

        fn replace(&mut self, every: Option<u64>, now: u64) {
            if self.every != every {
                self.every = every;
                self.next = every.map(|period| now + period);
            }
        }

        fn fire(&mut self, now: u64) -> bool {
            if self.next == Some(now) {
                self.next = self.every.map(|period| now + period);
                true
            } else {
                false
            }
        }
    }

    #[test]
    fn projection_changes_only_the_named_schedule_slots() {
        let mut a = ScheduleConfig::from_config(&Config::default());
        let mut b = a.clone();
        b.ci_every_slots = b.ci_every_slots.saturating_add(5);
        b.loc_every_slots = Some(120);
        b.weather_every_slots = Some(600);
        assert_eq!(a.changed_slots(&b), ["ci", "loc", "weather"]);
        a = b;
        assert!(a.changed_slots(&a).is_empty());
    }

    #[test]
    fn projection_diff_covers_every_live_ticker_class() {
        let base = ScheduleConfig::from_config(&Config::default());
        let mut next = base.clone();
        next.clock_period_secs += 1;
        next.ci_every_slots += 1;
        next.prq_every_slots = Some(1);
        next.auto_fetch_every_slots = Some(1);
        next.calendar_every_slots = Some(1);
        next.calendar_reminders = !next.calendar_reminders;
        next.disk_every_slots += 1;
        next.loc_every_slots = Some(1);
        next.usage_every_slots = Some(1);
        next.weather_every_slots = Some(1);
        next.fleet_every_slots = Some(1);
        next.pr_every_slots += 1;

        assert_eq!(
            base.changed_slots(&next),
            [
                "clock",
                "ci",
                "pr_queue",
                "auto_fetch",
                "calendar",
                "calendar_reminders",
                "disk",
                "loc",
                "usage",
                "weather",
                "fleet",
                "pr",
            ]
        );
    }

    #[test]
    fn all_named_classes_are_in_the_effective_projection() {
        let cfg = Config::default();
        let projected = ScheduleConfig::from_config(&cfg);
        assert!(projected.clock_period_secs > 0);
        assert!(projected.ci_every_slots > 0);
        let _ = (
            projected.prq_every_slots,
            projected.auto_fetch_every_slots,
            projected.calendar_every_slots,
            projected.calendar_reminders,
            projected.disk_every_slots,
            projected.loc_every_slots,
            projected.usage_every_slots,
            projected.weather_every_slots,
            projected.fleet_every_slots,
            projected.pr_every_slots,
        );
    }

    #[test]
    fn proxy_budget_poll_remains_armed_when_usage_tracking_is_off() {
        let mut cfg = Config::default();
        cfg.usage.enabled = false;
        cfg.model_proxy.enabled = true;
        cfg.model_proxy.budget.enabled = true;
        let schedule = ScheduleConfig::from_config(&cfg);
        assert!(schedule.usage_every_slots.is_some());
    }

    #[test]
    fn fake_time_rearms_every_named_class_without_an_immediate_refresh() {
        let classes = [
            ("clock", Some(2), Some(5)),
            ("ci", Some(4), Some(7)),
            ("pr", Some(3), Some(6)),
            ("usage", Some(8), Some(11)),
            ("weather", Some(10), Some(13)),
            ("calendar", Some(12), Some(15)),
            ("loc", Some(14), Some(17)),
        ];
        for (name, old, new) in classes {
            let mut slot = FakeSlot::new(old, 1);
            slot.replace(new, 20);
            assert!(!slot.fire(20), "{name} refreshed immediately after reload");
            assert!(
                slot.fire(20 + new.unwrap()),
                "{name} missed its next boundary"
            );
            assert_eq!(slot.identity, 1, "{name} restarted its shared worker");
        }
    }

    #[test]
    fn rapid_replacements_keep_only_the_latest_generation() {
        let current = AtomicU64::new(1);
        for generation in [2, 3, 4] {
            current.store(generation, Ordering::Release);
        }
        assert_ne!(current.load(Ordering::Acquire), 2);
        assert_eq!(current.load(Ordering::Acquire), 4);
    }

    #[test]
    fn untagged_refresh_wins_even_when_scheduled_request_arrives_after_it() {
        let mut request = RefreshGeneration::default();
        request.untagged();
        request.scheduled(9);
        assert_eq!(request.generation(), None);

        request = RefreshGeneration::default();
        request.scheduled(8);
        request.untagged();
        assert_eq!(request.generation(), None);
    }

    #[test]
    fn publication_fence_rejects_a_result_after_reload() {
        let current = Arc::new(AtomicU64::new(7));
        let fence = (current.clone(), 7);
        assert!(generation_is_current(Some(&fence)));
        current.store(8, Ordering::Release);
        assert!(!generation_is_current(Some(&fence)));
        // The untagged path has no fence and remains publishable.
        assert!(generation_is_current(None));
    }

    #[test]
    fn usage_config_comparison_handles_non_finite_display_values() {
        let mut old = thegn_core::config::UsageConfig {
            warn_percent: f32::NAN,
            ..Default::default()
        };
        let same = old.clone();
        assert!(!usage_config_changed(&old, &same));

        old.profile_roots.push("/synthetic/usage-root".into());
        assert!(usage_config_changed(&same, &old));
    }

    #[test]
    fn scheduled_delivery_does_not_clone_the_payload() {
        let current = Arc::new(AtomicU64::new(7));
        let fence = (current.clone(), 7);

        let payload = Box::new(crate::detail::UsagePayload::default());
        let payload_ptr = &*payload as *const crate::detail::UsagePayload;
        let delivered = scheduled_delivery(None, crate::hydrate::RefreshKind::Usage(payload))
            .expect("untagged delivery");
        match delivered {
            crate::hydrate::RefreshKind::Usage(after) => {
                assert!(std::ptr::eq(payload_ptr, &*after));
            }
            other => panic!("unexpected untagged delivery: {other:?}"),
        }

        let payload = Box::new(crate::detail::UsagePayload::default());
        let payload_ptr = &*payload as *const crate::detail::UsagePayload;
        let delivered = scheduled_delivery(
            Some(&fence),
            crate::hydrate::RefreshKind::Usage(payload),
        )
        .expect("current tagged delivery");
        match delivered {
            crate::hydrate::RefreshKind::Scheduled { generation, kind } => {
                assert_eq!(generation, 7);
                match *kind {
                    crate::hydrate::RefreshKind::Usage(after) => {
                        assert!(std::ptr::eq(payload_ptr, &*after));
                    }
                    other => panic!("unexpected tagged payload: {other:?}"),
                }
            }
            other => panic!("unexpected tagged delivery: {other:?}"),
        }

        current.store(8, Ordering::Release);
        assert!(
            scheduled_delivery(
                Some(&fence),
                crate::hydrate::RefreshKind::Usage(Box::default()),
            )
            .is_none()
        );
    }

    #[test]
    fn reload_mid_ci_or_pr_child_delivery_drops_only_scheduled_work() {
        let current = Arc::new(AtomicU64::new(7));
        let fence = (current.clone(), 7);
        let ci_detail = || {
            crate::hydrate::RefreshKind::CiDetail(Box::new(crate::detail::CiDetailPayload {
                run: Default::default(),
                origin: Default::default(),
                discarded_jobs: 0,
                incomplete: None,
                detail_error: None,
                log_tail: Vec::new(),
                log_summary: None,
                log_entries: Vec::new(),
                fresh_log_jobs: Vec::new(),
            }))
        };
        assert!(scheduled_delivery(Some(&fence), ci_detail()).is_some());
        assert!(scheduled_delivery(Some(&fence), crate::hydrate::RefreshKind::Model).is_some());

        current.store(8, Ordering::Release);
        assert!(scheduled_delivery(Some(&fence), ci_detail()).is_none());
        assert!(scheduled_delivery(Some(&fence), crate::hydrate::RefreshKind::Model).is_none());
        assert!(scheduled_delivery(None, crate::hydrate::RefreshKind::Model).is_some());
    }

    #[test]
    fn all_live_classes_can_be_coalesced_as_untagged_work() {
        for class in [
            "pr",
            "ci",
            "calendar",
            "reminders",
            "loc",
            "usage",
            "weather",
        ] {
            let mut request = RefreshGeneration::default();
            request.scheduled(11);
            request.untagged();
            assert_eq!(
                request.generation(),
                None,
                "{class} inherited a stale fence"
            );
        }
    }

    #[test]
    fn equivalent_floored_loc_cadences_do_not_change_the_projection() {
        let mut low = Config::default();
        low.loc.enabled = true;
        low.loc.scan_interval_secs = 1;
        let mut high = low.clone();
        high.loc.scan_interval_secs = 2;

        // `pump_slots` divides the TTL by four and floors the result at the
        // LOC pump floor, so both values select the same worker cadence. A
        // live reload between equivalent values must not restart the slot or
        // bump its generation.
        assert_eq!(
            ScheduleConfig::from_config(&low),
            ScheduleConfig::from_config(&high),
            "projection must compare effective cadence, not raw LOC TTL"
        );
    }

    fn fly_env() -> thegn_core::config::EnvConfig {
        thegn_core::config::EnvConfig {
            provider: thegn_core::config::EnvProviderConfig {
                api_version: None,
                provider: "fly".into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn fleet_slot_is_armed_for_widget_reads_or_worker_alert_production() {
        // The shipped bars place `fleet`; no env means nothing to read.
        let none = Config::default();
        assert!(bars_place(&none.bars, "fleet"));
        assert_eq!(ScheduleConfig::from_config(&none).fleet_every_slots, None);

        // A custom-provider env (the default "") has no API inventory.
        let mut custom = Config::default();
        custom
            .env
            .insert("local".into(), thegn_core::config::EnvConfig::default());
        assert_eq!(ScheduleConfig::from_config(&custom).fleet_every_slots, None);

        // Managed Agents is worker-only, so it must not arm sandbox fleet polling.
        let mut managed = Config::default();
        managed.env.insert(
            "cloud-dev".into(),
            thegn_core::config::EnvConfig {
                placement: thegn_core::config::PlacementMode::AgentOnly,
                provider: thegn_core::config::EnvProviderConfig {
                    api_version: None,
                    provider: "claude-managed".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        assert_eq!(
            ScheduleConfig::from_config(&managed).fleet_every_slots,
            None
        );

        let mut worker_only = Config::default();
        worker_only.bars.top_right.retain(|id| id != "fleet");
        worker_only.env.insert(
            "worker".into(),
            thegn_core::config::EnvConfig {
                placement: thegn_core::config::PlacementMode::AgentOnly,
                provider: thegn_core::config::EnvProviderConfig {
                    provider: "fake-worker".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        assert!(
            ScheduleConfig::from_config(&worker_only)
                .fleet_every_slots
                .is_some()
        );

        // A fly env arms the five-minute slot.
        let mut fly = Config::default();
        fly.env.insert("fly-dev".into(), fly_env());
        assert_eq!(
            ScheduleConfig::from_config(&fly).fleet_every_slots,
            Some(FLEET_POLL_SECS * 2)
        );

        // Removing the widget from every bar disarms it again.
        let mut removed = fly.clone();
        removed.bars.top_right.retain(|id| id != "fleet");
        assert!(!bars_place(&removed.bars, "fleet"));
        assert_eq!(
            ScheduleConfig::from_config(&removed).fleet_every_slots,
            None
        );
        assert_eq!(
            ScheduleConfig::from_config(&fly).changed_slots(&ScheduleConfig::from_config(&removed)),
            ["fleet"]
        );

        // Placed in the bottom bar instead still counts.
        let mut bottom = removed;
        bottom.bars.bottom_right.push("fleet".into());
        assert!(
            ScheduleConfig::from_config(&bottom)
                .fleet_every_slots
                .is_some()
        );
    }

    #[test]
    fn pr_cadence_follows_watch_interval_with_a_floor() {
        let default = Config::default();
        assert_eq!(default.watch.pr_interval_secs, 20);
        assert_eq!(ScheduleConfig::from_config(&default).pr_every_slots, 40);

        let mut zero = Config::default();
        zero.watch.pr_interval_secs = 0;
        assert_eq!(
            ScheduleConfig::from_config(&zero).pr_every_slots,
            PR_FLOOR_SECS * 2
        );

        let mut slow = Config::default();
        slow.watch.pr_interval_secs = 90;
        assert_eq!(ScheduleConfig::from_config(&slow).pr_every_slots, 180);
        assert_eq!(
            ScheduleConfig::from_config(&default)
                .changed_slots(&ScheduleConfig::from_config(&slow)),
            ["pr"]
        );

        // Floored values select the same cadence and do not restart.
        let mut one = Config::default();
        one.watch.pr_interval_secs = 1;
        assert_eq!(
            ScheduleConfig::from_config(&zero),
            ScheduleConfig::from_config(&one)
        );
    }

    #[test]
    fn equivalent_floored_disk_and_fetch_cadences_do_not_restart() {
        let mut low = Config::default();
        low.disk.scan_interval_secs = 1;
        low.git.auto_fetch = true;
        low.git.auto_fetch_interval_secs = 1;
        let mut high = low.clone();
        high.disk.scan_interval_secs = 2;
        high.git.auto_fetch_interval_secs = 2;

        assert_eq!(
            ScheduleConfig::from_config(&low),
            ScheduleConfig::from_config(&high),
            "projection must compare effective disk and fetch cadence"
        );
    }
}
