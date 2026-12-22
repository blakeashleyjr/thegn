//! A tiny in-memory network: one authority, several [`Replica`]s, and FIFO
//! queues between them that a test drains in whatever interleaving it likes.

use std::collections::{BTreeMap, VecDeque};

use super::*;

/// What the authority sends a client.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)] // a test queue: not worth boxing
pub(crate) enum Msg {
    Delta(SessionDelta),
    Ack(Ack),
    Rejected(Rejected),
}

pub(crate) struct Net {
    pub auth: SessionModel,
    ids: BTreeMap<ClientId, ClientIds>,
    /// The highest sequence number of each client the authority has applied.
    applied: BTreeMap<ClientId, u64>,
    pub clients: BTreeMap<ClientId, Replica>,
    outbox: BTreeMap<ClientId, VecDeque<OpRequest>>,
    inbox: BTreeMap<ClientId, VecDeque<Msg>>,
    /// Every authority effect list, in application order.
    pub effects: Vec<Effects>,
    pub rejected: usize,
    pub resyncs: usize,
}

impl Net {
    pub fn new(auth: SessionModel, clients: &[ClientId]) -> Net {
        let mut net = Net {
            clients: BTreeMap::new(),
            ids: BTreeMap::new(),
            applied: BTreeMap::new(),
            outbox: BTreeMap::new(),
            inbox: BTreeMap::new(),
            effects: Vec::new(),
            rejected: 0,
            resyncs: 0,
            auth,
        };
        for c in clients {
            net.clients.insert(*c, Replica::new(*c, net.auth.clone()));
            net.ids.insert(*c, ClientIds::new());
            net.outbox.insert(*c, VecDeque::new());
            net.inbox.insert(*c, VecDeque::new());
        }
        net
    }

    pub fn client(&mut self, c: ClientId) -> &mut Replica {
        self.clients.get_mut(&c).expect("client")
    }

    /// The client applies `op` to its prediction and queues the request.
    pub fn submit(&mut self, c: ClientId, op: SessionOp) -> Result<Vec<ViewEffect>, OpError> {
        let sent = self.client(c).submit(op)?;
        self.outbox
            .get_mut(&c)
            .expect("outbox")
            .push_back(sent.request);
        Ok(sent.view)
    }

    /// The next message for `c`, without delivering it.
    pub fn inbox_front(&self, c: ClientId) -> Msg {
        self.inbox[&c].front().cloned().expect("a queued message")
    }

    /// Discard the next message for `c` (a lost or hand-delivered one).
    pub fn pop_front(&mut self, c: ClientId) {
        self.inbox.get_mut(&c).and_then(VecDeque::pop_front);
    }

    /// The authority handles the oldest queued request of `c`. `false` if none.
    pub fn serve(&mut self, c: ClientId) -> bool {
        let Some(req) = self.outbox.get_mut(&c).and_then(VecDeque::pop_front) else {
            return false;
        };
        let ids = self.ids.get_mut(&c).expect("ids");
        match self.auth.apply_request(ids, &req) {
            Ok(applied) => {
                self.applied.insert(c, req.origin.seq);
                self.effects.push(applied.effects);
                match applied.reply {
                    Reply::Delta(d) => {
                        for q in self.inbox.values_mut() {
                            q.push_back(Msg::Delta(d.clone()));
                        }
                    }
                    Reply::Ack(a) => self
                        .inbox
                        .get_mut(&c)
                        .expect("inbox")
                        .push_back(Msg::Ack(a)),
                }
            }
            Err(r) => {
                self.rejected += 1;
                self.inbox
                    .get_mut(&c)
                    .expect("inbox")
                    .push_back(Msg::Rejected(r));
            }
        }
        true
    }

    /// The client takes its next message. `false` if none.
    pub fn deliver(&mut self, c: ClientId) -> bool {
        let Some(msg) = self.inbox.get_mut(&c).and_then(VecDeque::pop_front) else {
            return false;
        };
        let replica = self.clients.get_mut(&c).expect("client");
        match msg {
            Msg::Delta(d) => {
                if replica.on_delta(&d).is_err() {
                    self.resyncs += 1;
                    replica.resync(Resync {
                        model: self.auth.clone(),
                        applied: self.applied.get(&c).copied().unwrap_or(0),
                        ids: self.ids[&c].bindings(),
                    });
                    // Everything queued for this client before the snapshot is
                    // already in it.
                    self.inbox.get_mut(&c).expect("inbox").retain(|m| match m {
                        Msg::Delta(d) => d.rev > self.auth.rev,
                        _ => true,
                    });
                }
            }
            Msg::Ack(a) => {
                replica.on_ack(&a);
            }
            Msg::Rejected(r) => {
                replica.on_rejected(&r);
            }
        }
        true
    }

    /// Serve and deliver until every queue is empty.
    pub fn drain(&mut self) {
        loop {
            let ids: Vec<ClientId> = self.clients.keys().copied().collect();
            let mut busy = false;
            for c in &ids {
                busy |= self.serve(*c);
            }
            for c in &ids {
                while self.deliver(*c) {
                    busy = true;
                }
            }
            if !busy {
                break;
            }
        }
    }

    /// The same check as [`Net::assert_converged`], as a value.
    pub fn converged(&self) -> Result<(), String> {
        if let Err(v) = self.auth.validate() {
            return Err(format!("authority invalid: {v:?}"));
        }
        for (c, r) in &self.clients {
            if r.confirmed() != &self.auth {
                return Err(format!("client {c}: confirmed diverged"));
            }
            if r.pending() != 0 {
                return Err(format!("client {c}: ops still in flight"));
            }
            if r.model() != &self.auth {
                return Err(format!("client {c}: prediction diverged"));
            }
        }
        Ok(())
    }

    /// At quiescence every replica's confirmed model is the authority's, and
    /// with nothing in flight its prediction is too.
    pub fn assert_converged(&self) {
        assert_eq!(self.auth.validate(), Ok(()));
        for (c, r) in &self.clients {
            assert_eq!(r.confirmed(), &self.auth, "client {c}: confirmed diverged");
            assert_eq!(r.pending(), 0, "client {c}: ops still in flight");
            assert_eq!(r.model(), &self.auth, "client {c}: prediction diverged");
        }
    }
}
