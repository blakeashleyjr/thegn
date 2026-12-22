//! Request generations for the git and review reads and mutations.
//!
//! Every request the app sends carries a number from [`Reqs::issue`]; the
//! driver echoes it on the reply. A reply is applied only when it answers the
//! **latest** request of its kind ([`Reqs::accepts`]): a slow answer to an
//! older request (another worktree, another file, a refresh that was
//! superseded) is dropped instead of overwriting a newer one.
//!
//! `0` is the unversioned number (a hand-built event in a test or a scene):
//! it is always applied, like revision `0` in the view store.

use std::collections::HashMap;

/// What a request is for. One request of each kind is current at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReqKind {
    /// The changed-file list of the diff surface (a page of it).
    DiffList,
    /// One file's hunks.
    DiffFile,
    /// The review surface's data (pull request, checks, queues).
    Review,
    /// The selected check's log.
    Logs,
    /// The bindings picker read or mutation.
    Bindings,
    /// A git mutation (stage, commit, fetch, pull, push). One at a time.
    Mutation,
    /// A CI rerun or cancel. One at a time.
    Ci,
    /// A daemon catalog action invocation.
    SessionAction,
    /// A notification mark-read mutation.
    Notification,
    /// The isolation-profile read that opens the profile picker.
    SandboxPick,
    /// The isolation-profile read that gates a drawer launch.
    DrawerGate,
    /// The Info report read that opens the Info dialog.
    Info,
    /// The placement plan and trace read that opens its report dialog.
    Placement,
}

/// The current request of each kind.
#[derive(Clone, Debug, Default)]
pub struct Reqs {
    next: u64,
    current: HashMap<ReqKind, u64>,
}

impl Reqs {
    /// A fresh number for a request of `kind`; it becomes the kind's current
    /// one, so every earlier request's reply is now stale.
    pub fn issue(&mut self, kind: ReqKind) -> u64 {
        self.next += 1;
        self.current.insert(kind, self.next);
        self.next
    }

    /// Whether a reply numbered `req` still answers the current request of `kind`.
    pub fn accepts(&self, kind: ReqKind, req: u64) -> bool {
        req == 0 || self.current.get(&kind) == Some(&req)
    }

    /// Forget `kind`: nothing is awaited, so any reply is stale.
    pub fn retire(&mut self, kind: ReqKind) {
        self.current.remove(&kind);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_latest_request_of_a_kind_is_accepted() {
        let mut r = Reqs::default();
        let first = r.issue(ReqKind::DiffFile);
        let second = r.issue(ReqKind::DiffFile);
        assert_ne!(first, second);
        assert!(!r.accepts(ReqKind::DiffFile, first), "superseded");
        assert!(r.accepts(ReqKind::DiffFile, second));
    }

    #[test]
    fn kinds_are_independent_and_numbers_never_repeat() {
        let mut r = Reqs::default();
        let a = r.issue(ReqKind::DiffList);
        let b = r.issue(ReqKind::Review);
        assert!(r.accepts(ReqKind::DiffList, a) && r.accepts(ReqKind::Review, b));
        assert!(!r.accepts(ReqKind::DiffList, b), "another kind's number");
        assert_ne!(a, b);
    }

    #[test]
    fn a_retired_kind_accepts_only_the_unversioned_number() {
        let mut r = Reqs::default();
        let a = r.issue(ReqKind::Logs);
        r.retire(ReqKind::Logs);
        assert!(!r.accepts(ReqKind::Logs, a));
        assert!(r.accepts(ReqKind::Logs, 0), "0 is the unversioned number");
        assert!(!r.accepts(ReqKind::Mutation, a));
    }
}
