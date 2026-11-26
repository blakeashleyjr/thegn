//! Unknown outcomes: a mutation whose reply was lost.
//!
//! When the client library times out a mutation, or the daemon answers
//! `outcome_unknown`, the change may have been made. The app then does three
//! things, in this order, and never a fourth:
//!
//! 1. says so ("outcome unknown — checking");
//! 2. asks the daemon for the state the request touched (a refresh of the
//!    view topics, or the picker's own re-read) and keeps every control that
//!    could repeat the request off, **including a retry**: nothing here
//!    resends a mutation, because the daemon cannot yet tell a repeat from a
//!    new request;
//! 3. settles from what comes back: the first fresh body of a topic that
//!    request could have changed ends the wait, the controls come back, and
//!    the user is told to read the result off the refreshed screen.
//!
//! The ledger is pure: a list of what is unresolved, what settles each entry
//! and when to look again. The App's side (below) only turns its answers into
//! effects and toasts.

use std::time::Duration;

use thegn_gfx::pacing::Instant;

use super::{App, Effect, NetCmd};
use crate::net::fault::{Affects, Fault, GONE_TEXT, IN_PROGRESS_TEXT, OUTCOME_UNKNOWN_TEXT, Resolver};
use crate::net::{MutationError, Topic};
use crate::surfaces::toast::Level;

/// How long to wait for a refresh before asking again.
pub const RECHECK_EVERY: Duration = Duration::from_secs(4);
/// How many times to ask again, while connected, before saying the outcome
/// could not be confirmed. A disconnected app keeps waiting: there is nothing
/// to ask.
pub const MAX_RECHECKS: u32 = 3;

/// One lost reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// What it was about.
    pub affects: Affects,
    /// What was being done ("git push").
    pub what: String,
    checks: u32,
    next_check: Instant,
}

/// What a tick of the ledger asks for.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Tick {
    /// Surfaces to ask the daemon about again.
    pub recheck: Vec<Affects>,
    /// Entries that could not be confirmed: released, with a warning.
    pub gave_up: Vec<Item>,
}

/// Every lost reply still waiting for a fresh body.
#[derive(Debug, Default)]
pub struct Unresolved {
    items: Vec<Item>,
}

impl Unresolved {
    /// Record a lost reply. `false` when the same one is already recorded (a
    /// second report of the same request).
    pub fn note(&mut self, affects: Affects, what: &str, now: Instant) -> bool {
        if self
            .items
            .iter()
            .any(|i| i.affects == affects && i.what == what)
        {
            return false;
        }
        self.items.push(Item {
            affects,
            what: what.to_owned(),
            checks: 0,
            next_check: now + RECHECK_EVERY,
        });
        true
    }

    /// Whether a lost reply about `affects` is still waiting: the controls
    /// that could send it again stay off.
    pub fn blocks(&self, affects: Affects) -> bool {
        self.items.iter().any(|i| i.affects == affects)
    }

    /// Whether anything is waiting.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The entries `resolver` settles, removed.
    pub fn resolve(&mut self, resolver: Resolver) -> Vec<Item> {
        let (done, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.items)
            .into_iter()
            .partition(|i| i.affects.resolvers().contains(&resolver));
        self.items = kept;
        done
    }

    /// The entries a fresh body of `topic` settles, removed.
    pub fn resolve_topic(&mut self, topic: &Topic) -> Vec<Item> {
        let (done, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.items)
            .into_iter()
            .partition(|i| {
                i.affects.resolvers().iter().any(|r| match r {
                    Resolver::Topic(kind) => kind.matches(topic),
                    _ => false,
                })
            });
        self.items = kept;
        done
    }

    /// The moment to look again, if anything is waiting.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.items.iter().map(|i| i.next_check).min()
    }

    /// Look again at what is due. While `connected`, an entry that has been
    /// asked about [`MAX_RECHECKS`] times is released.
    pub fn tick(&mut self, now: Instant, connected: bool) -> Tick {
        let mut tick = Tick::default();
        let mut kept = Vec::new();
        for mut item in std::mem::take(&mut self.items) {
            if item.next_check > now {
                kept.push(item);
                continue;
            }
            if connected && item.checks >= MAX_RECHECKS {
                tick.gave_up.push(item);
                continue;
            }
            if connected {
                item.checks += 1;
            }
            item.next_check = now + RECHECK_EVERY;
            if !tick.recheck.contains(&item.affects) {
                tick.recheck.push(item.affects);
            }
            kept.push(item);
        }
        self.items = kept;
        tick
    }
}

/// What [`App::mutation_fault`] did with a failed mutation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Treatment {
    /// The reply was lost: the outcome is unknown and the controls stay off
    /// until it is settled. The user has been told.
    Unknown,
    /// One of the other special faults: the user has been told, the request is
    /// over and its controls are free.
    Told,
    /// An ordinary failure: the caller reports it as it always did.
    Ordinary,
}

impl App {
    /// The shared treatment of a failed mutation: a lost reply is recorded and
    /// re-read, work already running and a rate limit are told as such (and
    /// never retried), and a thing that no longer exists is refreshed away.
    /// Everything else is [`Treatment::Ordinary`].
    pub(super) fn mutation_fault(
        &mut self,
        affects: Affects,
        what: &str,
        error: &MutationError,
        fx: &mut Vec<Effect>,
    ) -> Treatment {
        match error.fault() {
            Fault::OutcomeUnknown => {
                self.on_outcome_unknown(affects, what.to_owned(), fx);
                Treatment::Unknown
            }
            Fault::InProgress => {
                self.notify(Level::Info, &format!("{what}: {IN_PROGRESS_TEXT}"));
                Treatment::Told
            }
            Fault::RateLimited { retry_after } => {
                self.notify(
                    Level::Warn,
                    &format!(
                        "{what}: the daemon is busy; try again in {}s",
                        retry_after.as_secs().max(1)
                    ),
                );
                Treatment::Told
            }
            Fault::Gone => {
                self.notify(
                    Level::Info,
                    &format!("{what}: it {GONE_TEXT}; the list was refreshed"),
                );
                fx.push(Effect::Net(NetCmd::Refresh));
                Treatment::Told
            }
            Fault::Other => Treatment::Ordinary,
        }
    }

    /// A mutation's reply was lost.
    pub(super) fn on_outcome_unknown(
        &mut self,
        affects: Affects,
        what: String,
        fx: &mut Vec<Effect>,
    ) {
        let now = self.now;
        if !self.unresolved.note(affects, &what, now) {
            return;
        }
        // The notice is mirrored into one toast; a second one would duplicate it.
        self.notice = Some(format!("{what}: {OUTCOME_UNKNOWN_TEXT}"));
        self.recheck(affects, fx);
        self.damage.statusbar = true;
        self.urgent = true;
        self.input_chrome();
    }

    /// Ask the daemon for what `affects` touched. Never resends the request.
    fn recheck(&mut self, affects: Affects, fx: &mut Vec<Effect>) {
        match affects {
            Affects::Bindings => {
                let worktree = match &self.surfaces.overlay {
                    Some(crate::surfaces::Overlay::Bindings(s)) => Some(s.worktree.clone()),
                    _ => self.panel_worktree(),
                };
                if let Some(worktree) = worktree {
                    let req = self.surfaces.reqs.issue(super::reqs::ReqKind::Bindings);
                    fx.push(Effect::Net(NetCmd::BindingsList { worktree, req }));
                }
            }
            Affects::Replace => self.preview_global_replace(fx),
            Affects::Git => {
                fx.push(Effect::Net(NetCmd::Refresh));
                self.refetch_diff(fx);
            }
            _ => fx.push(Effect::Net(NetCmd::Refresh)),
        }
    }

    /// Whether a lost reply about `affects` is still waiting. When it is, the
    /// caller does not send, and the user is told why.
    pub(super) fn outcome_blocks(&mut self, affects: Affects) -> bool {
        if !self.unresolved.blocks(affects) {
            return false;
        }
        self.notify(
            Level::Info,
            &format!(
                "still checking the last {} request ({OUTCOME_UNKNOWN_TEXT}); wait for it",
                affects.label()
            ),
        );
        true
    }

    /// A fresh body of `topic` arrived.
    pub(super) fn settle_outcomes_for_topic(&mut self, topic: &Topic) {
        if self.unresolved.is_empty() {
            return;
        }
        let done = self.unresolved.resolve_topic(topic);
        self.settled(done);
    }

    /// A non-view re-read arrived.
    pub(super) fn settle_outcomes(&mut self, resolver: Resolver) {
        if self.unresolved.is_empty() {
            return;
        }
        let done = self.unresolved.resolve(resolver);
        self.settled(done);
    }

    fn settled(&mut self, done: Vec<Item>) {
        for item in done {
            self.release(item.affects);
            self.notify(
                Level::Info,
                &format!(
                    "{}: checked; the screen shows the current state — verify the result",
                    item.what
                ),
            );
        }
        self.input_chrome();
    }

    /// Give the controls of `affects` back.
    fn release(&mut self, affects: Affects) {
        match affects {
            Affects::Git => {
                self.surfaces.git_busy = None;
                self.surfaces.reqs.retire(super::reqs::ReqKind::Mutation);
                if let Some(crate::surfaces::Overlay::Diff(s)) = &mut self.surfaces.overlay {
                    s.busy = None;
                }
            }
            Affects::Ci => {
                self.surfaces.reqs.retire(super::reqs::ReqKind::Ci);
                if let Some(crate::surfaces::Overlay::Checks(s)) = &mut self.surfaces.overlay {
                    s.busy = None;
                    s.revision = s.revision.wrapping_add(1);
                }
            }
            Affects::Bindings => {
                if let Some(crate::surfaces::Overlay::Bindings(s)) = &mut self.surfaces.overlay {
                    s.busy = false;
                }
            }
            _ => {}
        }
    }

    /// The ledger's own deadline.
    pub(super) fn outcome_deadline(&self) -> Option<Instant> {
        self.unresolved.next_deadline()
    }

    /// Look again at what is due.
    pub(super) fn fire_outcomes(&mut self, now: Instant, fx: &mut Vec<Effect>) {
        if self.unresolved.is_empty() {
            return;
        }
        let connected = matches!(self.conn, super::ConnState::Connected);
        let tick = self.unresolved.tick(now, connected);
        for affects in tick.recheck {
            self.recheck(affects, fx);
        }
        for item in tick.gave_up {
            self.release(item.affects);
            self.notify(
                Level::Warn,
                &format!(
                    "{}: could not confirm the outcome — check it before repeating it",
                    item.what
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests;
