//! Threshold alerts for AI-account usage windows — "you are at 91% of your
//! weekly limit" (roadmap V 300).
//!
//! Pure, and a deliberate sibling of [`crate::resource_alert`] rather than a
//! second opinion: the same `sustain` / `repeat` / `clear_margin` /
//! `notify_clear` rules, the same [`AlertLevel`] and [`AlertRule`] types, worded
//! the same way in config. Two threshold systems that behave differently is how
//! a user learns to distrust both.
//!
//! It is a separate module because the *keying* differs and that is not a small
//! detail. `resource_alert` latches a fixed array of eight metrics known at
//! compile time; the accounts and windows here are discovered at runtime and
//! come and go (a login is added, a home is unplugged, a provider starts
//! reporting a new window). So latches live in a map and are pruned against each
//! observation, or the map would grow for the life of the process.
//!
//! The rules, restated for this domain:
//!
//! 1. **Rising edge, sustained.** Crossing a threshold fires once `sustain_secs`
//!    has passed at that level. With the default `sustain_secs = 0` a crossing
//!    fires on the poll that sees it — usage moves in poll-sized steps, so
//!    there is no spike to debounce, only a bad response to guard against.
//! 2. **Standing alert repeats** every `repeat_secs`, so a limit you are sitting
//!    against doesn't go quiet. `0` disables repeats.
//! 3. **Clearing needs a real retreat** — `clear_margin` below the threshold —
//!    so a window hovering on the line cannot flap. In practice a window clears
//!    because it *reset* (back to ~0%), which clears this easily.
//! 4. **An unreadable account is not an observation.** A row that is `Loading`
//!    or `Unavailable` leaves its latches exactly as they were: a network blip
//!    must not read as "recovered", and must not re-fire on return either.

use crate::resource_alert::{AlertLevel, AlertRule};
use crate::usage::{AccountUsage, UsageAlertsConfig, UsageState, UsageWindow};
use std::collections::HashMap;

/// Something worth telling the user about one window.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageAlertEvent {
    /// The account's stable key, used by the in-process latch.
    pub account_key: String,
    /// Display label, for the message text.
    pub account_label: String,
    /// Window label (`"5h"`, `"weekly"`).
    pub window: String,
    /// The new level. [`AlertLevel::Ok`] means the alert cleared.
    pub level: AlertLevel,
    pub used_percent: f32,
    pub threshold: f32,
    /// Absolute reset deadline, epoch seconds, when known — the single most
    /// useful thing to put in the message.
    pub resets_at: Option<i64>,
    /// True when this is a periodic re-fire of a standing alert rather than a
    /// fresh crossing, so the host can word it differently or drop it.
    pub repeat: bool,
    /// Rounded reset period whose claims ended when this event was emitted.
    /// Set only on an authoritative rollover clear.
    pub ended_period: Option<i64>,
}

impl UsageAlertEvent {
    /// The in-process latch key for one account window.
    pub fn key(&self) -> String {
        format!("{}#{}", self.account_key, self.window)
    }

    /// Durable inbox claim for one account window, level and reset period.
    /// Reset timestamps are rounded to 15 minutes to absorb provider jitter.
    pub fn claim_key(&self) -> String {
        let level = match self.level {
            AlertLevel::Warn => "warn",
            AlertLevel::Critical => "critical",
            AlertLevel::Ok => "ok",
        };
        let period = self.resets_at.map_or_else(
            || "none".to_string(),
            |at| ((at + 450) / 900 * 900).to_string(),
        );
        format!(
            "usage:{}#{}#{}#{}",
            self.account_key, self.window, level, period
        )
    }

    /// Toast/inbox text, e.g.
    /// `claude work: 5h window at 91% (limit 90%) — resets in 2h 14m`.
    pub fn message(&self, now: i64) -> String {
        if self.level == AlertLevel::Ok {
            return format!(
                "{}: {} window back to {:.0}%",
                self.account_label, self.window, self.used_percent
            );
        }
        let resets = crate::usage::fmt_resets_in(self.resets_at, now)
            .map(|r| format!(" \u{2014} resets in {r}"))
            .unwrap_or_default();
        format!(
            "{}: {} window at {:.0}% (limit {:.0}%){resets}",
            self.account_label, self.window, self.used_percent, self.threshold
        )
    }
}

/// One window's latch. Mirrors `resource_alert`'s private `Latch`.
#[derive(Debug, Clone, Default)]
struct Latch {
    /// The level currently being held, pending `sustain_secs`.
    candidate: AlertLevel,
    /// The level actually announced.
    fired: AlertLevel,
    since_ms: u64,
    last_fired_ms: u64,
    seen: bool,
    missing_since_ms: Option<u64>,
    reset_period: Option<i64>,
    reset_at: Option<i64>,
    /// The owning account's key, so pruning can tell whose latch this is
    /// without parsing the map key (account keys may themselves contain `#`).
    account_key: String,
}

const PRUNE_GRACE_MS: u64 = 120_000;

/// The rolling alert state. One per process; feed it every poll.
#[derive(Debug, Clone, Default)]
pub struct UsageAlertState {
    latches: HashMap<String, Latch>,
}

/// The map key for one window of one account.
fn latch_key(account: &AccountUsage, w: &UsageWindow) -> String {
    format!("{}#{}", account.key, w.label)
}

impl UsageAlertState {
    pub fn new() -> Self {
        Self::default()
    }

    /// The level currently announced for one window — for tinting a readout
    /// without re-deriving the state machine.
    pub fn level(&self, account: &AccountUsage, w: &UsageWindow) -> AlertLevel {
        self.latches
            .get(&latch_key(account, w))
            .map(|l| l.fired)
            .unwrap_or_default()
    }

    /// Fold one gather into the state, returning whatever should be announced.
    ///
    /// `now_ms` is wall-clock milliseconds. A backwards jump (suspend, NTP step)
    /// is clamped to a zero elapsed time rather than underflowing into a
    /// spuriously-sustained alert — same as `resource_alert`.
    pub fn observe(
        &mut self,
        accounts: &[AccountUsage],
        cfg: &UsageAlertsConfig,
        now_ms: u64,
    ) -> Vec<UsageAlertEvent> {
        if !cfg.enabled {
            // Drop every latch so re-enabling starts clean rather than
            // immediately firing a stale standing alert.
            self.latches.clear();
            return Vec::new();
        }
        let sustain_ms = u64::from(cfg.sustain_secs) * 1000;
        let repeat_ms = u64::from(cfg.repeat_secs) * 1000;
        let margin = cfg.clear_margin.clamp(0.0, 0.9);
        let rule = cfg.used;

        let mut out = Vec::new();
        // Rule 4: only readable accounts are observations. An unreadable one
        // contributes no keys here — and crucially is NOT pruned below either,
        // so a network blip preserves its latches instead of clearing them.
        let mut observed: Vec<(String, &AccountUsage, &UsageWindow)> = Vec::new();
        let mut unreadable: Vec<&AccountUsage> = Vec::new();
        for a in accounts {
            if a.state == UsageState::Ok {
                for w in &a.windows {
                    let key = latch_key(a, w);
                    // Two windows sharing a label share a latch. Feeding both
                    // would fire on the hot one and clear on the cool one every
                    // poll, so the latch sees only the most-consumed of them.
                    match observed.iter_mut().find(|(k, _, _)| *k == key) {
                        Some(slot) if w.used_percent > slot.2.used_percent => *slot = (key, a, w),
                        Some(_) => {}
                        None => observed.push((key, a, w)),
                    }
                }
            } else {
                unreadable.push(a);
            }
        }

        for (key, account, w) in &observed {
            let v = w.used_percent;
            let now_level = if breaches(&rule, v, AlertLevel::Critical) {
                AlertLevel::Critical
            } else if breaches(&rule, v, AlertLevel::Warn) {
                AlertLevel::Warn
            } else {
                AlertLevel::Ok
            };

            let l = self.latches.entry(key.clone()).or_default();
            l.missing_since_ms = None;
            if l.account_key != account.key {
                l.account_key.clone_from(&account.key);
            }
            let observed_reset_at = w.resets_at;
            let reset_period = observed_reset_at.map(|at| (at + 450) / 900);
            // Providers may omit reset metadata for one poll. Preserve the
            // known period through that gap so the latch and durable claim do
            // not flap between a timestamp and `none`.
            let reset_period = reset_period.or(l.reset_period);
            // A changed timestamp is not enough to prove rollover: providers
            // can add or correct metadata before the previously known deadline.
            // Require the old deadline to have elapsed before resetting a latch.
            let period_rolled = l.seen
                && l.reset_period
                    .is_some_and(|old| reset_period.is_some_and(|new| new > old))
                && l.reset_at.is_some_and(|old| (now_ms / 1000) as i64 >= old);
            let ended_period = if period_rolled {
                l.reset_period.map(|period| period * 900)
            } else {
                None
            };
            let period_cleared =
                period_rolled && l.fired > AlertLevel::Ok && now_level == AlertLevel::Ok;
            if period_rolled {
                l.fired = AlertLevel::Ok;
                l.candidate = AlertLevel::Ok;
                l.since_ms = now_ms;
                l.last_fired_ms = now_ms;
            }
            l.reset_period = reset_period;
            if observed_reset_at.is_some() {
                l.reset_at = observed_reset_at;
            }
            // Rule 3: while an alert stands, "back to Ok" needs the retreat to
            // clear the threshold by `margin`, not merely to touch it.
            let effective = if l.fired > AlertLevel::Ok && now_level < l.fired {
                // A live config reload can disable the fired level. With no
                // threshold left to retreat past, the latch must release;
                // defaulting to 0 would demand `v < 0` and latch forever.
                let cleared = threshold(&rule, l.fired).is_none_or(|thr| v < thr * (1.0 - margin));
                if cleared { now_level } else { l.fired }
            } else {
                now_level
            };

            if !l.seen || effective != l.candidate {
                l.candidate = effective;
                l.since_ms = now_ms;
                l.seen = true;
            }
            let held = now_ms.saturating_sub(l.since_ms);
            let event_resets_at = w
                .resets_at
                .or_else(|| l.reset_period.map(|period| period * 900));
            let event = |level: AlertLevel, repeat: bool| UsageAlertEvent {
                account_key: account.key.clone(),
                account_label: account.account_label.clone(),
                window: w.label.clone(),
                level,
                used_percent: v,
                threshold: threshold(&rule, level).unwrap_or(0.0),
                resets_at: event_resets_at,
                repeat,
                ended_period: if level == AlertLevel::Ok {
                    ended_period
                } else {
                    None
                },
            };

            if period_cleared && effective == AlertLevel::Ok {
                // The window reset: the provider's own boundary is authoritative,
                // so the clear needs no `sustain_secs` debounce.
                out.push(event(AlertLevel::Ok, false));
            } else if effective > l.fired {
                // Rule 1: rising edge, but only once it has been sustained.
                if held >= sustain_ms {
                    l.fired = effective;
                    l.last_fired_ms = now_ms;
                    out.push(event(effective, false));
                }
            } else if effective < l.fired {
                // Clearing is sustained too, so a brief dip doesn't cancel a
                // real, ongoing alert.
                if held >= sustain_ms {
                    l.fired = effective;
                    l.last_fired_ms = now_ms;
                    // The host always needs the clear edge to re-arm the
                    // durable claim. It gates only the visible clear toast on
                    // `notify_clear`.
                    out.push(event(effective, false));
                }
            } else if l.fired > AlertLevel::Ok
                && repeat_ms > 0
                && now_ms.saturating_sub(l.last_fired_ms) >= repeat_ms
            {
                // Rule 2: standing alert, periodic reminder.
                l.last_fired_ms = now_ms;
                out.push(event(l.fired, true));
            }
        }

        // Prune latches for windows that are gone for good — an account removed
        // from config, or a provider that stopped reporting a window. Latches
        // belonging to an account that merely failed to read this round are
        // kept: that is a blip, not a removal.
        let live: std::collections::HashSet<&str> =
            observed.iter().map(|(k, _, _)| k.as_str()).collect();
        self.latches.retain(|k, latch| {
            if live.contains(k.as_str()) || unreadable.iter().any(|a| a.key == latch.account_key) {
                return true;
            }
            let missing_since = latch.missing_since_ms.get_or_insert(now_ms);
            now_ms.saturating_sub(*missing_since) < PRUNE_GRACE_MS
        });
        out
    }
}

/// The threshold for `level`, or `None` when that level is disabled (`0`).
///
/// With both levels enabled, a critical line set below the warn line is
/// raised to the warn line — the same clamp `usage::tone_at` applies to the
/// gauges — so a Critical alert never fires while every bar still renders
/// below its warn colour.
fn threshold(rule: &AlertRule, level: AlertLevel) -> Option<f32> {
    let enabled = |v: f32| (v > 0.0 && v.is_finite()).then_some(v);
    match level {
        AlertLevel::Warn => enabled(rule.warn),
        AlertLevel::Critical => {
            let crit = enabled(rule.critical)?;
            Some(enabled(rule.warn).map_or(crit, |warn| crit.max(warn)))
        }
        AlertLevel::Ok => None,
    }
}

/// Whether `v` is at or past `level`'s threshold. Usage is always an
/// "over is bad" metric, so there is no direction to resolve.
fn breaches(rule: &AlertRule, v: f32, level: AlertLevel) -> bool {
    threshold(rule, level).is_some_and(|t| v >= t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::UsageWindow;

    fn cfg() -> UsageAlertsConfig {
        UsageAlertsConfig {
            sustain_secs: 0,
            repeat_secs: 0,
            clear_margin: 0.05,
            used: AlertRule {
                warn: 75.0,
                critical: 90.0,
            },
            ..Default::default()
        }
    }

    fn account(key: &str, pct: f32) -> AccountUsage {
        let mut a = AccountUsage::ok(
            "claude",
            "work",
            None,
            vec![UsageWindow::new("5h", pct, Some(1_700_000_000))],
        );
        a.key = key.to_string();
        a
    }

    #[test]
    fn crossing_fires_once_then_stays_quiet() {
        let mut s = UsageAlertState::new();
        assert!(s.observe(&[account("a", 50.0)], &cfg(), 0).is_empty());
        let ev = s.observe(&[account("a", 80.0)], &cfg(), 1000);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].level, AlertLevel::Warn);
        assert_eq!(ev[0].threshold, 75.0);
        assert!(!ev[0].repeat);
        // Still warn, still climbing — no second announcement.
        assert!(s.observe(&[account("a", 85.0)], &cfg(), 2000).is_empty());
        // Escalation to critical is its own event.
        let ev = s.observe(&[account("a", 95.0)], &cfg(), 3000);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].level, AlertLevel::Critical);
        assert_eq!(ev[0].threshold, 90.0);
    }

    #[test]
    fn critical_below_warn_is_clamped_to_the_warn_line() {
        // `tone_at` renders 85% green under warn=90/crit=80; the alert must
        // not call it Critical.
        let c = UsageAlertsConfig {
            used: AlertRule {
                warn: 90.0,
                critical: 80.0,
            },
            ..cfg()
        };
        let mut s = UsageAlertState::new();
        assert!(s.observe(&[account("a", 85.0)], &c, 0).is_empty());
        let ev = s.observe(&[account("a", 92.0)], &c, 1000);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].level, AlertLevel::Critical);
        assert_eq!(ev[0].threshold, 90.0);
        // Critical alone (warn disabled) keeps its raw line.
        let solo = UsageAlertsConfig {
            used: AlertRule {
                warn: 0.0,
                critical: 80.0,
            },
            ..cfg()
        };
        let ev = UsageAlertState::new().observe(&[account("a", 85.0)], &solo, 0);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].level, AlertLevel::Critical);
        assert_eq!(ev[0].threshold, 80.0);
    }

    #[test]
    fn clearing_needs_a_real_retreat() {
        let mut s = UsageAlertState::new();
        s.observe(&[account("a", 95.0)], &cfg(), 0);
        // 88% is below the 90% critical line but inside the 5% clear margin
        // (needs < 85.5), so the critical alert stands rather than flapping.
        assert!(s.observe(&[account("a", 88.0)], &cfg(), 1000).is_empty());
        assert_eq!(
            s.level(&account("a", 88.0), &UsageWindow::new("5h", 0.0, None)),
            AlertLevel::Critical
        );
        // A genuine retreat past the margin steps down to warn, and that is
        // worth announcing (it is still an alert).
        let ev = s.observe(&[account("a", 80.0)], &cfg(), 2000);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].level, AlertLevel::Warn);
        // Core emits the clear edge even with default config so the host can
        // re-arm the durable claim; the host alone gates its toast.
        let ev = s.observe(&[account("a", 5.0)], &cfg(), 3000);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].level, AlertLevel::Ok);
        assert_eq!(
            s.level(&account("a", 5.0), &UsageWindow::new("5h", 0.0, None)),
            AlertLevel::Ok
        );
    }

    #[test]
    fn notify_clear_announces_the_window_reset() {
        let c = UsageAlertsConfig {
            notify_clear: true,
            ..cfg()
        };
        let mut s = UsageAlertState::new();
        s.observe(&[account("a", 95.0)], &c, 0);
        let ev = s.observe(&[account("a", 2.0)], &c, 1000);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].level, AlertLevel::Ok);
        assert!(ev[0].message(0).contains("back to 2%"));
    }

    #[test]
    fn standing_alerts_repeat_on_cadence_only() {
        let c = UsageAlertsConfig {
            repeat_secs: 60,
            ..cfg()
        };
        let mut s = UsageAlertState::new();
        s.observe(&[account("a", 95.0)], &c, 0);
        // Too soon.
        assert!(s.observe(&[account("a", 96.0)], &c, 30_000).is_empty());
        let ev = s.observe(&[account("a", 96.0)], &c, 60_000);
        assert_eq!(ev.len(), 1);
        assert!(ev[0].repeat);
        // `repeat_secs = 0` disables repeats entirely.
        let mut s = UsageAlertState::new();
        s.observe(&[account("a", 95.0)], &cfg(), 0);
        assert!(
            s.observe(&[account("a", 96.0)], &cfg(), 10_000_000)
                .is_empty()
        );
    }

    #[test]
    fn disabling_the_fired_level_by_reload_releases_the_latch() {
        // Regression: a reload that disables the fired level made the clear
        // check `v < 0`, so the alert never cleared and kept repeating.
        let mut c = UsageAlertsConfig {
            repeat_secs: 60,
            ..cfg()
        };
        let mut s = UsageAlertState::new();
        let ev = s.observe(&[account("a", 95.0)], &c, 0);
        assert_eq!(ev[0].level, AlertLevel::Critical);
        c.used.critical = 0.0;
        let ev = s.observe(&[account("a", 50.0)], &c, 1000);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].level, AlertLevel::Ok);
        assert_eq!(
            s.level(&account("a", 50.0), &UsageWindow::new("5h", 0.0, None)),
            AlertLevel::Ok
        );
        // No zero-threshold reminders afterwards.
        assert!(s.observe(&[account("a", 50.0)], &c, 120_000).is_empty());
    }

    #[test]
    fn sustain_holds_a_crossing_until_it_persists() {
        let c = UsageAlertsConfig {
            sustain_secs: 30,
            ..cfg()
        };
        let mut s = UsageAlertState::new();
        assert!(s.observe(&[account("a", 95.0)], &c, 0).is_empty());
        assert!(s.observe(&[account("a", 95.0)], &c, 10_000).is_empty());
        assert_eq!(s.observe(&[account("a", 95.0)], &c, 30_000).len(), 1);
    }

    #[test]
    fn an_unreadable_account_is_not_an_observation() {
        let mut s = UsageAlertState::new();
        s.observe(&[account("a", 95.0)], &cfg(), 0);
        let mut down = AccountUsage::unavailable("claude", "work", "fetch failed");
        down.key = "a".into();
        // A network blip announces nothing...
        assert!(s.observe(&[down.clone()], &cfg(), 1000).is_empty());
        // ...and does not clear the latch, so recovery at the same level is
        // silent rather than re-firing an alert the user already saw.
        assert!(s.observe(&[account("a", 95.0)], &cfg(), 2000).is_empty());
    }

    #[test]
    fn latches_are_pruned_after_an_account_stays_away() {
        let mut s = UsageAlertState::new();
        s.observe(&[account("a", 95.0), account("b", 95.0)], &cfg(), 0);
        assert_eq!(s.latches.len(), 2);
        // Account "b" removed from config entirely — its latch goes with it,
        // or the map grows for the life of the process.
        s.observe(&[account("a", 95.0)], &cfg(), 1000);
        assert_eq!(s.latches.len(), 2);
        s.observe(&[account("a", 95.0)], &cfg(), PRUNE_GRACE_MS + 2_001);
        assert_eq!(s.latches.len(), 1);
        assert!(s.latches.contains_key("a#5h"));
    }

    #[test]
    fn identity_flap_does_not_refire() {
        let mut s = UsageAlertState::new();
        assert_eq!(s.observe(&[account("identity", 80.0)], &cfg(), 0).len(), 1);
        let home = s.observe(&[account("home", 80.0)], &cfg(), 1000);
        assert_eq!(home.len(), 1);
        assert_eq!(home[0].key(), "home#5h");
        let events = s.observe(&[account("identity", 80.0)], &cfg(), 2000);
        assert!(
            events.is_empty(),
            "identity returning within grace keeps its fired latch"
        );
    }

    #[test]
    fn reset_period_change_fires_for_the_new_period() {
        let mut s = UsageAlertState::new();
        let first = AccountUsage::ok(
            "claude",
            "work",
            None,
            vec![UsageWindow::new("5h", 80.0, Some(1_700_000_000))],
        );
        assert_eq!(s.observe(&[first], &cfg(), 0).len(), 1);
        let next = AccountUsage::ok(
            "claude",
            "work",
            None,
            vec![UsageWindow::new("5h", 80.0, Some(1_700_001_000))],
        );
        assert_eq!(s.observe(&[next], &cfg(), 1_700_000_000_000).len(), 1);
    }

    #[test]
    fn a_window_reset_emits_the_clear_edge() {
        // Regression: a real reset moves `resets_at` AND drops usage to ~0. The
        // period change used to zero the latch silently, so `notify_clear`
        // never announced the very event its docs name ("usually the window
        // resetting") and the host never got a clear edge to re-arm on.
        let c = UsageAlertsConfig {
            notify_clear: true,
            sustain_secs: 30,
            ..cfg()
        };
        let mut s = UsageAlertState::new();
        let before = AccountUsage::ok(
            "claude",
            "work",
            None,
            vec![UsageWindow::new("5h", 95.0, Some(1_700_000_000))],
        );
        s.observe(std::slice::from_ref(&before), &c, 1_700_000_000_000);
        assert_eq!(
            s.observe(std::slice::from_ref(&before), &c, 1_700_000_030_000)
                .len(),
            1
        );
        let after = AccountUsage::ok(
            "claude",
            "work",
            None,
            vec![UsageWindow::new("5h", 1.0, Some(1_700_018_000))],
        );
        let ev = s.observe(std::slice::from_ref(&after), &c, 1_700_001_001_000);
        assert_eq!(ev.len(), 1, "{ev:?}");
        assert_eq!(ev[0].level, AlertLevel::Ok);
        assert_eq!(ev[0].resets_at, Some(1_700_018_000));
        assert_eq!(ev[0].ended_period, Some(1_700_000_100));
        // And only once.
        assert!(s.observe(&[after], &c, 1_700_001_002_000).is_empty());
    }

    #[test]
    fn first_reset_metadata_does_not_bypass_sustained_margin_recovery() {
        let c = UsageAlertsConfig {
            sustain_secs: 30,
            ..cfg()
        };
        let mut s = UsageAlertState::new();
        let mut unknown = account("a", 76.0);
        unknown.windows[0].resets_at = None;
        assert!(s.observe(&[unknown.clone()], &c, 0).is_empty());
        assert_eq!(s.observe(&[unknown], &c, 30_000).len(), 1);

        assert!(s.observe(&[account("a", 74.0)], &c, 31_000).is_empty());
        assert!(s.observe(&[account("a", 74.0)], &c, 60_000).is_empty());
        assert_eq!(
            s.level(&account("a", 74.0), &UsageWindow::new("5h", 0.0, None)),
            AlertLevel::Warn
        );

        assert!(s.observe(&[account("a", 70.0)], &c, 61_000).is_empty());
        assert!(s.observe(&[account("a", 70.0)], &c, 90_999).is_empty());
        assert_eq!(
            s.observe(&[account("a", 70.0)], &c, 91_000)[0].level,
            AlertLevel::Ok
        );
    }

    #[test]
    fn corrected_reset_period_before_deadline_uses_recovery_debounce() {
        let c = UsageAlertsConfig {
            sustain_secs: 30,
            ..cfg()
        };
        let mut s = UsageAlertState::new();
        let before = AccountUsage::ok(
            "claude",
            "work",
            None,
            vec![UsageWindow::new("5h", 80.0, Some(1_700_001_000))],
        );
        // The crossing itself must be sustained before it fires.
        assert!(
            s.observe(std::slice::from_ref(&before), &c, 1_699_999_970_000)
                .is_empty()
        );
        assert_eq!(s.observe(&[before], &c, 1_700_000_000_000).len(), 1);
        let corrected = AccountUsage::ok(
            "claude",
            "work",
            None,
            vec![UsageWindow::new("5h", 70.0, Some(1_700_002_000))],
        );
        assert!(
            s.observe(std::slice::from_ref(&corrected), &c, 1_700_000_001_000)
                .is_empty()
        );
        assert!(
            s.observe(std::slice::from_ref(&corrected), &c, 1_700_000_030_999)
                .is_empty()
        );
        assert_eq!(
            s.observe(&[corrected], &c, 1_700_000_031_000)[0].level,
            AlertLevel::Ok
        );
    }

    #[test]
    fn unreadable_account_protects_only_its_own_latches() {
        // Regression: pruning matched latches to an unreadable account by the
        // `"{key}#"` prefix, so a failing account `claude:/p/a` kept alive the
        // latches of a removed account whose home path was `/p/a#b`.
        let mut s = UsageAlertState::new();
        s.observe(
            &[account("claude:/p/a", 95.0), account("claude:/p/a#b", 95.0)],
            &cfg(),
            0,
        );
        let mut down = AccountUsage::unavailable("claude", "work", "fetch failed");
        down.key = "claude:/p/a".into();
        s.observe(std::slice::from_ref(&down), &cfg(), 1000);
        s.observe(&[down], &cfg(), PRUNE_GRACE_MS + 2_001);
        assert_eq!(s.latches.len(), 1, "{:?}", s.latches.keys());
        assert!(s.latches.contains_key("claude:/p/a#5h"));
    }

    #[test]
    fn omitted_reset_metadata_keeps_the_current_claim_period() {
        let mut s = UsageAlertState::new();
        let first = s.observe(&[account("a", 80.0)], &cfg(), 0);
        let mut missing_reset = account("a", 85.0);
        missing_reset.windows[0].resets_at = None;
        let repeated = s.observe(
            &[missing_reset],
            &UsageAlertsConfig {
                repeat_secs: 1,
                ..cfg()
            },
            1_000,
        );
        assert_eq!(repeated.len(), 1);
        assert_eq!(first[0].claim_key(), repeated[0].claim_key());
    }

    #[test]
    fn duplicate_window_labels_share_one_latch_without_flapping() {
        // Regression: two windows with the same label (provider-authored, e.g.
        // two Antigravity pools both named "daily") were both folded into one
        // latch, so every poll fired Critical for the hot one and then cleared
        // it for the cool one — an alert and a clear on every poll.
        let mut a = account("a", 95.0);
        a.windows
            .push(UsageWindow::new("5h", 10.0, Some(1_700_000_000)));
        let mut s = UsageAlertState::new();
        let ev = s.observe(std::slice::from_ref(&a), &cfg(), 0);
        assert_eq!(ev.len(), 1, "{ev:?}");
        assert_eq!(ev[0].level, AlertLevel::Critical);
        assert_eq!(ev[0].used_percent, 95.0);
        assert!(s.observe(&[a], &cfg(), 1000).is_empty());
    }

    #[test]
    fn disabling_drops_every_latch() {
        let mut s = UsageAlertState::new();
        s.observe(&[account("a", 95.0)], &cfg(), 0);
        let off = UsageAlertsConfig {
            enabled: false,
            ..cfg()
        };
        assert!(s.observe(&[account("a", 95.0)], &off, 1000).is_empty());
        assert!(s.latches.is_empty());
        // Re-enabling starts clean and re-announces, rather than sitting on a
        // stale standing alert the user was never shown.
        assert_eq!(s.observe(&[account("a", 95.0)], &cfg(), 2000).len(), 1);
    }

    #[test]
    fn a_zero_rule_disables_that_level() {
        let c = UsageAlertsConfig {
            used: AlertRule {
                warn: 0.0,
                critical: 90.0,
            },
            ..cfg()
        };
        let mut s = UsageAlertState::new();
        // Warn is off, so 80% announces nothing.
        assert!(s.observe(&[account("a", 80.0)], &c, 0).is_empty());
        assert_eq!(s.observe(&[account("a", 95.0)], &c, 1000).len(), 1);
    }

    #[test]
    fn message_reads_as_a_sentence() {
        let now = 1_700_000_000;
        let ev = UsageAlertEvent {
            account_key: "claude:acc/org".into(),
            account_label: "blake@example.com (Acme)".into(),
            window: "7d".into(),
            level: AlertLevel::Critical,
            used_percent: 91.0,
            threshold: 90.0,
            resets_at: Some(now + 2 * 3600 + 14 * 60),
            repeat: false,
            ended_period: None,
        };
        assert_eq!(
            ev.message(now),
            "blake@example.com (Acme): 7d window at 91% (limit 90%) \u{2014} resets in 2h 14m"
        );
        assert_eq!(ev.key(), "claude:acc/org#7d");
        let unknown_period = UsageAlertEvent {
            level: AlertLevel::Warn,
            resets_at: None,
            ..ev.clone()
        };
        assert_eq!(
            unknown_period.claim_key(),
            "usage:claude:acc/org#7d#warn#none"
        );
        let cleared = UsageAlertEvent {
            level: AlertLevel::Ok,
            ..unknown_period
        };
        assert_eq!(cleared.claim_key(), "usage:claude:acc/org#7d#ok#none");
        assert!(
            ev.claim_key()
                .starts_with("usage:claude:acc/org#7d#critical#")
        );
        let jittered = UsageAlertEvent {
            used_percent: 99.0,
            resets_at: Some(ev.resets_at.unwrap() + 300),
            ..ev.clone()
        };
        assert_eq!(ev.claim_key(), jittered.claim_key());
        // No known reset → no dangling clause.
        let no_reset = UsageAlertEvent {
            resets_at: None,
            ..ev
        };
        assert_eq!(
            no_reset.message(now),
            "blake@example.com (Acme): 7d window at 91% (limit 90%)"
        );
    }
}
