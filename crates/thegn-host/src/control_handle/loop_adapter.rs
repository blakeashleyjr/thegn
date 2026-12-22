//! How the event loop calls the service: the one adapter between a loop that
//! must never `await` and a [`ControlHandle`](super::ControlHandle) whose calls
//! are all async.
//!
//! **The rule: frontend code calls the handle from the loop only through a
//! [`Driver`].** The loop blocks in `poll_input(None)` at 0% idle and has a
//! 16 ms frame budget, so nothing on it may wait on the service.
//!
//! The shape (it is the loop's existing off-thread pattern, made explicit):
//!
//! 1. **Issue.** The loop calls [`Driver::read`] or [`Driver::mutate`] with the
//!    future for one handle call. The call returns at once with a [`ReqId`]; the
//!    future runs on the runtime. There is no request channel to fill: handing
//!    the future to the runtime *is* the request queue, and its depth is bounded
//!    by [`MAX_IN_FLIGHT`] (a call past it is refused, never blocked on).
//! 2. **Complete.** When the future finishes, its task sends a [`Completion`] on
//!    a bounded channel and pulses the loop's [`Waker`], the same
//!    `TerminalWaker` every other off-thread producer uses. Nothing else wakes
//!    the loop; there is no timer and no polling task.
//! 3. **Drain.** On the wake the loop calls [`Driver::drain`], which is
//!    non-blocking, and then handles each completion as a plain message (the
//!    `handlers/` style), and decides whether to render through `render_plan` as
//!    it does for any other channel.
//!
//! **Supersede and cancel.** A *read* carries a [`Key`] (what it reads, of
//! which target). Issuing a read whose key is already in flight aborts the older
//! one, and its result — even if it had already finished and is waiting in the
//! channel — is discarded, so switching worktree never paints the previous
//! worktree's panel. A *mutation* is never aborted: it may already have taken
//! effect, so cancelling it would only hide what happened. [`Driver::cancel`]
//! on a mutation merely stops its result being delivered. Dropping the driver
//! aborts every read; mutations are left to finish.
//!
//! **A call that never answers.** If a task ends without a result (it panicked,
//! or the runtime shut down under it) the loop gets an [`Outcome::Lost`], so a
//! request cannot be pending forever.
//!
//! **Optimistic UI** is [`Overlay`]: what the user has just done, shown
//! on top of the last confirmed view body until a newer revision arrives.
//!
//! Topic changes are not requests. They are
//! [`StreamCommand::Views`](super::StreamCommand) on the long-lived view
//! stream's [`StreamControl`](super::StreamControl), which has its own
//! never-silently-dropped queue.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use thegn_ui_core::Waker;
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Calls in flight at once. A frontend has a handful (a panel read per visible
/// worktree, a mutation or two); reaching this means something is issuing in a
/// loop, and refusing is better than queueing without bound.
pub(crate) const MAX_IN_FLIGHT: usize = 64;

/// A request's identity, unique for the life of its [`Driver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct ReqId(u64);

/// Whether a call changes anything, which decides what may be done to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Idempotent: safe to abort, and a newer read of the same [`Key`] makes it
    /// moot.
    Read,
    /// May have taken effect already: never aborted.
    Mutation,
}

/// What a read is *of*: the call and the thing it names (`("panel", worktree)`).
/// Two reads with equal keys are the same question, and only the newer one's
/// answer matters.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    pub kind: &'static str,
    pub target: String,
}

impl Key {
    pub(crate) fn new(kind: &'static str, target: impl Into<String>) -> Self {
        Self {
            kind,
            target: target.into(),
        }
    }
}

/// How a call ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome<T> {
    /// The call produced this (an `Ok` or an `Err`; the loop owns the meaning).
    Done(T),
    /// The call's task ended without producing anything (a panic, or the
    /// runtime shutting down). Treat as a failure.
    Lost,
}

/// One finished call, handed to the loop by [`Driver::drain`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Completion<T> {
    pub id: ReqId,
    pub kind: Kind,
    /// The key a read was issued under; `None` for a mutation.
    pub key: Option<Key>,
    pub outcome: Outcome<T>,
}

/// Why a call was not issued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallRefused {
    /// [`MAX_IN_FLIGHT`] calls are already pending.
    TooManyInFlight,
}

struct Pending {
    kind: Kind,
    key: Option<Key>,
    task: JoinHandle<()>,
}

struct Sent<T> {
    id: ReqId,
    result: T,
}

/// The loop's end of the adapter. Owned by the loop; every method is
/// non-blocking and takes `&mut self` because only the loop calls it.
pub(crate) struct Driver<T: Send + 'static> {
    runtime: Handle,
    waker: Arc<dyn Waker>,
    tx: mpsc::Sender<Sent<T>>,
    rx: mpsc::Receiver<Sent<T>>,
    pending: HashMap<ReqId, Pending>,
    /// The request currently standing for each read key.
    by_key: HashMap<Key, ReqId>,
    next: u64,
}

impl<T: Send + 'static> Driver<T> {
    /// A driver that runs calls on `runtime` and pulses `waker` for each
    /// completion.
    pub(crate) fn new(runtime: Handle, waker: Arc<dyn Waker>) -> Self {
        // Room for every call in flight plus results that were superseded
        // while waiting: a completing task never has to wait for the loop.
        let (tx, rx) = mpsc::channel(MAX_IN_FLIGHT * 2);
        Self {
            runtime,
            waker,
            tx,
            rx,
            pending: HashMap::new(),
            by_key: HashMap::new(),
            next: 0,
        }
    }

    /// Issue a read. If a read with the same `key` is in flight it is aborted
    /// and its result discarded: only this one's answer will be delivered.
    pub(crate) fn read<F>(&mut self, key: Key, call: F) -> Result<ReqId, CallRefused>
    where
        F: Future<Output = T> + Send + 'static,
    {
        // Replacing a standing read frees its slot, so a supersede is never
        // refused for being at the limit.
        let replaces = self.by_key.contains_key(&key);
        if !replaces && self.pending.len() >= MAX_IN_FLIGHT {
            return Err(CallRefused::TooManyInFlight);
        }
        if let Some(old) = self.by_key.remove(&key) {
            self.abort(old);
        }
        let id = self.issue(Kind::Read, Some(key.clone()), call);
        self.by_key.insert(key, id);
        Ok(id)
    }

    /// Issue a mutation. It is never aborted; see the module docs.
    pub(crate) fn mutate<F>(&mut self, call: F) -> Result<ReqId, CallRefused>
    where
        F: Future<Output = T> + Send + 'static,
    {
        if self.pending.len() >= MAX_IN_FLIGHT {
            return Err(CallRefused::TooManyInFlight);
        }
        Ok(self.issue(Kind::Mutation, None, call))
    }

    fn issue<F>(&mut self, kind: Kind, key: Option<Key>, call: F) -> ReqId
    where
        F: Future<Output = T> + Send + 'static,
    {
        let id = ReqId(self.next);
        self.next += 1;
        let tx = self.tx.clone();
        let waker = self.waker.clone();
        let task = self.runtime.spawn(async move {
            let result = call.await;
            // The channel is closed only when the driver is gone, and then
            // nobody is left to wake.
            if tx.send(Sent { id, result }).await.is_ok() {
                waker.wake();
            }
        });
        self.pending.insert(id, Pending { kind, key, task });
        id
    }

    /// Stop `id` from being delivered. A read is aborted; a mutation keeps
    /// running and only its result is dropped. Returns whether it was pending.
    pub(crate) fn cancel(&mut self, id: ReqId) -> bool {
        let Some(pending) = self.pending.get(&id) else {
            return false;
        };
        if let Some(key) = &pending.key {
            self.by_key.remove(key);
        }
        self.abort(id);
        true
    }

    /// [`Self::cancel`] for the read standing under `key`.
    pub(crate) fn cancel_key(&mut self, key: &Key) -> bool {
        match self.by_key.get(key).copied() {
            Some(id) => self.cancel(id),
            None => false,
        }
    }

    /// Remove `id` from the pending set, aborting it if it is a read.
    fn abort(&mut self, id: ReqId) {
        if let Some(pending) = self.pending.remove(&id)
            && pending.kind == Kind::Read
        {
            pending.task.abort();
        }
    }

    /// Calls issued and not yet delivered or cancelled.
    pub(crate) fn in_flight(&self) -> usize {
        self.pending.len()
    }

    /// Move every finished call into `out`, without blocking. Call it after a
    /// wake. A result whose request was superseded or cancelled is dropped here
    /// and never surfaces.
    pub(crate) fn drain(&mut self, out: &mut Vec<Completion<T>>) {
        // Which tasks have ended is read BEFORE the channel is emptied: a task
        // sends, then ends, so anything that has ended already has its result
        // in the channel by the time we look. The other order could see an
        // empty channel and then a finished task whose result arrived in
        // between, and report a result as lost.
        let ended: Vec<ReqId> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.task.is_finished())
            .map(|(id, _)| *id)
            .collect();
        while let Ok(sent) = self.rx.try_recv() {
            // Not pending any more means superseded or cancelled: stale.
            if let Some(pending) = self.pending.remove(&sent.id) {
                self.unlink(&pending);
                out.push(Completion {
                    id: sent.id,
                    kind: pending.kind,
                    key: pending.key,
                    outcome: Outcome::Done(sent.result),
                });
            }
        }
        for id in ended {
            // Still pending although its task ended: it produced nothing.
            if let Some(pending) = self.pending.remove(&id) {
                self.unlink(&pending);
                out.push(Completion {
                    id,
                    kind: pending.kind,
                    key: pending.key,
                    outcome: Outcome::Lost,
                });
            }
        }
    }

    fn unlink(&mut self, pending: &Pending) {
        if let Some(key) = &pending.key {
            self.by_key.remove(key);
        }
    }
}

impl<T: Send + 'static> Drop for Driver<T> {
    fn drop(&mut self) {
        for (_, pending) in self.pending.drain() {
            if pending.kind == Kind::Read {
                pending.task.abort();
            }
        }
    }
}

// --- optimistic overlay ---------------------------------------------------------

/// The user's just-issued changes, shown over the last confirmed view body
/// until the service's own revision catches up. One overlay per view topic,
/// because revisions are per topic. Pure: the loop passes in every revision and
/// timestamp, and the overlay reads no clock.
///
/// What is rendered is `confirmed + overlay`
/// ([`project`](Self::project)). The life of one patch:
///
/// 1. **Issue** ([`push`](Self::push)): the patch is shown at once, recorded
///    with the revision the view was at.
/// 2. **The call completes.** On success ([`succeeded`](Self::succeeded)) the
///    patch is *kept*, tagged with the newest revision seen so far; on failure
///    ([`failed`](Self::failed)) it is dropped and handed back so the loop can
///    surface the error.
/// 3. **A newer revision arrives** ([`observe`](Self::observe)): the service has
///    published after the mutation finished, so the body now reflects it and the
///    patch is dropped. A revision no newer than the settle point does not: it
///    may predate the change.
/// 4. **Backstop** ([`expire`](Self::expire)): a patch older than `max_age_ms`
///    is dropped even if no revision came, so a topic that never republishes
///    cannot leave a stale overlay forever. The loop calls it when it is already
///    awake for something else; there is no timer for it.
///
/// This depends on the service publishing promptly after a user mutation (the
/// "urgent poke"), or a settled patch lingers until the next change.
#[derive(Debug)]
pub(crate) struct Overlay<P> {
    ops: Vec<Op<P>>,
}

#[derive(Debug)]
struct Op<P> {
    id: ReqId,
    patch: P,
    issued_at_ms: u64,
    state: OpState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpState {
    InFlight,
    /// The mutation succeeded when the newest revision seen was `rev`.
    Settled {
        rev: u64,
    },
}

impl<P> Default for Overlay<P> {
    fn default() -> Self {
        Self { ops: Vec::new() }
    }
}

impl<P> Overlay<P> {
    /// Show `patch` for the request `id`, issued at `now_ms`.
    pub(crate) fn push(&mut self, id: ReqId, patch: P, now_ms: u64) {
        self.ops.push(Op {
            id,
            patch,
            issued_at_ms: now_ms,
            state: OpState::InFlight,
        });
    }

    /// The request succeeded; `rev_now` is the newest revision of the topic seen
    /// so far. The patch stays until a newer one arrives.
    pub(crate) fn succeeded(&mut self, id: ReqId, rev_now: u64) {
        if let Some(op) = self.ops.iter_mut().find(|op| op.id == id) {
            op.state = OpState::Settled { rev: rev_now };
        }
    }

    /// The request failed (or was lost): drop its patch and return it.
    pub(crate) fn failed(&mut self, id: ReqId) -> Option<P> {
        let at = self.ops.iter().position(|op| op.id == id)?;
        Some(self.ops.remove(at).patch)
    }

    /// A confirmed body at `rev` was applied: drop every settled patch whose
    /// settle point is older. Returns how many were dropped.
    pub(crate) fn observe(&mut self, rev: u64) -> usize {
        self.retain(|op| !matches!(op.state, OpState::Settled { rev: settled } if rev > settled))
    }

    /// Drop patches issued more than `max_age_ms` before `now_ms`, whatever
    /// their state. Returns how many were dropped.
    pub(crate) fn expire(&mut self, now_ms: u64, max_age_ms: u64) -> usize {
        self.retain(|op| now_ms.saturating_sub(op.issued_at_ms) <= max_age_ms)
    }

    fn retain(&mut self, keep: impl Fn(&Op<P>) -> bool) -> usize {
        let before = self.ops.len();
        self.ops.retain(keep);
        before - self.ops.len()
    }

    /// The patches to show, oldest first.
    pub(crate) fn patches(&self) -> impl Iterator<Item = &P> {
        self.ops.iter().map(|op| &op.patch)
    }

    /// `confirmed` with every patch applied in order.
    pub(crate) fn project<C>(&self, mut confirmed: C, mut apply: impl FnMut(&mut C, &P)) -> C {
        for patch in self.patches() {
            apply(&mut confirmed, patch);
        }
        confirmed
    }

    pub(crate) fn len(&self) -> usize {
        self.ops.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }
}

#[cfg(test)]
#[path = "loop_adapter_tests.rs"]
mod tests;
