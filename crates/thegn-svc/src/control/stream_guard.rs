//! Lifetime guards for long-lived control streams.
//!
//! A bearer token is checked once, at the upgrade. Everything in this module
//! exists so that what that check granted does not outlive the credential and
//! cannot be multiplied without bound:
//!
//! - [`PairingWatch`] + [`still_authorised`] — revocation. A stream opened
//!   with a token ends promptly when that token is revoked, and a stream that
//!   missed the signal is still stopped at its next input (the pump re-checks).
//! - [`AttachAdmission`] — a bound on the live attach streams one pairing (and
//!   all remote pairings together) may hold, released by a drop guard so it
//!   cannot leak when a transport forgets to detach.
//!
//! Local peers (the unix socket with `local_admin`) have no pairing row to
//! revoke and are exempt from both.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use thegn_core::control_wire::{EventFrame, PairingState};
use thegn_core::store::ControlStore;
use tokio::sync::broadcast;

use super::ControlApi;
use super::ControlError;
use super::auth::AuthCtx;

/// Whether the credential behind `ctx` is still live (not revoked, not
/// expired, still approved). A local peer always is. Fails closed on a store
/// error: an unreadable pairing table must not keep a remote stream open.
///
/// A device credential is also held to its creation-based hard cap
/// (`device_max_secs`, `0` = off) through [`super::auth::within_device_hard_cap`],
/// so a legacy device row whose `expires_at` is NULL cannot keep a stream open
/// past the cap.
pub fn still_authorised(
    store: &Mutex<dyn ControlStore + Send>,
    ctx: &AuthCtx,
    now_ms: i64,
    device_max_secs: u64,
) -> bool {
    // An admitted in-process dispatch holds no stream: fail closed rather than
    // let "no pairing row" read as "always authorised".
    if ctx.admitted.is_some() {
        return false;
    }
    if ctx.is_local() {
        return true;
    }
    let store = store.lock().unwrap_or_else(|p| p.into_inner());
    matches!(
        store.pairing_for_auth(&ctx.pairing_id, now_ms),
        Ok(Some(row)) if within_hard_cap(ctx, &row, now_ms, device_max_secs)
    )
}

fn within_hard_cap(
    ctx: &AuthCtx,
    row: &thegn_core::store::PairingRow,
    now_ms: i64,
    device_max_secs: u64,
) -> bool {
    super::auth::within_device_hard_cap(
        ctx.device.is_some(),
        row.created_at,
        now_ms,
        device_max_secs,
    )
}

/// Whether `frame` is the broadcast that revokes `ctx`'s credential. A pump
/// that already receives the event feed checks each frame with this instead of
/// holding a second receiver; on `true` (or on a lagged receiver) it re-checks
/// with [`still_authorised`].
pub fn revokes(frame: &EventFrame, ctx: &AuthCtx) -> bool {
    matches!(
        frame,
        EventFrame::Pairing { pairing_id, state: PairingState::Revoked, .. }
            if !ctx.is_local() && *pairing_id == ctx.pairing_id
    )
}

/// How often a remote stream re-verifies its credential even if no revocation
/// frame arrived. A revocation made outside the daemon process (`thegn pair
/// revoke` writes the database directly) or an expiry never publishes a frame;
/// this bounds how long such a stream outlives it. Idle cost: one wakeup per
/// open REMOTE stream per period (local peers have no timer). Short under
/// `cfg(test)` so the tests that prove the bound do not wait a quarter minute.
#[cfg(not(test))]
pub const REAUTH_PERIOD: std::time::Duration = std::time::Duration::from_secs(15);
#[cfg(test)]
pub const REAUTH_PERIOD: std::time::Duration = std::time::Duration::from_millis(150);

/// Per-stream credential check for the hot input path.
///
/// Every call consults the pairing row, so a revoked credential is refused at
/// the very NEXT input: a cached success never skips a lookup (a window would
/// let a revoked token keep typing into a PTY for its length). What the cache
/// adds is contention tolerance: the check uses `try_lock`, so an async worker
/// never blocks on the shared store mutex, and when the store is busy or
/// errors a recent success is trusted for at most two consecutive misses
/// within three [`REAUTH_PERIOD`]s (so the periodic re-check, which runs once
/// per period, still has a success to lean on); the third consecutive miss
/// fails closed. A
/// definite "row gone" answer always fails immediately.
#[derive(Default)]
pub struct ReauthCache {
    last_success: Option<std::time::Instant>,
    consecutive_errors: u8,
}

impl ReauthCache {
    pub fn still_authorised(
        &mut self,
        store: &Mutex<dyn ControlStore + Send>,
        ctx: &AuthCtx,
        now_ms: i64,
        device_max_secs: u64,
    ) -> bool {
        if ctx.admitted.is_some() {
            return false;
        }
        if ctx.is_local() {
            return true;
        }
        let now = std::time::Instant::now();
        let lookup = match store.try_lock() {
            Ok(store) => store.pairing_for_auth(&ctx.pairing_id, now_ms),
            Err(std::sync::TryLockError::Poisoned(error)) => {
                error.into_inner().pairing_for_auth(&ctx.pairing_id, now_ms)
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                return self.tolerate_store_error(now);
            }
        };
        match lookup {
            // Past the device hard cap is as definite as "row gone".
            Ok(Some(row)) if !within_hard_cap(ctx, &row, now_ms, device_max_secs) => {
                self.last_success = None;
                false
            }
            Ok(Some(_)) => {
                self.last_success = Some(now);
                self.consecutive_errors = 0;
                true
            }
            Ok(None) => {
                self.last_success = None;
                false
            }
            Err(_) => self.tolerate_store_error(now),
        }
    }

    /// Record that the credential was just verified by another path (the
    /// admission check), so a busy store at the first periodic re-check is
    /// tolerated rather than read as revocation.
    pub fn record_success(&mut self) {
        self.last_success = Some(std::time::Instant::now());
        self.consecutive_errors = 0;
    }

    fn tolerate_store_error(&mut self, now: std::time::Instant) -> bool {
        self.consecutive_errors = self.consecutive_errors.saturating_add(1);
        self.consecutive_errors < 3
            && self
                .last_success
                .is_some_and(|checked| now.saturating_duration_since(checked) <= REAUTH_PERIOD * 3)
    }
}

/// Wakes a stream pump when its credential may have stopped being valid.
///
/// Subscribe BEFORE the first frame is written (so no revocation falls in the
/// gap), then `select!` on [`Self::changed`]; on wake the pump re-checks with
/// [`still_authorised`] and closes if it no longer holds. It wakes for a
/// `Revoked` frame naming this pairing, for a lagged receiver (a missed frame
/// might have been the revocation) and every [`REAUTH_PERIOD`] (a revocation
/// no frame announced). It is cancel-safe. A pump that already reads the event
/// feed uses [`Self::timer_only`] and checks frames itself with [`revokes`].
pub struct PairingWatch {
    pairing_id: Option<String>,
    rx: Option<broadcast::Receiver<Arc<EventFrame>>>,
    tick: Option<tokio::time::Interval>,
}

impl PairingWatch {
    pub fn new(api: &dyn ControlApi, ctx: &AuthCtx) -> Self {
        let mut watch = Self::timer_only(ctx);
        if !ctx.is_local() {
            watch.rx = Some(api.subscribe());
        }
        watch
    }

    /// The periodic re-verification alone, for a pump that sees the event feed.
    pub fn timer_only(ctx: &AuthCtx) -> Self {
        if ctx.is_local() {
            return Self {
                pairing_id: None,
                rx: None,
                tick: None,
            };
        }
        let mut tick =
            tokio::time::interval_at(tokio::time::Instant::now() + REAUTH_PERIOD, REAUTH_PERIOD);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Self {
            pairing_id: Some(ctx.pairing_id.clone()),
            rx: None,
            tick: Some(tick),
        }
    }

    /// Resolves when the pump should re-verify authorisation; pends forever for
    /// a local peer.
    pub async fn changed(&mut self) {
        let (Some(id), Some(tick)) = (&self.pairing_id, &mut self.tick) else {
            return std::future::pending().await;
        };
        loop {
            let mut feed_closed = false;
            {
                let frame = async {
                    match &mut self.rx {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    _ = tick.tick() => return,
                    received = frame => match received {
                        Ok(frame) => {
                            if let EventFrame::Pairing {
                                pairing_id,
                                state: PairingState::Revoked,
                                ..
                            } = frame.as_ref()
                                && pairing_id == id
                            {
                                return;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => return,
                        // The daemon is going down; every pump is ending anyway.
                        Err(broadcast::error::RecvError::Closed) => feed_closed = true,
                    },
                }
            }
            if feed_closed {
                self.rx = None;
            }
        }
    }
}

/// Live attach streams one pairing may hold at once.
pub const MAX_ATTACH_STREAMS_PER_PAIRING: usize = 16;
/// Live attach streams all remote pairings together may hold.
pub const MAX_REMOTE_ATTACH_STREAMS: usize = 256;
/// Events, views and SSE feeds held by one remote pairing.
pub const MAX_FEED_STREAMS_PER_PAIRING: usize = 4;
/// Feed streams across all remote pairings.
pub const MAX_REMOTE_FEED_STREAMS: usize = 128;

#[derive(Default)]
struct AdmissionState {
    by_pairing: HashMap<String, usize>,
    remote_total: usize,
}

/// Admission control for attach streams opened by remote tokens.
#[derive(Clone)]
pub struct AttachAdmission {
    state: Arc<Mutex<AdmissionState>>,
    per_pairing: usize,
    remote_total: usize,
}

impl Default for AttachAdmission {
    fn default() -> Self {
        Self::with_caps(MAX_ATTACH_STREAMS_PER_PAIRING, MAX_REMOTE_ATTACH_STREAMS)
    }
}

/// Feed connections have their own, smaller budget so they do not consume
/// slots intended for interactive pane attachments.
pub type FeedAdmission = AttachAdmission;

impl AttachAdmission {
    pub fn feeds() -> FeedAdmission {
        FeedAdmission::with_caps(MAX_FEED_STREAMS_PER_PAIRING, MAX_REMOTE_FEED_STREAMS)
    }
}

impl AttachAdmission {
    pub fn with_caps(per_pairing: usize, remote_total: usize) -> Self {
        Self {
            state: Arc::default(),
            per_pairing,
            remote_total,
        }
    }

    /// Reserve a slot for one attach stream of `ctx`, or refuse with
    /// [`ControlError::ResourceExhausted`]. The slot is released when the
    /// returned guard drops, so hold it for the stream's whole life.
    pub fn admit(&self, ctx: &AuthCtx) -> Result<AttachSlot, ControlError> {
        if ctx.is_local_owner() {
            return Ok(AttachSlot(None));
        }
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.remote_total >= self.remote_total {
            return Err(ControlError::ResourceExhausted(
                "too many attach streams are open on this daemon".into(),
            ));
        }
        let held = state.by_pairing.entry(ctx.pairing_id.clone()).or_default();
        if *held >= self.per_pairing {
            return Err(ControlError::ResourceExhausted(format!(
                "this pairing already holds {} attach streams",
                self.per_pairing
            )));
        }
        *held += 1;
        state.remote_total += 1;
        Ok(AttachSlot(Some((
            self.state.clone(),
            ctx.pairing_id.clone(),
        ))))
    }

    /// Live attach streams `pairing_id` holds (tests and diagnostics).
    pub fn held_by(&self, pairing_id: &str) -> usize {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.by_pairing.get(pairing_id).copied().unwrap_or(0)
    }
}

/// One reserved attach stream; releases its slot on drop.
pub struct AttachSlot(Option<(Arc<Mutex<AdmissionState>>, String)>);

impl Drop for AttachSlot {
    fn drop(&mut self) {
        let Some((state, pairing_id)) = self.0.take() else {
            return;
        };
        let mut state = state.lock().unwrap_or_else(|p| p.into_inner());
        state.remote_total = state.remote_total.saturating_sub(1);
        if let Some(held) = state.by_pairing.get_mut(&pairing_id) {
            *held = held.saturating_sub(1);
            if *held == 0 {
                state.by_pairing.remove(&pairing_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::control::ScopeSet;

    fn remote(id: &str) -> AuthCtx {
        AuthCtx {
            pairing_id: id.into(),
            label: String::new(),
            scopes: ScopeSet::parse("read"),
            device: None,
            lead_confined: false,
            allow_topics: Vec::new(),
            admitted: None,
            same_user_peer: false,
        }
    }

    /// The attach/feed caps exempt the local OWNER only: an in-process dispatch
    /// admitted for a remote sender is counted like any remote caller.
    #[test]
    fn the_stream_caps_exempt_the_owner_but_not_an_admitted_caller() {
        let admission = AttachAdmission::with_caps(1, 1);
        let owner = AuthCtx::local_admin();
        let slots = (0..4)
            .map(|_| admission.admit(&owner).expect("the owner is never capped"))
            .collect::<Vec<_>>();
        drop(slots);
        let admitted = AuthCtx::admitted("sessions.list");
        let first = admission.admit(&admitted).expect("first slot");
        assert!(
            matches!(
                admission.admit(&admitted),
                Err(ControlError::ResourceExhausted(_))
            ),
            "an admitted caller is capped like a remote one"
        );
        drop(first);
    }

    /// "No pairing row" must never read as "still authorised" for an admitted
    /// in-process caller: it holds no stream, so a re-check fails closed.
    #[test]
    fn an_admitted_caller_is_never_still_authorised_but_the_owner_always_is() {
        let store = Mutex::new(thegn_core::db::Db::open_memory().unwrap());
        let admitted = AuthCtx::admitted("sessions.list");
        let owner = AuthCtx::local_admin();
        assert!(!still_authorised(&store, &admitted, 1, 0));
        assert!(still_authorised(&store, &owner, 1, 0));
        let mut cache = ReauthCache::default();
        assert!(!cache.still_authorised(&store, &admitted, 1, 0));
        assert!(cache.still_authorised(&store, &owner, 1, 0));
    }

    /// A legacy device row (NULL `expires_at`) passes `pairing_for_auth`
    /// forever; the stream re-checks must still close it at the hard cap.
    #[test]
    fn a_legacy_device_stream_is_closed_at_the_hard_cap() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        let policy =
            thegn_core::device_policy::DevicePolicy::phone_default(std::iter::empty::<&str>());
        let mut minted = super::super::auth::mint(
            thegn_core::control::TokenKind::Control,
            ScopeSet::parse("read"),
            "phone",
            None,
            None,
            0,
        );
        minted.row.device_kind = Some("phone".into());
        minted.row.device_policy = Some(policy.to_json().unwrap());
        minted.row.approved_at = Some(0);
        db.put_pairing(&minted.row).unwrap();
        let ctx = super::super::auth::verify(&db, &minted.token, 0).expect("device verifies");
        assert!(ctx.device.is_some());
        let store = Mutex::new(db);
        assert!(still_authorised(&store, &ctx, 89_999, 90));
        assert!(!still_authorised(&store, &ctx, 90_000, 90));
        assert!(still_authorised(&store, &ctx, 90_000, 0), "cap off");
        let mut cache = ReauthCache::default();
        assert!(cache.still_authorised(&store, &ctx, 89_999, 90));
        assert!(!cache.still_authorised(&store, &ctx, 90_000, 90));
    }

    #[test]
    fn feed_and_attach_budgets_are_independent_for_a_remote_pairing() {
        let ctx = remote("paired");
        let feeds = AttachAdmission::feeds();
        let attaches = AttachAdmission::default();
        let _views = feeds.admit(&ctx).unwrap();
        let _events = feeds.admit(&ctx).unwrap();
        let slots = (0..12)
            .map(|_| {
                attaches
                    .admit(&ctx)
                    .expect("pane slot must remain available")
            })
            .collect::<Vec<_>>();
        assert_eq!(feeds.held_by("paired"), 2);
        assert_eq!(attaches.held_by("paired"), 12);
        drop(slots);
    }

    /// A revocation no frame announced (a direct database edit, an expiry) is
    /// still noticed: the watch wakes every period, and never for a local peer.
    #[tokio::test(start_paused = true)]
    async fn the_watch_wakes_every_period_for_a_remote_credential_only() {
        let mut remote = PairingWatch::timer_only(&remote("p1"));
        let before = tokio::time::Instant::now();
        remote.changed().await;
        assert_eq!(tokio::time::Instant::now() - before, REAUTH_PERIOD);
        remote.changed().await;
        assert_eq!(tokio::time::Instant::now() - before, REAUTH_PERIOD * 2);

        let mut local = PairingWatch::timer_only(&AuthCtx::local_admin());
        let woke = tokio::time::timeout(REAUTH_PERIOD * 10, local.changed()).await;
        assert!(woke.is_err(), "a local peer has no pairing to re-verify");
    }

    #[test]
    fn only_the_revoked_frame_for_this_pairing_revokes() {
        let frame = |id: &str, state| EventFrame::Pairing {
            pairing_id: id.into(),
            label: String::new(),
            scope: String::new(),
            state,
        };
        let ctx = remote("p1");
        assert!(revokes(&frame("p1", PairingState::Revoked), &ctx));
        assert!(!revokes(&frame("p2", PairingState::Revoked), &ctx));
        assert!(!revokes(&frame("p1", PairingState::Approved), &ctx));
        assert!(!revokes(&EventFrame::Sessions, &ctx));
        assert!(!revokes(
            &frame("local", PairingState::Revoked),
            &AuthCtx::local_admin()
        ));
    }

    #[test]
    fn a_pairing_is_held_to_its_cap_and_releases_on_drop() {
        let admission = AttachAdmission::with_caps(2, 100);
        let a = admission.admit(&remote("p1")).unwrap();
        let _b = admission.admit(&remote("p1")).unwrap();
        let refused = admission.admit(&remote("p1")).err().unwrap();
        assert!(matches!(refused, ControlError::ResourceExhausted(_)));
        // Another pairing is unaffected by p1 being full.
        let _c = admission.admit(&remote("p2")).unwrap();
        drop(a);
        assert_eq!(admission.held_by("p1"), 1);
        admission
            .admit(&remote("p1"))
            .expect("a freed slot is reusable");
    }

    #[test]
    fn the_remote_total_bounds_every_pairing_together() {
        let admission = AttachAdmission::with_caps(10, 2);
        let _a = admission.admit(&remote("p1")).unwrap();
        let _b = admission.admit(&remote("p2")).unwrap();
        assert!(admission.admit(&remote("p3")).is_err());
    }

    #[test]
    fn local_peers_are_never_counted_or_refused() {
        let admission = AttachAdmission::with_caps(1, 1);
        let _slots: Vec<_> = (0..10)
            .map(|_| admission.admit(&AuthCtx::local_admin()).unwrap())
            .collect();
        assert_eq!(admission.held_by("local"), 0);
        admission
            .admit(&remote("p1"))
            .expect("local did not use the total");
    }
}

#[cfg(test)]
mod reauth_cache_tests {
    use super::*;

    #[test]
    fn a_busy_store_is_tolerated_twice_after_a_recent_success_then_fails_closed() {
        let mut cache = ReauthCache::default();
        let now = std::time::Instant::now();
        // No success on record: nothing to tolerate.
        assert!(!cache.tolerate_store_error(now));
        let mut cache = ReauthCache {
            last_success: Some(now),
            consecutive_errors: 0,
        };
        assert!(cache.tolerate_store_error(now));
        assert!(cache.tolerate_store_error(now));
        assert!(
            !cache.tolerate_store_error(now),
            "third consecutive miss fails closed"
        );
    }

    #[test]
    fn record_success_makes_the_first_busy_miss_tolerable() {
        let mut cache = ReauthCache::default();
        cache.record_success();
        assert!(cache.tolerate_store_error(std::time::Instant::now()));
    }

    #[test]
    fn a_success_older_than_three_reauth_periods_is_not_trusted_on_a_miss() {
        let then = std::time::Instant::now();
        let mut cache = ReauthCache {
            last_success: Some(then),
            consecutive_errors: 0,
        };
        assert!(cache.tolerate_store_error(then + REAUTH_PERIOD * 2));
        assert!(
            !cache.tolerate_store_error(
                then + REAUTH_PERIOD * 3 + std::time::Duration::from_millis(1)
            )
        );
    }
}
