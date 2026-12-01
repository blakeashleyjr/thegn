//! Ordered structural intents for the shared pane layout.
//!
//! The compositor is still the local layout authority today, but its normal
//! split/focus path has the same acknowledgement shape as the daemon path:
//! inputs are stamped in arrival order, replies are bound to the workspace
//! incarnation that submitted them, and an uncertain result is reconciled
//! from a snapshot instead of being replayed automatically.

use std::collections::{HashSet, VecDeque};

use crate::center::{CenterTree, Dir, PaneId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LayoutIntent {
    Split {
        target: PaneId,
        dir: Dir,
        new: PaneId,
    },
    Focus {
        pane: PaneId,
    },
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LayoutSnapshot {
    pub(crate) workspace: String,
    pub(crate) epoch: u64,
    pub(crate) tree: CenterTree,
    pub(crate) focused: PaneId,
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LayoutReply {
    pub(crate) workspace: String,
    pub(crate) epoch: u64,
    pub(crate) sequence: u64,
    pub(crate) outcome: ReplyOutcome,
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ReplyOutcome {
    Applied(LayoutSnapshot),
    /// The authority definitely rejected the request. It must not be retried.
    Refused(String),
    /// The write may have committed; the snapshot is the only safe result.
    Ambiguous(LayoutSnapshot),
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplyDisposition {
    Applied { spawn: Option<PaneId> },
    Refused,
    Reconciled,
    Stale,
}

#[derive(Debug, Clone, Copy)]
struct Pending {
    sequence: u64,
    intent: LayoutIntent,
}

/// One FIFO per live workspace binding. Rebinding always advances `epoch`,
/// including A → B → A, so a late reply from the previous A is still stale.
#[derive(Debug, Default)]
pub(crate) struct LayoutIntents {
    workspace: String,
    epoch: u64,
    next_sequence: u64,
    pending: VecDeque<Pending>,
    spawned: HashSet<PaneId>,
}

impl LayoutIntents {
    pub(crate) fn new(workspace: impl Into<String>) -> Self {
        let mut this = Self::default();
        this.bind(workspace.into());
        this
    }

    pub(crate) fn bind(&mut self, workspace: impl Into<String>) {
        let workspace = workspace.into();
        if self.workspace != workspace {
            self.workspace = workspace;
            self.epoch = self.epoch.wrapping_add(1).max(1);
            self.pending.clear();
            self.spawned.clear();
        }
    }

    #[allow(dead_code)]
    pub(crate) fn binding(&self) -> (&str, u64) {
        (&self.workspace, self.epoch)
    }

    pub(crate) fn submit(&mut self, intent: LayoutIntent) -> u64 {
        self.next_sequence = self.next_sequence.wrapping_add(1).max(1);
        self.pending.push_back(Pending {
            sequence: self.next_sequence,
            intent,
        });
        self.next_sequence
    }

    pub(crate) fn split(
        &mut self,
        tree: &mut CenterTree,
        focused: &mut PaneId,
        target: PaneId,
        dir: Dir,
        new: PaneId,
    ) -> bool {
        let sequence = self.submit(LayoutIntent::Split { target, dir, new });
        self.apply_local(sequence, tree, focused)
    }

    pub(crate) fn focus(
        &mut self,
        tree: &mut CenterTree,
        focused: &mut PaneId,
        pane: PaneId,
    ) -> bool {
        let sequence = self.submit(LayoutIntent::Focus { pane });
        let applied = self.apply_local(sequence, tree, focused);
        if applied {
            tree.activate_stack_member(pane);
        }
        applied
    }

    #[allow(dead_code)]
    pub(crate) fn next(&self) -> Option<(u64, LayoutIntent)> {
        self.pending.front().map(|p| (p.sequence, p.intent))
    }

    /// Apply one queued intent to the local model. The queue is deliberately
    /// drained from the front, so a focus submitted after a split can never
    /// overtake the split acknowledgement.
    pub(crate) fn apply_local(
        &mut self,
        sequence: u64,
        tree: &mut CenterTree,
        focused: &mut PaneId,
    ) -> bool {
        let Some(front) = self.pending.front().copied() else {
            return false;
        };
        if front.sequence != sequence {
            return false;
        }
        let applied = match front.intent {
            LayoutIntent::Split { target, dir, new } => tree.split(target, dir, new),
            LayoutIntent::Focus { pane } => {
                if tree.pane_ids().contains(&pane) {
                    *focused = pane;
                    true
                } else {
                    false
                }
            }
        };
        self.pending.pop_front();
        applied
    }

    /// Claim the one PTY creation associated with an accepted split. Repeated
    /// snapshots or duplicate replies cannot cause a second spawn.
    #[allow(dead_code)]
    pub(crate) fn claim_spawn(&mut self, pane: PaneId) -> bool {
        self.spawned.insert(pane)
    }

    #[allow(dead_code)]
    pub(crate) fn settle(
        &mut self,
        reply: LayoutReply,
        current: &LayoutSnapshot,
    ) -> ReplyDisposition {
        if reply.workspace != self.workspace
            || reply.epoch != self.epoch
            || current.workspace != self.workspace
            || current.epoch != self.epoch
        {
            return ReplyDisposition::Stale;
        }
        let Some(front) = self.pending.front().copied() else {
            return ReplyDisposition::Stale;
        };
        if front.sequence != reply.sequence {
            return ReplyDisposition::Stale;
        }
        let intent = self.pending.pop_front().expect("front exists").intent;
        match reply.outcome {
            ReplyOutcome::Refused(_) => ReplyDisposition::Refused,
            ReplyOutcome::Applied(snapshot) => {
                let spawn = match intent {
                    LayoutIntent::Split { new, .. }
                        if snapshot.tree.pane_ids().contains(&new) && self.claim_spawn(new) =>
                    {
                        Some(new)
                    }
                    _ => None,
                };
                ReplyDisposition::Applied { spawn }
            }
            ReplyOutcome::Ambiguous(snapshot) => {
                // Never replay an uncertain write. If the authoritative
                // snapshot contains the requested leaf, only claim its spawn.
                if let LayoutIntent::Split { new, .. } = intent
                    && snapshot.tree.pane_ids().contains(&new)
                {
                    let _ = self.claim_spawn(new);
                }
                ReplyDisposition::Reconciled
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(q: &LayoutIntents, tree: CenterTree, focused: PaneId) -> LayoutSnapshot {
        let (workspace, epoch) = q.binding();
        LayoutSnapshot {
            workspace: workspace.into(),
            epoch,
            tree,
            focused,
        }
    }

    #[test]
    fn rapid_split_then_focus_stays_fifo() {
        let mut q = LayoutIntents::new("a");
        let mut tree = CenterTree::single(1);
        let mut focused = 1;
        let split = q.submit(LayoutIntent::Split {
            target: 1,
            dir: Dir::Row,
            new: 2,
        });
        let focus = q.submit(LayoutIntent::Focus { pane: 2 });
        assert_eq!(
            q.next(),
            Some((
                split,
                LayoutIntent::Split {
                    target: 1,
                    dir: Dir::Row,
                    new: 2
                }
            ))
        );
        assert!(q.apply_local(split, &mut tree, &mut focused));
        assert_eq!(q.next(), Some((focus, LayoutIntent::Focus { pane: 2 })));
        assert!(q.apply_local(focus, &mut tree, &mut focused));
        assert_eq!(focused, 2);
    }

    #[test]
    fn previous_workspace_replies_are_rejected_after_switching_back() {
        let mut q = LayoutIntents::new("a");
        let old_epoch = q.binding().1;
        let sequence = q.submit(LayoutIntent::Focus { pane: 1 });
        q.bind("b");
        q.bind("a");
        let current = snapshot(&q, CenterTree::single(1), 1);
        assert_eq!(
            q.settle(
                LayoutReply {
                    workspace: "a".into(),
                    epoch: old_epoch,
                    sequence,
                    outcome: ReplyOutcome::Applied(current.clone()),
                },
                &current,
            ),
            ReplyDisposition::Stale
        );
    }

    #[test]
    fn lost_reply_reconciles_without_replaying_or_spawning_twice() {
        let mut q = LayoutIntents::new("a");
        let sequence = q.submit(LayoutIntent::Split {
            target: 1,
            dir: Dir::Row,
            new: 2,
        });
        let tree = {
            let mut tree = CenterTree::single(1);
            assert!(tree.split(1, Dir::Row, 2));
            tree
        };
        let current = snapshot(&q, tree.clone(), 2);
        let reply = LayoutReply {
            workspace: "a".into(),
            epoch: q.binding().1,
            sequence,
            outcome: ReplyOutcome::Ambiguous(current.clone()),
        };
        assert_eq!(
            q.settle(reply.clone(), &current),
            ReplyDisposition::Reconciled
        );
        assert_eq!(q.settle(reply, &current), ReplyDisposition::Stale);
        assert!(!q.claim_spawn(2), "reconciliation already claimed the pane");
    }

    #[test]
    fn definite_refusal_is_not_replayed() {
        let mut q = LayoutIntents::new("a");
        let sequence = q.submit(LayoutIntent::Focus { pane: 9 });
        let current = snapshot(&q, CenterTree::single(1), 1);
        assert_eq!(
            q.settle(
                LayoutReply {
                    workspace: "a".into(),
                    epoch: q.binding().1,
                    sequence,
                    outcome: ReplyOutcome::Refused("pane is not in this tab".into()),
                },
                &current,
            ),
            ReplyDisposition::Refused
        );
        assert!(q.next().is_none());
    }

    #[test]
    fn later_reply_cannot_overtake_the_head_of_the_queue() {
        let mut q = LayoutIntents::new("a");
        let first = q.submit(LayoutIntent::Focus { pane: 1 });
        let second = q.submit(LayoutIntent::Focus { pane: 1 });
        let current = snapshot(&q, CenterTree::single(1), 1);
        let epoch = q.binding().1;
        let reply = |sequence| LayoutReply {
            workspace: "a".into(),
            epoch,
            sequence,
            outcome: ReplyOutcome::Refused("test refusal".into()),
        };
        assert_eq!(q.settle(reply(second), &current), ReplyDisposition::Stale);
        assert_eq!(q.next(), Some((first, LayoutIntent::Focus { pane: 1 })));
        assert_eq!(q.settle(reply(first), &current), ReplyDisposition::Refused);
    }
}
