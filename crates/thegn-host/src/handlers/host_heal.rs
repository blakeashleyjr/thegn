//! Background host-heal: when a `[host.*]` row is parked on `Failed(retryable)`
//! (a network flap survived every in-step retry), re-drive its bring-up on a
//! growing backoff until it recovers — the sticky-failed-state fix.
//!
//! Loop-side and I/O-free: the ticker's `RefreshKind::HostHeal` (15s) calls
//! [`on_heal_tick`] with the already-hydrated snapshots; due hosts get ONE
//! off-thread `ensure_host_ready` each (single-flight is guaranteed by the
//! flight registry + heartbeat arbitration in `host_flow`). Results ride the
//! existing `HostUiEvent` channel — a recovery flips the panel to ready and
//! `HostDrainOutcome::any_ready` clears the sticky `materialize_failed` /
//! `prewarm_failed` sets, so a stuck loading splash self-heals with no `[r]`.

use std::collections::HashMap;

use thegn_core::heal::HealSchedule;

use crate::handlers::host::HostRuntime;
use crate::host_ui::HostSnapshot;

/// How long a spawned heal may stay unaccounted-for before its inflight mark
/// expires (a Deferred/wedged drive must not block healing forever).
const INFLIGHT_TTL_SECS: i64 = 600;

pub(crate) struct HealState {
    schedule: HealSchedule,
    /// Per host-id: (attempts made, unix time of the last attempt — or of
    /// first seeing the failure, for attempt 0).
    attempts: HashMap<String, (u32, i64)>,
    /// Host-ids with a heal drive spawned and not yet observed finished.
    inflight: HashMap<String, i64>,
}

impl Default for HealState {
    fn default() -> Self {
        HealState {
            // The `[remote] heal_backoff_secs` schedule installed at config load.
            schedule: thegn_core::heal::active_schedule(),
            attempts: HashMap::new(),
            inflight: HashMap::new(),
        }
    }
}

impl HealState {
    /// Reconcile finished heals from the loop's live runtime view: an inflight
    /// host that is no longer provisioning either recovered (forget it) or
    /// failed again (bump its attempt counter). Returns hosts that recovered
    /// under our healing (for the status line).
    fn reconcile(&mut self, rt: &HostRuntime, now: i64) -> Vec<String> {
        let mut recovered = Vec::new();
        self.inflight.retain(|id, spawned| {
            match rt.state.get(id) {
                Some(v) if v.provisioning => now.saturating_sub(*spawned) < INFLIGHT_TTL_SECS,
                Some(v) if v.ready => {
                    self.attempts.remove(id);
                    recovered.push(id.clone());
                    false
                }
                Some(_) => {
                    // Finished and not ready: restamp the clock so the next
                    // (already-incremented-at-spawn) attempt waits its full
                    // backoff from the failure, not from the spawn.
                    if let Some(e) = self.attempts.get_mut(id) {
                        e.1 = now;
                    }
                    false
                }
                // No live view (drive deferred/died silently): expire by TTL.
                None => now.saturating_sub(*spawned) < INFLIGHT_TTL_SECS,
            }
        });
        recovered
    }

    /// Pure decision: which snapshot hosts are due a background re-drive now.
    fn due_hosts(&mut self, hosts: &[HostSnapshot], now: i64) -> Vec<String> {
        let mut due = Vec::new();
        for h in hosts {
            if h.state == "ready" && !h.provisioning && !self.inflight.contains_key(&h.id) {
                // Recovered outside our healing (a manual `[r]`/provision):
                // forget the old backoff so a LATER failure is a fresh first
                // sighting, not an instant re-drive on a stale escalated step.
                self.attempts.remove(&h.id);
                continue;
            }
            if h.state != "failed" || !h.retryable || h.provisioning {
                continue;
            }
            if self.inflight.contains_key(&h.id) {
                continue;
            }
            // First sighting of this failure: stamp attempt 0 and wait out the
            // first backoff step (never heal-storm the moment a host fails —
            // the in-step retry ladder just exhausted itself against it).
            let (attempt, last) = *self.attempts.entry(h.id.clone()).or_insert((0, now));
            if self.schedule.due(attempt, last, now) {
                due.push(h.name.clone());
                self.inflight.insert(h.id.clone(), now);
                let e = self.attempts.entry(h.id.clone()).or_insert((0, now));
                e.0 = e.0.saturating_add(1);
                e.1 = now;
            }
        }
        // Forget hosts gone from the snapshot list (host-remove, config edit):
        // a re-added host with the same id starts from a clean backoff, and the
        // maps do not grow with churn.
        self.attempts
            .retain(|id, _| hosts.iter().any(|h| &h.id == id));
        self.inflight
            .retain(|id, _| hosts.iter().any(|h| &h.id == id));
        due
    }

    /// A Ready completion is authoritative even if a later event has already
    /// moved the live view back to a failed state before the next heal tick.
    pub(crate) fn note_recoveries(&mut self, hosts: &[String]) {
        for host in hosts {
            self.attempts.remove(host);
        }
    }
}

/// The `RefreshKind::HostHeal` tick. Cheap when nothing is failed (one Vec
/// scan); spawns at most one off-thread drive per due host. Sets
/// `model.status` and returns true when a heal was spawned or a host
/// recovered (the loop marks the frame dirty).
pub(crate) fn on_heal_tick(
    st: &mut HealState,
    model: &mut crate::chrome::FrameModel,
    rt: &HostRuntime,
    cfg: &thegn_core::config::Config,
    host_ui: &crate::host_flow::HostUiTx,
) -> bool {
    let now = unix_now();
    let recovered = st.reconcile(rt, now);
    // `due_hosts` marks a due host as an attempt before we know whether a
    // drive can actually be spawned. Keep the prior backoff so a binding
    // rejection can restore it: an unavailable ticket must not burn attempts.
    let attempts_before = st.attempts.clone();
    let mut due = st.due_hosts(&model.panel.hosts, now);
    // A host whose `[host.*]` config no longer yields a binding gets no drive:
    // drop its inflight mark, restore its previous attempt count and keep it
    // out of the "retrying" status rather than reporting a bring-up that
    // never started.
    due.retain(|name| {
        if spawn_heal(name, cfg, host_ui) {
            return true;
        }
        if let Some(h) = model.panel.hosts.iter().find(|h| &h.name == name) {
            st.inflight.remove(&h.id);
            match attempts_before.get(&h.id) {
                Some(prev) => {
                    st.attempts.insert(h.id.clone(), *prev);
                }
                None => {
                    st.attempts.remove(&h.id);
                }
            }
        }
        false
    });
    if let Some(n) = recovered.first() {
        let name = n.strip_prefix("host:").unwrap_or(n);
        model.status = format!("host {name} recovered — retrying blocked worktrees");
        return true;
    }
    if !due.is_empty() {
        model.status = format!("host {}: retrying bring-up…", due.join(", "));
        return true;
    }
    false
}

/// One background re-drive. `BackgroundSkip` never installs anything without
/// consent; outcomes flow back through the shared `HostUiEvent` channel like
/// every other driver. Returns whether a drive was spawned (false when the
/// host's config no longer yields a binding).
fn spawn_heal(
    name: &str,
    cfg: &thegn_core::config::Config,
    host_ui: &crate::host_flow::HostUiTx,
) -> bool {
    let Some(binding) = cfg.host_binding(name) else {
        return false;
    };
    let ui = host_ui.clone();
    tokio::task::spawn_blocking(move || {
        let _ = crate::host_flow::ensure_host_ready(
            // best-effort: background heal drive: step failures surface via host events; the outer result is consent/abort
            &binding,
            crate::host_flow::ConsentPolicy::BackgroundSkip,
            &mut |_| {},
            Some(&ui),
            &mut |reach| thegn_svc::host::runner_for(reach),
        );
    });
    true
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| thegn_core::time_policy::saturating_i64(u128::from(d.as_secs())))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_flow::HostUiEvent;
    use thegn_core::host::{HostFailure, HostStep};

    /// A state pinned to the BUILT-IN schedule — immune to a `[remote]`
    /// override another test may have installed into the process global.
    fn test_state() -> HealState {
        HealState {
            schedule: HealSchedule::default(),
            attempts: HashMap::new(),
            inflight: HashMap::new(),
        }
    }

    fn failed_snap(name: &str, retryable: bool) -> HostSnapshot {
        HostSnapshot {
            name: name.into(),
            id: format!("host:{name}"),
            state: "failed".into(),
            retryable,
            ..Default::default()
        }
    }

    fn empty_rt() -> HostRuntime {
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        HostRuntime::new(rx)
    }

    fn rt_with(events: Vec<HostUiEvent>) -> HostRuntime {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        for e in events {
            tx.send(e).unwrap();
        }
        let mut rt = HostRuntime::new(rx);
        rt.drain_all(false);
        rt
    }

    #[test]
    fn no_failed_hosts_means_no_work() {
        let mut st = test_state();
        let ready = HostSnapshot {
            name: "a".into(),
            id: "host:a".into(),
            state: "ready".into(),
            ..Default::default()
        };
        assert!(st.due_hosts(&[ready], 1000).is_empty());
        assert!(st.attempts.is_empty(), "no tracking for healthy hosts");
    }

    #[test]
    fn first_sighting_waits_out_the_first_backoff_step() {
        let mut st = test_state(); // schedule [15,30,60,300]
        let snaps = [failed_snap("a", true)];
        assert!(
            st.due_hosts(&snaps, 1000).is_empty(),
            "stamped, not due yet"
        );
        assert!(st.due_hosts(&snaps, 1010).is_empty(), "still inside 15s");
        let due = st.due_hosts(&snaps, 1016);
        assert_eq!(due, vec!["a".to_string()], "due after the first step");
        assert!(st.inflight.contains_key("host:a"));
        // Inflight: no duplicate spawn while the drive runs.
        assert!(st.due_hosts(&snaps, 2000).is_empty());
    }

    #[test]
    fn non_retryable_and_provisioning_hosts_are_skipped() {
        let mut st = test_state();
        let mut perm = failed_snap("p", false);
        perm.error = "consent declined".into();
        let mut prov = failed_snap("q", true);
        prov.provisioning = true;
        assert!(st.due_hosts(&[perm, prov], 10_000).is_empty());
    }

    #[test]
    fn reconcile_recovery_resets_and_reports() {
        let mut st = test_state();
        let snaps = [failed_snap("a", true)];
        let _ = st.due_hosts(&snaps, 1000); // best-effort: test: the call's effect (stamping inflight state) is the point; the asserts below check it
        let due = st.due_hosts(&snaps, 1016);
        assert_eq!(due.len(), 1);
        let rt = rt_with(vec![HostUiEvent::Done {
            host: "host:a".into(),
            result: Ok(()),
        }]);
        let recovered = st.reconcile(&rt, 1020);
        assert_eq!(recovered, vec!["host:a".to_string()]);
        assert!(st.inflight.is_empty());
        assert!(st.attempts.is_empty(), "clean slate after recovery");
    }

    #[test]
    fn reconcile_refailure_bumps_attempts_toward_longer_backoff() {
        let mut st = test_state();
        let snaps = [failed_snap("a", true)];
        // best-effort: test: the call's effect (stamping inflight state) is the point; the asserts below check it
        let _ = st.due_hosts(&snaps, 1000); // stamp (0, 1000)
        assert_eq!(st.due_hosts(&snaps, 1016).len(), 1); // attempt 1 spawned
        let rt = rt_with(vec![HostUiEvent::Done {
            host: "host:a".into(),
            result: Err(HostFailure {
                step: HostStep::Connect,
                error: "still down".into(),
                retryable: true,
            }),
        }]);
        assert!(st.reconcile(&rt, 1020).is_empty());
        assert!(st.inflight.is_empty(), "finished attempt cleared");
        let (attempts, last) = st.attempts["host:a"];
        assert_eq!(attempts, 1, "one attempt made");
        assert_eq!(last, 1020, "clock restamped at the refailure");
        // Next attempt honors the LONGER step (30s at attempt 1), not 15s.
        assert!(st.due_hosts(&snaps, 1040).is_empty());
        assert_eq!(st.due_hosts(&snaps, 1051).len(), 1);
    }

    /// THE-3463: a host removed from config/DB is forgotten, so a re-added host
    /// with the same id starts at the first backoff step, not the escalated one.
    #[test]
    fn hosts_gone_from_the_snapshot_list_are_forgotten() {
        let mut st = test_state();
        let snaps = [failed_snap("a", true)];
        let _ = st.due_hosts(&snaps, 1000); // best-effort: test: stamps attempt 0; asserts below check the state
        assert_eq!(st.due_hosts(&snaps, 1016).len(), 1);
        assert!(st.attempts.contains_key("host:a"));
        assert!(st.inflight.contains_key("host:a"));

        // Host removed: the next tick no longer lists it.
        assert!(st.due_hosts(&[], 1020).is_empty());
        assert!(st.attempts.is_empty(), "attempts pruned");
        assert!(st.inflight.is_empty(), "inflight pruned");

        // Re-added and failing again: a fresh first sighting (attempt 0).
        assert!(st.due_hosts(&snaps, 1030).is_empty());
        assert_eq!(st.attempts["host:a"], (0, 1030));
        assert_eq!(
            st.due_hosts(&snaps, 1046).len(),
            1,
            "first 15s step, not 30s"
        );
    }

    #[test]
    fn recovery_outside_healing_resets_the_backoff() {
        let mut st = test_state();
        let failed = [failed_snap("a", true)];
        let _ = st.due_hosts(&failed, 1000); // best-effort: test: stamps attempt 0
        assert_eq!(st.due_hosts(&failed, 1016).len(), 1); // attempt 1 spawned
        // The heal drive's mark expires; the user then recovers the host by hand.
        let _ = st.reconcile(&empty_rt(), 1016 + INFLIGHT_TTL_SECS + 1); // best-effort: test: clears the inflight mark
        let ready = HostSnapshot {
            state: "ready".into(),
            ..failed_snap("a", true)
        };
        assert!(st.due_hosts(&[ready], 5000).is_empty());
        assert!(st.attempts.is_empty(), "recovered host forgets its backoff");
        // Much later it fails again: a fresh first sighting, not an instant drive.
        assert!(st.due_hosts(&failed, 90_000).is_empty());
        assert_eq!(st.due_hosts(&failed, 90_016).len(), 1);
    }

    #[test]
    fn intermediate_checkpoint_and_failure_preserve_the_backoff() {
        let mut st = test_state();
        let failed = [failed_snap("a", true)];
        assert!(st.due_hosts(&failed, 1000).is_empty());
        assert_eq!(st.due_hosts(&failed, 1016).len(), 1);
        let rt = rt_with(vec![HostUiEvent::Done {
            host: "host:a".into(),
            result: Err(HostFailure {
                step: HostStep::Connect,
                error: "image resolution failed after checkpoint".into(),
                retryable: true,
            }),
        }]);
        assert!(st.reconcile(&rt, 1020).is_empty());

        let checkpoint = HostSnapshot {
            state: "runtime_ready".into(),
            ..failed_snap("a", true)
        };
        assert!(st.due_hosts(&[checkpoint], 1021).is_empty());
        assert_eq!(st.attempts["host:a"], (1, 1020));
        assert!(st.due_hosts(&failed, 1049).is_empty());
        assert_eq!(st.due_hosts(&failed, 1051).len(), 1);
    }

    #[test]
    fn manual_recovery_then_failure_restarts_the_first_backoff() {
        let mut st = test_state();
        let failed = [failed_snap("a", true)];
        assert!(st.due_hosts(&failed, 1000).is_empty());
        assert_eq!(st.due_hosts(&failed, 1016).len(), 1);
        let rt = rt_with(vec![HostUiEvent::Done {
            host: "host:a".into(),
            result: Err(HostFailure {
                step: HostStep::Connect,
                error: "first heal failed".into(),
                retryable: true,
            }),
        }]);
        assert!(st.reconcile(&rt, 1020).is_empty());
        assert_eq!(st.attempts["host:a"], (1, 1020));

        // Not `rt_with`: it drains its events up front, and this test needs
        // the drain outcome itself.
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        for event in [
            HostUiEvent::Done {
                host: "host:a".into(),
                result: Ok(()),
            },
            HostUiEvent::Done {
                host: "host:a".into(),
                result: Err(HostFailure {
                    step: HostStep::Connect,
                    error: "manual re-probe failed again".into(),
                    retryable: true,
                }),
            },
        ] {
            tx.send(event).unwrap();
        }
        let mut rt = HostRuntime::new(rx);
        let drained = rt.drain_all(false);
        assert!(drained.any_ready);
        assert_eq!(drained.ready_hosts, vec!["host:a".to_string()]);
        st.note_recoveries(&drained.ready_hosts);
        assert_eq!(st.due_hosts(&failed, 1021), Vec::<String>::new());
        assert_eq!(st.attempts["host:a"], (0, 1021));
        assert!(st.due_hosts(&failed, 1035).is_empty());
        assert_eq!(st.due_hosts(&failed, 1037).len(), 1);
    }

    /// A due host whose config yields no binding spawns nothing, so the tick
    /// must not claim a retry, nor leave an inflight mark for a drive that
    /// never started.
    #[test]
    fn heal_tick_without_a_binding_reports_no_retry() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let mut st = test_state();
        let mut model = crate::chrome::FrameModel::default();
        model.panel.hosts = vec![failed_snap("gone", true)];
        // Attempt 0 stamped 20s ago: past the first 15s step, due on this tick.
        let failed_at = unix_now() - 20;
        st.attempts.insert("host:gone".into(), (0, failed_at));
        let cfg = thegn_core::config::Config::default();
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let host_ui = crate::host_flow::HostUiTx { tx, waker };

        let dirty = on_heal_tick(&mut st, &mut model, &empty_rt(), &cfg, &host_ui);

        assert!(!dirty, "nothing spawned, nothing recovered");
        assert!(model.status.is_empty(), "status: {:?}", model.status);
        assert!(!st.inflight.contains_key("host:gone"));
        assert_eq!(
            st.attempts["host:gone"],
            (0, failed_at),
            "a rejected binding records no attempt"
        );
        // The next eligible check still uses attempt 0's original 15s step.
        assert!(
            st.due_hosts(&model.panel.hosts, failed_at + 14).is_empty(),
            "not due before the original step"
        );
        assert_eq!(
            st.due_hosts(&model.panel.hosts, failed_at + 15).len(),
            1,
            "due on the original first step"
        );
    }

    #[test]
    fn inflight_marks_expire_after_ttl() {
        let mut st = test_state();
        let snaps = [failed_snap("a", true)];
        let _ = st.due_hosts(&snaps, 1000); // best-effort: test: the call's effect (stamping inflight state) is the point; the asserts below check it
        // best-effort: test: the call's effect (stamping inflight state) is the point; the asserts below check it
        let _ = st.due_hosts(&snaps, 1016); // inflight at 1016
        // A drive that never reports (deferred consent, silent death) expires,
        // so healing can resume. No live view at all in rt.
        let rt = empty_rt();
        let _ = st.reconcile(&rt, 1016 + INFLIGHT_TTL_SECS + 1); // best-effort: test: the call's effect (clearing expired inflight state) is the point; the assert below checks it
        assert!(st.inflight.is_empty(), "TTL expiry unblocks future heals");
    }
}
