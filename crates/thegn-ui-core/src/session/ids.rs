//! Authority-minted ids.
//!
//! If clients minted ids from the counters they read, two clients would both
//! pick `N`; the second op would be rejected, but only after that client had
//! optimistically shown pane `N` and routed keystrokes to it — on the
//! authority, pane `N` is the *other* client's pane. And a client could send
//! `u32::MAX - 1` and exhaust the id space for everyone.
//!
//! So a client never names a real id for something new. It sends a
//! **placeholder**: an id at or above [`LOCAL_ID_BASE`], minted from its own
//! counter ([`Replica::mint_pane`](super::Replica::mint_pane)). The authority
//! keeps a [`ClientIds`] table per client, [`resolve`](ClientIds::resolve)s the
//! op — each new placeholder becomes the next real id, each reference to an
//! earlier placeholder becomes the real id it was bound to — and applies the
//! *resolved* op, which is what it broadcasts, so followers (and the reducer)
//! only ever see real, strictly sequential ids. The originating client learns
//! the mapping from the [`IdBinding`]s on its delta or ack.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{IdKind, OpError, SessionModel, SessionOp};

/// The first placeholder id. Real ids are below it; `u32::MAX` (the center
/// tree's old sentinel) is inside the placeholder range and never valid.
pub const LOCAL_ID_BASE: u32 = 1 << 31;

/// Whether `id` is in the placeholder range (including the reserved
/// `u32::MAX`).
pub fn is_local_id(id: u32) -> bool {
    id >= LOCAL_ID_BASE
}

/// The most placeholder bindings the authority keeps per client.
pub(crate) const MAX_BOUND: usize = 4096;

/// A placeholder the authority replaced with a real id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdBinding {
    pub kind: IdKind,
    /// The client's placeholder.
    pub local: u32,
    /// The real id minted for it.
    pub id: u32,
}

/// What an id field of an op *is*, so resolution knows what to do with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IdRole {
    /// Introduces a new entity.
    New,
    /// Refers to an entity that already exists.
    Existing,
    /// A pane leaf of a replacement layout: kept if the tab holds it, new
    /// otherwise.
    NewOrExisting,
}

/// The authority's per-client table of bound placeholders.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ClientIds {
    bound: BTreeMap<u32, (IdKind, u32)>,
}

fn kind_index(kind: IdKind) -> usize {
    match kind {
        IdKind::Group => 0,
        IdKind::Tab => 1,
        IdKind::Pane => 2,
    }
}

impl ClientIds {
    /// An empty table (a client that has not introduced anything yet).
    pub fn new() -> ClientIds {
        ClientIds::default()
    }

    /// How many placeholders are bound.
    pub fn len(&self) -> usize {
        self.bound.len()
    }

    /// Whether nothing is bound.
    pub fn is_empty(&self) -> bool {
        self.bound.is_empty()
    }

    /// Every binding, for a snapshot sent to a client that missed the deltas
    /// which carried them ([`Resync::ids`](super::Resync)).
    pub fn bindings(&self) -> Vec<IdBinding> {
        self.bound
            .iter()
            .map(|(local, (kind, id))| IdBinding {
                kind: *kind,
                local: *local,
                id: *id,
            })
            .collect()
    }

    /// The real id a placeholder is bound to.
    pub fn real(&self, local: u32) -> Option<u32> {
        self.bound.get(&local).map(|(_, id)| *id)
    }

    /// Turn a client's op into the authoritative one: every new placeholder
    /// becomes the next real id of its kind, every reference to a bound
    /// placeholder becomes its real id. Pure: nothing is recorded until
    /// [`ClientIds::bind`] (so an op the reducer then rejects leaves no trace).
    ///
    /// Rejects, without effect:
    /// * an op that names a daemon session ([`OpError::AuthorityOnly`]) — a
    ///   client could otherwise hijack another pane's process;
    /// * a real id where a new one belongs ([`OpError::NotLocalId`]);
    /// * a placeholder it never bound ([`OpError::UnknownLocalId`]) or one it
    ///   already used ([`OpError::LocalIdReused`]);
    /// * more than 4096 bindings.
    pub fn resolve(
        &self,
        model: &SessionModel,
        op: &SessionOp,
    ) -> Result<(SessionOp, Vec<IdBinding>), OpError> {
        if op.names_session() {
            return Err(OpError::AuthorityOnly);
        }
        // A replacement layout keeps the panes the tab already holds.
        let kept: BTreeSet<u32> = match op {
            SessionOp::ApplyLayout { tab, .. } => {
                let tab = if is_local_id(*tab) {
                    self.real(*tab).unwrap_or(*tab)
                } else {
                    *tab
                };
                model
                    .tab(tab)
                    .map(|(_, t)| t.panes.keys().copied().collect())
                    .unwrap_or_default()
            }
            _ => BTreeSet::new(),
        };
        let mut next = [model.next_group, model.next_tab, model.next_pane];
        let mut fresh: BTreeMap<u32, u32> = BTreeMap::new();
        let mut bindings = Vec::new();
        let mut error: Option<OpError> = None;
        let mut resolved = op.clone();
        resolved.map_ids(&mut |kind, role, id| {
            if error.is_some() {
                return id;
            }
            if id == u32::MAX {
                error = Some(OpError::ReservedId { kind, id });
                return id;
            }
            if !is_local_id(id) {
                if role == IdRole::New || (role == IdRole::NewOrExisting && !kept.contains(&id)) {
                    error = Some(OpError::NotLocalId { kind, id });
                }
                return id;
            }
            if let Some(real) = fresh.get(&id) {
                return *real;
            }
            if let Some((_, real)) = self.bound.get(&id) {
                if role == IdRole::New {
                    error = Some(OpError::LocalIdReused(id));
                    return id;
                }
                return *real;
            }
            if role == IdRole::Existing {
                error = Some(OpError::UnknownLocalId(id));
                return id;
            }
            let counter = &mut next[kind_index(kind)];
            if *counter >= LOCAL_ID_BASE {
                error = Some(OpError::IdSpaceExhausted(kind));
                return id;
            }
            let real = *counter;
            *counter += 1;
            fresh.insert(id, real);
            bindings.push(IdBinding {
                kind,
                local: id,
                id: real,
            });
            real
        });
        if let Some(e) = error {
            return Err(e);
        }
        if self.bound.len().saturating_add(bindings.len()) > MAX_BOUND {
            return Err(OpError::TooManyLocalIds);
        }
        Ok((resolved, bindings))
    }

    /// Record the bindings of an op the reducer accepted. Entries whose real
    /// id has since left `model` are dropped once the table grows large, so a
    /// long-lived client does not hit the cap through churn alone.
    pub fn bind(&mut self, model: &SessionModel, bindings: &[IdBinding]) {
        for b in bindings {
            self.bound.insert(b.local, (b.kind, b.id));
        }
        if self.bound.len() > MAX_BOUND / 2 {
            self.bound.retain(|_, (kind, id)| match kind {
                IdKind::Group => model.find_group(*id).is_some(),
                IdKind::Tab => model.find_tab(*id).is_some(),
                IdKind::Pane => model.find_pane(*id).is_some(),
            });
        }
    }
}
