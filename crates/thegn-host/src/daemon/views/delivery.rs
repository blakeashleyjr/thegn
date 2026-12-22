//! Per-subscriber delivery: a **latest-value slot** for every topic a
//! subscription holds, and the pump that drains the slots into its frame queue.
//!
//! The publisher never queues frames per subscriber. It leaves the topic's
//! newest body in the subscriber's slot, replacing whatever was there, and wakes
//! the subscription's pump. The pump turns slots into frames at the pace its
//! consumer reads them. Three things follow:
//!
//! - **A slow consumer converges without another change.** Every body is whole
//!   (v1 deltas carry the whole new body), so skipping intermediate revisions
//!   loses nothing, and whatever is in a slot when the consumer catches up is
//!   the newest. There is no lag flag and no resnapshot-on-the-next-build.
//! - **Memory is bounded and shared.** One pending value per held topic, and
//!   the body is an `Arc<str>` shared by every subscriber of the topic: a
//!   fan-out copies a pointer, not the body, and holds no hub lock while doing
//!   so.
//! - **A slow consumer blocks only itself.** Its pump awaits room in its own
//!   queue; the publisher and every other subscriber never wait for it.
//!
//! A frame's *kind* is decided when it is sent, from what this subscriber was
//! last handed: a delta (with that revision as `base_rev`) when the body
//! continues the same incarnation of the topic, a snapshot otherwise (first
//! delivery, a topic created again, a client resynchronising, or a persisted
//! body that is still [`stale`](Value::stale)).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use thegn_core::control_wire::EventFrame;
use thegn_core::view::{TopicId, VIEW_SCHEMA};
use tokio::sync::{Notify, mpsc};

/// The newest body of a topic, as one subscriber is to receive it.
#[derive(Debug, Clone)]
pub(super) struct Value {
    /// The topic's life inside the hub; revisions restart with each.
    pub incarnation: u64,
    pub rev: u64,
    /// A persisted copy served before the live build: sent as a snapshot, and
    /// never as a delta's target.
    pub stale: bool,
    /// When that persisted copy was written (Unix ms), if its writer said.
    pub stale_since_ms: Option<u64>,
    pub body: Arc<str>,
}

enum Pending {
    Value(Value),
    Gone { incarnation: u64 },
}

struct Slot {
    /// `(incarnation, rev)` of the last body this subscriber was handed.
    held: Option<(u64, u64)>,
    /// What `held` was is a persisted body not yet confirmed by a live build.
    /// A delta never applies to it: the next live body is a full snapshot, so
    /// the client's stale marker clears (a delta frame carries no marker).
    held_stale: bool,
    /// What is waiting to be sent. A newer one replaces it.
    pending: Option<Pending>,
    /// The client asked to be resynchronised: the next body is a snapshot even
    /// if a delta could follow `held`.
    resync: bool,
}

impl Slot {
    fn new() -> Self {
        Self {
            held: None,
            held_stale: false,
            pending: None,
            resync: true,
        }
    }

    fn is_live(&self) -> bool {
        !matches!(self.pending, Some(Pending::Gone { .. }))
    }
}

/// Why [`ConnShared::reserve`] answered as it did.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Reserve {
    /// A slot was created.
    New,
    /// The topic was already held (a re-subscribe).
    Held,
    /// The subscription holds as many topics as it may.
    Full,
}

/// One subscription's slots and its wake. Shared by the subscription's control
/// handle, the pump, and every topic the subscription holds.
///
/// Lock order: the hub's topic map first, then `slots`. `slots` is never held
/// while taking the hub's lock, and nothing is awaited under it.
pub(super) struct ConnShared {
    epoch: u64,
    slots: Mutex<HashMap<TopicId, Slot>>,
    wake: Notify,
    closed: AtomicBool,
}

impl ConnShared {
    pub(super) fn new(epoch: u64) -> Arc<Self> {
        Arc::new(Self {
            epoch,
            slots: Mutex::new(HashMap::new()),
            wake: Notify::new(),
            closed: AtomicBool::new(false),
        })
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<TopicId, Slot>> {
        // Every update is an insert, a remove or an assignment, so a panic
        // while holding the lock cannot leave a slot half-written.
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the subscription has ended (its control handle was dropped).
    pub(super) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// End the subscription: the pump finishes what it holds and stops.
    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.wake.notify_one();
    }

    /// Start holding `topic`, or resynchronise one already held. At most
    /// `cap` live topics are held.
    pub(super) fn reserve(&self, topic: &TopicId, cap: usize) -> Reserve {
        let mut slots = self.lock();
        if let Some(slot) = slots.get_mut(topic)
            && slot.is_live()
        {
            slot.held = None;
            slot.resync = true;
            slot.pending = None;
            return Reserve::Held;
        }
        if matches!(topic, TopicId::Calendar { .. })
            && slots
                .iter()
                .filter(|(held, slot)| matches!(held, TopicId::Calendar { .. }) && slot.is_live())
                .count()
                >= thegn_core::view::MAX_CALENDAR_TOPICS_PER_CONNECTION
        {
            return Reserve::Full;
        }
        let live = slots.values().filter(|slot| slot.is_live()).count();
        if live >= cap {
            return Reserve::Full;
        }
        slots.insert(topic.clone(), Slot::new());
        Reserve::New
    }

    /// Answer a topic the subscription may not hold (unknown, over the cap,
    /// refused) with a `ViewGone`. The notice occupies a slot until it is
    /// sent, so the number of notices waiting is bounded by `cap`; past it the
    /// notice is dropped (a peer naming thousands of bad topics learns nothing
    /// more from thousand-and-first). Returns whether the notice was kept.
    pub(super) fn refuse(&self, topic: &TopicId, cap: usize) -> bool {
        let kept = {
            let mut slots = self.lock();
            let waiting = slots.values().filter(|slot| !slot.is_live()).count();
            if slots.get(topic).is_some_and(Slot::is_live) || waiting >= cap {
                false
            } else {
                slots.insert(
                    topic.clone(),
                    Slot {
                        held: None,
                        held_stale: false,
                        pending: Some(Pending::Gone { incarnation: 0 }),
                        resync: true,
                    },
                );
                true
            }
        };
        if kept {
            self.wake.notify_one();
        }
        kept
    }

    /// Stop holding `topic`; whatever was waiting for it is dropped. Whether
    /// it was held.
    pub(super) fn release(&self, topic: &TopicId) -> bool {
        self.lock().remove(topic).is_some()
    }

    /// Whether `topic` is held live (not merely waiting to be refused).
    pub(super) fn holds(&self, topic: &TopicId) -> bool {
        self.lock().get(topic).is_some_and(Slot::is_live)
    }

    /// Every topic held, for releasing them when the subscription ends.
    pub(super) fn held_topics(&self) -> Vec<TopicId> {
        self.lock().keys().cloned().collect()
    }

    /// The hub has a newer body for `topic`. Ignored for a topic no longer
    /// held (the subscriber unsubscribed while the publisher worked).
    pub(super) fn offer(&self, topic: &TopicId, value: Value) {
        if self.put(topic, Pending::Value(value)) {
            self.wake.notify_one();
        }
    }

    /// The hub ended `topic`.
    pub(super) fn offer_gone(&self, topic: &TopicId, incarnation: u64) {
        if self.put(topic, Pending::Gone { incarnation }) {
            self.wake.notify_one();
        }
    }

    /// A subscriber asked again for a topic it holds: resend from the current
    /// value (if the topic has one yet) as a snapshot.
    pub(super) fn resync(&self, topic: &TopicId, value: Option<Value>) {
        let mut slots = self.lock();
        if let Some(slot) = slots.get_mut(topic) {
            slot.held = None;
            slot.resync = true;
            slot.pending = value.map(Pending::Value);
        }
        drop(slots);
        self.wake.notify_one();
    }

    fn put(&self, topic: &TopicId, pending: Pending) -> bool {
        match self.lock().get_mut(topic) {
            Some(slot) => {
                slot.pending = Some(pending);
                true
            }
            None => false,
        }
    }

    /// Take everything waiting, as frames in topic order (so a pass is
    /// deterministic), and note what the subscriber now holds. A topic that
    /// was ended leaves the slot map: gone topics do not count against the
    /// cap.
    fn drain(&self) -> Vec<EventFrame> {
        let mut slots = self.lock();
        let mut out: Vec<(TopicId, EventFrame)> = Vec::new();
        let mut ended: Vec<TopicId> = Vec::new();
        for (topic, slot) in slots.iter_mut() {
            match slot.pending.take() {
                None => {}
                Some(Pending::Gone { incarnation }) => {
                    out.push((
                        topic.clone(),
                        EventFrame::ViewGone {
                            topic: topic.wire(),
                            epoch: self.epoch,
                            incarnation,
                        },
                    ));
                    ended.push(topic.clone());
                }
                Some(Pending::Value(value)) => {
                    if !slot.resync && slot.held == Some((value.incarnation, value.rev)) {
                        // Nothing this subscriber does not already hold.
                        continue;
                    }
                    let base = match slot.held {
                        Some((incarnation, rev))
                            if !slot.resync
                                && !slot.held_stale
                                && !value.stale
                                && incarnation == value.incarnation
                                && value.rev > rev =>
                        {
                            Some(rev)
                        }
                        _ => None,
                    };
                    slot.resync = false;
                    slot.held = Some((value.incarnation, value.rev));
                    slot.held_stale = value.stale;
                    let frame = match base {
                        Some(base_rev) => EventFrame::ViewDelta {
                            topic: topic.wire(),
                            epoch: self.epoch,
                            incarnation: value.incarnation,
                            base_rev,
                            rev: value.rev,
                            body: value.body,
                        },
                        None => EventFrame::ViewSnapshot {
                            topic: topic.wire(),
                            epoch: self.epoch,
                            incarnation: value.incarnation,
                            rev: value.rev,
                            schema: VIEW_SCHEMA,
                            stale: value.stale,
                            stale_since_ms: value.stale_since_ms,
                            body: value.body,
                        },
                    };
                    out.push((topic.clone(), frame));
                }
            }
        }
        for topic in ended {
            slots.remove(&topic);
        }
        drop(slots);
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out.into_iter().map(|(_, frame)| frame).collect()
    }
}

/// Run a subscription's pump until it ends. `live` counts running pumps, so a
/// test can say that a subscription with no topic has none.
pub(super) fn spawn_pump(
    shared: Arc<ConnShared>,
    tx: mpsc::Sender<EventFrame>,
    live: Arc<AtomicUsize>,
) {
    live.fetch_add(1, Ordering::SeqCst);
    tokio::spawn(async move {
        pump(&shared, &tx).await;
        live.fetch_sub(1, Ordering::SeqCst);
    });
}

/// Turn slots into frames for as long as the subscription lives. Wakes come
/// from `notify_one`, which keeps a permit, so an offer made while the pump is
/// busy sending is seen on its next pass: no wake is lost.
async fn pump(shared: &ConnShared, tx: &mpsc::Sender<EventFrame>) {
    loop {
        let frames = shared.drain();
        if frames.is_empty() {
            if shared.is_closed() {
                return;
            }
            tokio::select! {
                () = shared.wake.notified() => {}
                () = tx.closed() => return,
            }
            continue;
        }
        for frame in frames {
            if tx.send(frame).await.is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::view::MAX_TOPICS_PER_CONNECTION;

    #[test]
    fn calendar_months_have_a_per_connection_cap() {
        let shared = ConnShared::new(1);
        for index in 0..thegn_core::view::MAX_CALENDAR_TOPICS_PER_CONNECTION {
            let month = (index % 12 + 1) as u32;
            let year = 2020 + (index / 12) as i32;
            assert_eq!(
                shared.reserve(
                    &TopicId::Calendar { year, month },
                    MAX_TOPICS_PER_CONNECTION
                ),
                Reserve::New
            );
        }
        assert_eq!(
            shared.reserve(
                &TopicId::Calendar {
                    year: 2030,
                    month: 1
                },
                MAX_TOPICS_PER_CONNECTION
            ),
            Reserve::Full
        );
        assert_eq!(
            shared.reserve(&TopicId::Notifications, MAX_TOPICS_PER_CONNECTION),
            Reserve::New
        );
    }
}
