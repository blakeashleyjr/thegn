//! The mentions poll as connectivity evidence (THE-4619).

use super::{PrSite, mentions_poll};
use thegn_core::connectivity::{self, Connectivity};
use thegn_core::forge::model::{PrHeader, PrStatus};
use thegn_core::forge::{Forge, ForgeCaps, ForgeError, Mention, PrRef, RepoRef};
use thegn_core::remote::GitLoc;

struct Fake(Result<Vec<Mention>, ForgeError>);

impl thegn_core::seam::Probe for Fake {
    fn probe(&self) -> thegn_core::seam::ProbeReport {
        thegn_core::seam::ProbeReport::new("forge", "github", thegn_core::seam::Availability::Ready)
    }
}

impl Forge for Fake {
    fn id(&self) -> &'static str {
        "github"
    }
    fn caps(&self) -> ForgeCaps {
        ForgeCaps::default()
    }
    fn repo_ref(&self, _: &GitLoc) -> Option<RepoRef> {
        Some(RepoRef {
            owner: "acme".into(),
            repo: "app".into(),
        })
    }
    fn pr_status(&self, _: &GitLoc, _: PrRef) -> Result<PrStatus, ForgeError> {
        Err(ForgeError::Unsupported("pr_status"))
    }
    fn pr_list(&self, _: &GitLoc, _: usize) -> Result<Vec<PrHeader>, ForgeError> {
        Ok(Vec::new())
    }
    fn mentions(&self, _: &GitLoc, _: &RepoRef) -> Result<Vec<Mention>, ForgeError> {
        self.0.clone()
    }
}

/// An answered poll ends the offline state even with no mentions in it; a
/// failed one does not.
#[test]
fn an_answered_mentions_poll_is_online_evidence() {
    if !crate::daemon::producers::in_own_process(
        "hydrate::mentions_tests::an_answered_mentions_poll_is_online_evidence",
    ) {
        return;
    }
    let _state = crate::testenv::IsolatedState::new();
    let db = thegn_core::db::Db::open_memory().unwrap();
    for _ in 0..3 {
        connectivity::report_failure();
    }
    let poll = |root: &str, result| {
        let loc = GitLoc::Local(root.into());
        mentions_poll(&db, root, &loc, &Fake(result), PrSite::Daemon, || true)
    };
    poll("/repo/a", Err(ForgeError::Offline));
    assert_eq!(connectivity::current(), Connectivity::Offline);
    poll("/repo/b", Ok(Vec::new()));
    assert_eq!(connectivity::current(), Connectivity::Online);
}
