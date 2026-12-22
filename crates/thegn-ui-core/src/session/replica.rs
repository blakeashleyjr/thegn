//! A client's optimistic replica of the shared session.
//!
//! ```text
//! struct Replica { confirmed, pending: [(seq, op)], predicted }
//! ```
//!
//! * [`Replica::submit`] applies a local op to the **prediction** at once, for
//!   latency, and returns the [`OpRequest`] to send. An op the prediction
//!   already refuses is reported locally and never sent.
//! * The **confirmed** model only ever advances by authoritative deltas
//!   ([`Replica::on_delta`]) or a snapshot ([`Replica::resync`]).
//! * After every message the prediction is **rebuilt**: the confirmed model
//!   plus the ops still in flight, replayed in order. Rolling back a rejected
//!   op is therefore just dropping it from the queue and rebuilding — no
//!   inverse ops exist. An in-flight op that no longer applies on top of what
//!   other clients did is dropped from the *prediction* and reported; the
//!   authority gets the last word on whether it lands.
//! * New ids are **placeholders** ([`Replica::mint_pane`]). When the authority
//!   answers, [`IdBinding`]s say what each became; the replica rewrites the
//!   ids in ops still in flight and hands the bindings back
//!   ([`ReplicaUpdate::bound`]) so the caller can translate its own view
//!   ([`Replica::translate`]).
//!
//! Only [`ViewEffect`]s come out of a replica: spawning, killing and
//! persisting are the authority's.

use std::collections::{BTreeMap, VecDeque};

use super::{
    Ack, ClientId, DeltaError, IdBinding, IdKind, LOCAL_ID_BASE, OpError, OpOrigin, OpRequest,
    Rejected, SessionDelta, SessionModel, SessionOp, ViewEffect,
};

/// The most ops a replica keeps in flight; past it `submit` refuses, so a
/// disconnected client cannot queue without bound.
pub const MAX_PENDING: usize = 256;

#[derive(Debug, Clone, PartialEq)]
struct Pending {
    seq: u64,
    op: SessionOp,
}

/// The result of [`Replica::submit`].
#[derive(Debug, Clone, PartialEq)]
pub struct Submitted {
    /// What to send to the authority.
    pub request: OpRequest,
    /// What the prediction changed, for repainting at once.
    pub view: Vec<ViewEffect>,
}

/// What a message did to the replica.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ReplicaUpdate {
    /// View effects of the authoritative change (the confirmed delta).
    pub view: Vec<ViewEffect>,
    /// In-flight ops that no longer apply to the rebuilt prediction, by
    /// sequence number.
    pub dropped: Vec<(u64, OpError)>,
    /// Placeholders that became real ids with this message.
    pub bound: Vec<IdBinding>,
}

/// An authoritative snapshot a client fetched after a gap.
#[derive(Debug, Clone, PartialEq)]
pub struct Resync {
    pub model: SessionModel,
    /// The highest sequence number of *this client's* ops the snapshot already
    /// includes (`0`: none). Those ops must not be replayed on top of it.
    pub applied: u64,
    /// What the placeholders of those ops became.
    pub ids: Vec<IdBinding>,
}

/// See the module docs above.
#[derive(Debug, Clone, PartialEq)]
pub struct Replica {
    client: ClientId,
    confirmed: SessionModel,
    predicted: SessionModel,
    pending: VecDeque<Pending>,
    next_seq: u64,
    next_local: u32,
    aliases: BTreeMap<u32, u32>,
}

impl Replica {
    /// A replica of `snapshot`, for the client the authority named `client`.
    pub fn new(client: ClientId, snapshot: SessionModel) -> Replica {
        Replica {
            client,
            predicted: snapshot.clone(),
            confirmed: snapshot,
            pending: VecDeque::new(),
            next_seq: 1,
            next_local: LOCAL_ID_BASE,
            aliases: BTreeMap::new(),
        }
    }

    /// What this client should draw: the prediction.
    pub fn model(&self) -> &SessionModel {
        &self.predicted
    }

    /// The last model the authority confirmed.
    pub fn confirmed(&self) -> &SessionModel {
        &self.confirmed
    }

    /// Ops sent and not yet answered.
    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    /// The client id the authority gave this replica.
    pub fn client(&self) -> ClientId {
        self.client
    }

    fn mint(&mut self, kind: IdKind) -> Result<u32, OpError> {
        let id = self.next_local;
        if id >= u32::MAX - 1 {
            return Err(OpError::IdSpaceExhausted(kind));
        }
        self.next_local = id + 1;
        Ok(id)
    }

    /// A placeholder group id for an op this client is about to build.
    pub fn mint_group(&mut self) -> Result<u32, OpError> {
        self.mint(IdKind::Group)
    }

    /// A placeholder tab id.
    pub fn mint_tab(&mut self) -> Result<u32, OpError> {
        self.mint(IdKind::Tab)
    }

    /// A placeholder pane id.
    pub fn mint_pane(&mut self) -> Result<u32, OpError> {
        self.mint(IdKind::Pane)
    }

    /// What a placeholder became, or `id` itself if it is not (or not yet)
    /// bound. Use it to translate a [`ClientView`](super::ClientView) after an
    /// update that reports [`ReplicaUpdate::bound`].
    pub fn translate(&self, id: u32) -> u32 {
        self.aliases.get(&id).copied().unwrap_or(id)
    }

    /// Apply a local op to the prediction and queue it. `Err` means the
    /// prediction refuses it; nothing is queued or sent.
    pub fn submit(&mut self, mut op: SessionOp) -> Result<Submitted, OpError> {
        if self.pending.len() >= MAX_PENDING {
            return Err(OpError::TooManyLocalIds);
        }
        // Resolve any placeholder this op already references.
        op.map_ids(&mut |_, _, id| self.aliases.get(&id).copied().unwrap_or(id));
        let view = self.predicted.apply_predicted(&op)?;
        // An op built elsewhere may carry placeholders above our counter.
        let mut highest = self.next_local;
        op.clone().map_ids(&mut |_, _, id| {
            if super::is_local_id(id) && id != u32::MAX {
                highest = highest.max(id.saturating_add(1));
            }
            id
        });
        self.next_local = highest;
        let seq = self.next_seq;
        self.next_seq = seq.saturating_add(1);
        self.pending.push_back(Pending {
            seq,
            op: op.clone(),
        });
        Ok(Submitted {
            request: OpRequest {
                origin: OpOrigin {
                    client: self.client,
                    seq,
                },
                base_rev: self.confirmed.rev,
                op,
            },
            view,
        })
    }

    /// Take an authoritative delta. `Err` means fetch a snapshot and
    /// [`Replica::resync`]; the replica is unchanged.
    pub fn on_delta(&mut self, delta: &SessionDelta) -> Result<ReplicaUpdate, DeltaError> {
        let view = self.confirmed.apply_delta(delta)?;
        let mut update = self.settle(delta.origin, &delta.ids);
        update.view = view;
        Ok(update)
    }

    /// Take the authority's answer to an op that changed nothing.
    pub fn on_ack(&mut self, ack: &Ack) -> ReplicaUpdate {
        self.settle(Some(ack.origin), &ack.ids)
    }

    /// Take the authority's refusal: the op leaves the queue and the
    /// prediction is rebuilt without it.
    pub fn on_rejected(&mut self, rejected: &Rejected) -> ReplicaUpdate {
        self.settle(Some(rejected.origin), &[])
    }

    /// Replace the confirmed model with a fresh snapshot. Ops the snapshot
    /// already includes leave the queue; the rest are replayed on top.
    pub fn resync(&mut self, snapshot: Resync) -> ReplicaUpdate {
        self.confirmed = snapshot.model;
        self.pending.retain(|p| p.seq > snapshot.applied);
        let mut update = self.settle(None, &snapshot.ids);
        update.view = vec![ViewEffect::GroupsChanged];
        update
    }

    /// Retire the op `origin` names (if it is ours), learn `ids`, rewrite
    /// what is still in flight and rebuild the prediction.
    fn settle(&mut self, origin: Option<OpOrigin>, ids: &[IdBinding]) -> ReplicaUpdate {
        if let Some(o) = origin.filter(|o| o.client == self.client) {
            self.pending.retain(|p| p.seq != o.seq);
        }
        for b in ids {
            self.aliases.insert(b.local, b.id);
        }
        let aliases = &self.aliases;
        for p in &mut self.pending {
            p.op.map_ids(&mut |_, _, id| aliases.get(&id).copied().unwrap_or(id));
        }
        let dropped = self.rebuild();
        if self.pending.is_empty() {
            self.aliases.clear();
        }
        ReplicaUpdate {
            view: Vec::new(),
            dropped,
            bound: ids.to_vec(),
        }
    }

    /// The prediction is the confirmed model with the in-flight ops replayed.
    fn rebuild(&mut self) -> Vec<(u64, OpError)> {
        self.predicted = self.confirmed.clone();
        let mut dropped = Vec::new();
        for p in &self.pending {
            if let Err(e) = self.predicted.apply_predicted(&p.op) {
                dropped.push((p.seq, e));
            }
        }
        dropped
    }
}
