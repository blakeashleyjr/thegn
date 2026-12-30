//! When a client (desktop or browser) may restore its saved layout, and how
//! often a storage problem is reported.
//!
//! All of it is pure so it tests without a window; the shell only feeds it
//! events. A saved layout names daemon sessions, so it is applied against the
//! roster of the daemon that is *now* connected:
//!
//! - the daemon must have greeted (it is the daemon the storage key names),
//! - **and** its first live `sessions` body must have arrived. A body marked
//!   stale is a retained copy from before a gap, not a roster to prune
//!   against, so it does not count.
//!
//! A new greeting restarts the wait: a roster seen on a connection that has
//! since dropped says nothing about the next one.

use crate::net::{NetEvent, Topic, ViewBody};

/// Tracks the two preconditions of restoring a saved layout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RestoreGate {
    greeted: bool,
    roster_seen: bool,
}

impl RestoreGate {
    /// Note one event from the network driver.
    pub fn observe(&mut self, event: &NetEvent) {
        match event {
            NetEvent::Hello { .. } => {
                self.greeted = true;
                // A roster from before this greeting belongs to a connection
                // that is gone.
                self.roster_seen = false;
            }
            NetEvent::View {
                topic: Topic::Sessions,
                body: ViewBody::Sessions(_),
                stale,
                ..
            } if *stale != Some(true) => self.roster_seen = true,
            _ => {}
        }
    }

    /// Whether both the greeting and a live roster have arrived.
    pub fn ready(&self) -> bool {
        self.greeted && self.roster_seen
    }
}

/// A saved layout waiting for its [`RestoreGate`]. While it waits nothing may
/// be written over the saved copy: a run that ends before the daemon's roster
/// arrived must leave the layout for the next one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LayoutRestore {
    doc: Option<String>,
    gate: RestoreGate,
}

impl LayoutRestore {
    /// Hold `doc` (`None`: nothing was saved, so nothing is waited for).
    pub fn new(doc: Option<String>) -> Self {
        Self {
            doc,
            gate: RestoreGate::default(),
        }
    }

    /// Note one event from the network driver.
    pub fn observe(&mut self, event: &NetEvent) {
        self.gate.observe(event);
    }

    /// Whether a layout is still waiting, so saves must not be written.
    pub fn pending(&self) -> bool {
        self.doc.is_some()
    }

    /// The layout, once, when the gate is open.
    pub fn take_ready(&mut self) -> Option<String> {
        if self.gate.ready() {
            self.doc.take()
        } else {
            None
        }
    }
}

/// The one notice shown after a restore dropped `dropped` panes, or `None`
/// when nothing was dropped.
pub fn dropped_notice(dropped: usize) -> Option<String> {
    (dropped > 0).then(|| {
        if dropped == 1 {
            "1 saved pane was removed because its session no longer exists".to_string()
        } else {
            format!("{dropped} saved panes were removed because their sessions no longer exist")
        }
    })
}

/// Lets a failure that would otherwise repeat on every debounced save be
/// reported exactly once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReportOnce(bool);

impl ReportOnce {
    /// `true` the first time it is asked, `false` ever after.
    pub fn first(&mut self) -> bool {
        !std::mem::replace(&mut self.0, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_client::SessionInfo;

    fn hello() -> NetEvent {
        NetEvent::Hello { server: "d".into() }
    }

    fn roster(stale: Option<bool>) -> NetEvent {
        NetEvent::View {
            topic: Topic::Sessions,
            epoch: 1,
            rev: 1,
            stale,
            stale_since_ms: None,
            body: ViewBody::Sessions(vec![SessionInfo::default()]),
        }
    }

    #[test]
    fn restore_needs_the_greeting_and_the_first_live_roster() {
        let mut g = RestoreGate::default();
        assert!(!g.ready());
        g.observe(&hello());
        assert!(!g.ready(), "a greeting alone is not enough");
        g.observe(&roster(Some(false)));
        assert!(g.ready());

        let mut g = RestoreGate::default();
        g.observe(&roster(None));
        assert!(!g.ready(), "a roster without a greeting is not enough");
        g.observe(&hello());
        assert!(!g.ready(), "the roster predates this greeting");
        g.observe(&roster(None));
        assert!(g.ready(), "a daemon that does not report staleness counts");
    }

    #[test]
    fn a_stale_or_foreign_body_does_not_open_the_gate() {
        let mut g = RestoreGate::default();
        g.observe(&hello());
        g.observe(&roster(Some(true)));
        assert!(
            !g.ready(),
            "a retained roster is not the daemon's present one"
        );
        g.observe(&NetEvent::View {
            topic: Topic::Worktrees,
            epoch: 1,
            rev: 1,
            stale: None,
            stale_since_ms: None,
            body: ViewBody::Worktrees(Vec::new()),
        });
        g.observe(&NetEvent::View {
            topic: Topic::Sessions,
            epoch: 1,
            rev: 2,
            stale: None,
            stale_since_ms: None,
            body: ViewBody::Unknown,
        });
        assert!(!g.ready(), "only a sessions roster counts");
        g.observe(&roster(Some(false)));
        assert!(g.ready());
    }

    #[test]
    fn a_pending_layout_blocks_saves_until_it_is_handed_out_once() {
        let mut r = LayoutRestore::new(Some("doc".into()));
        assert!(r.pending() && r.take_ready().is_none());
        r.observe(&hello());
        // A failed list is a notice, never a roster.
        r.observe(&NetEvent::Notice("sessions.list: refused".into()));
        assert!(r.take_ready().is_none());
        assert!(r.pending(), "a failed list still blocks saves");
        r.observe(&roster(None));
        assert_eq!(r.take_ready().as_deref(), Some("doc"));
        assert!(!r.pending());
        r.observe(&roster(None));
        assert!(r.take_ready().is_none(), "a later roster restores nothing");
        assert!(!LayoutRestore::new(None).pending(), "nothing to protect");
    }

    #[test]
    fn vanished_panes_produce_one_notice_with_the_right_count() {
        assert_eq!(dropped_notice(0), None);
        assert!(
            dropped_notice(1)
                .unwrap()
                .starts_with("1 saved pane was removed")
        );
        assert!(
            dropped_notice(3)
                .unwrap()
                .starts_with("3 saved panes were removed")
        );
    }

    #[test]
    fn a_storage_problem_is_reported_once() {
        let mut r = ReportOnce::default();
        assert!(r.first());
        assert!(!r.first());
        assert!(!r.first());
    }
}
