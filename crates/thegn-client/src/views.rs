//! The view stream: named, revisioned topics folded into a cache.
//!
//! A [`ViewStream`] wraps a [`LiveStream`] on `GET /v1/views` and a
//! [`ViewCache`]. [`ViewStream::next`] yields what changed; the data itself is
//! read from [`ViewStream::cache`]. Reconnects resubscribe every held topic, so
//! the daemon answers with fresh snapshots and no revision bookkeeping leaks
//! out of a dropped connection. A delta that does not follow the revision held,
//! or that comes from another daemon instance or another life of the topic
//! (its `epoch` or `incarnation` differs), triggers a resubscribe for that
//! topic inside [`ViewStream::next`]; the caller never sees the gap, only the
//! snapshot that repairs it. A malformed body is held as
//! [`thegn_proto::view::ViewData::Malformed`], reported to the caller, and
//! retried at most once for its stamp with increasing delay.

use std::collections::HashMap;
use std::time::Duration;

use thegn_proto::control_wire::{EventFrame, Hello};
use thegn_proto::view::{TopicId, ViewCache, ViewCommand, ViewOutcome};

use crate::error::ClientError;
use crate::platform::monotonic_ms;
use crate::stream::{LiveStream, StreamItem, Waited};

/// One change on a view stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewEvent {
    /// The daemon's greeting, first on every connection. After a reconnect it
    /// is followed by fresh snapshots of every held topic.
    Hello(Hello),
    /// The topic's data changed; read it from [`ViewStream::cache`].
    Updated(TopicId),
    /// The daemon ended the topic (it is gone, or this client may not read
    /// it). The cache no longer holds it.
    Removed(TopicId),
    /// The connection was lost; the next call waits `delay` and reconnects.
    /// The cache keeps its last data, marked stale
    /// ([`ViewCache::is_stale`]), until the new snapshots replace it.
    Reconnecting {
        attempt: u32,
        delay: Duration,
        cause: ClientError,
    },
    /// The daemon refused one command on a healthy stream (a JSON
    /// `{"error","code"}` text frame); the stream carries on.
    Notice {
        code: Option<String>,
        message: String,
    },
}

/// A live view subscription. See the module docs.
pub struct ViewStream {
    live: LiveStream,
    cache: ViewCache,
    /// When (on [`monotonic_ms`]) each malformed topic may next be resubscribed.
    malformed_retry_at: HashMap<TopicId, u64>,
    malformed_retry_delay: HashMap<TopicId, Duration>,
    pending_malformed_notice: Option<TopicId>,
}

impl ViewStream {
    pub(crate) fn new(live: LiveStream) -> Self {
        Self {
            live,
            cache: ViewCache::new(),
            malformed_retry_at: HashMap::new(),
            malformed_retry_delay: HashMap::new(),
            pending_malformed_notice: None,
        }
    }

    /// The current state of every topic held.
    pub fn cache(&self) -> &ViewCache {
        &self.cache
    }

    /// The current connection's greeting.
    pub fn hello(&self) -> Option<&Hello> {
        self.live.hello()
    }

    /// Start (or restart: the daemon resends the snapshot) delivery of
    /// `topics`. Takes effect on the next [`Self::next`] call.
    pub fn subscribe(&self, topics: &[TopicId]) -> Result<(), ClientError> {
        self.live.sender().view_command(ViewCommand::Subscribe {
            topics: topics.to_vec(),
        })
    }

    /// Stop delivery of `topics`. Their data stays in the cache until the
    /// daemon's acknowledgement-free unsubscribe is observed by the next
    /// reconnect; callers that care ignore topics they dropped.
    pub fn unsubscribe(&self, topics: &[TopicId]) -> Result<(), ClientError> {
        self.live.sender().view_command(ViewCommand::Unsubscribe {
            topics: topics.to_vec(),
        })
    }

    /// Ask the daemon for a fresh build of held topics whose source changes
    /// with time (weather, usage, metrics). Paced by the daemon, so it may be
    /// called freely; a topic that follows events is unaffected.
    pub fn refresh(&self, topics: &[TopicId]) -> Result<(), ClientError> {
        self.live.sender().view_command(ViewCommand::Refresh {
            topics: topics.to_vec(),
        })
    }

    /// The next change. `Ok(None)` once the stream has ended.
    pub async fn next(&mut self) -> Result<Option<ViewEvent>, ClientError> {
        loop {
            if let Some(topic) = self.pending_malformed_notice.take() {
                return Ok(Some(ViewEvent::Notice {
                    code: Some("malformed_view".into()),
                    message: format!(
                        "View {} could not be read; this view needs a newer app.",
                        topic.wire()
                    ),
                }));
            }
            self.send_due_malformed_retries()?;
            // The retry clock is raced only against the idle wait, so other
            // topics keep flowing while a malformed one waits its turn.
            let deadline = self.malformed_retry_at.values().copied().min();
            let item = match self.live.next_until(deadline).await? {
                Waited::Item(item) => item,
                Waited::Ended => return Ok(None),
                Waited::Deadline => continue,
            };
            let frame = match item {
                StreamItem::Reconnecting {
                    attempt,
                    delay,
                    cause,
                } => {
                    // What is held may belong to a daemon that restarts before
                    // the new connection greets: unconfirmed until a snapshot.
                    self.cache.mark_stale();
                    return Ok(Some(ViewEvent::Reconnecting {
                        attempt,
                        delay,
                        cause,
                    }));
                }
                StreamItem::Notice { code, message } => {
                    return Ok(Some(ViewEvent::Notice { code, message }));
                }
                StreamItem::Frame(EventFrame::Hello(hello)) => {
                    return Ok(Some(ViewEvent::Hello(hello)));
                }
                StreamItem::Frame(frame) => frame,
            };
            match self.cache.apply(&frame) {
                ViewOutcome::Updated(topic) => {
                    self.malformed_retry_at.remove(&topic);
                    self.malformed_retry_delay.remove(&topic);
                    return Ok(Some(ViewEvent::Updated(topic)));
                }
                ViewOutcome::Removed(topic) => {
                    self.malformed_retry_at.remove(&topic);
                    self.malformed_retry_delay.remove(&topic);
                    return Ok(Some(ViewEvent::Removed(topic)));
                }
                // A broken delta chain needs an immediate snapshot; malformed
                // bodies follow their separate stamped backoff below.
                ViewOutcome::NeedsResubscribe(topic) => {
                    self.subscribe(&[topic])?;
                }
                ViewOutcome::Malformed(topic) => {
                    let delay = self
                        .malformed_retry_delay
                        .get(&topic)
                        .copied()
                        .unwrap_or(Duration::from_secs(1));
                    let wait_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
                    self.malformed_retry_at
                        .insert(topic.clone(), monotonic_ms().saturating_add(wait_ms));
                    self.pending_malformed_notice = Some(topic.clone());
                    return Ok(Some(ViewEvent::Updated(topic)));
                }
                ViewOutcome::MalformedHeld(_) => {}
                ViewOutcome::Ignored => {}
            }
        }
    }

    /// Resubscribe malformed topics whose retry time has come. Deadlines are
    /// state, not timers: cancelling `next` keeps the backoff, and an idle
    /// stream starts no task.
    fn send_due_malformed_retries(&mut self) -> Result<(), ClientError> {
        let now = monotonic_ms();
        let due: Vec<TopicId> = self
            .malformed_retry_at
            .iter()
            .filter_map(|(topic, at)| (*at <= now).then_some(topic.clone()))
            .collect();
        for topic in due {
            self.malformed_retry_at.remove(&topic);
            self.subscribe(std::slice::from_ref(&topic))?;
            let delay = self
                .malformed_retry_delay
                .entry(topic)
                .or_insert(Duration::from_secs(1));
            *delay = delay.saturating_mul(2).min(Duration::from_secs(60));
        }
        Ok(())
    }

    /// Close the connection. The daemon releases this subscription's topics.
    pub async fn close(self) -> Result<(), ClientError> {
        self.live.detach().await
    }
}
