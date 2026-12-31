//! The subscribed `panel:<worktree>:review` provider view.

use std::time::Duration;

use thegn_core::forge::model::PanelState;
use thegn_core::view::{
    ReviewCommentView, ReviewSubmissionView, ReviewThreadView, ReviewView, encode_fitting,
};

use super::service::DaemonService;
use super::views::Built;

pub(crate) const REFRESH: Duration = Duration::from_secs(60);

/// Whether the PR cache (the same rows `panel:pr` projects) knows a PR for
/// `worktree`. The review topic is a *conversation* fetch: it runs only for a
/// worktree the cache already says has a PR, so a worktree without one costs
/// no provider call at all (the topic ends instead of polling a forge).
fn cache_knows_a_pr(rows: &[thegn_svc::control::PrStatusRow], worktree: &str) -> bool {
    let key = worktree.trim_end_matches('/');
    rows.iter()
        .any(|row| row.number > 0 && row.worktree.trim_end_matches('/') == key)
}

pub(crate) async fn build(svc: &std::sync::Arc<DaemonService>, path: &str) -> Built {
    use thegn_svc::control::ControlApi as _;
    match svc.pr_status().await {
        Ok(reply) if cache_knows_a_pr(&reply.prs, path) => {}
        Ok(_) => return Built::Gone,
        Err(_) => return Built::Failed,
    }
    let path = path.to_owned();
    let row = match svc
        .with_db(thegn_core::store::WorkspaceStore::worktrees)
        .await
    {
        Ok(rows) => match rows.into_iter().find(|row| row.worktree == path) {
            Some(row) => row,
            None => return Built::Gone,
        },
        Err(_) => return Built::Failed,
    };
    let result = tokio::task::spawn_blocking(move || {
        let loc = thegn_core::remote::GitLoc::from_db(&row.worktree, Some(&row.location));
        let forges = crate::forge_handle::get();
        let forge = forges.for_loc(&loc);
        let panel = forge.pr_panel(
            &loc,
            thegn_core::forge::PrRef::Current,
            thegn_core::forge::PrDepth::Full,
        );
        let pr = match panel.state {
            PanelState::Pr(pr) => pr,
            PanelState::NoPr | PanelState::NoGh | PanelState::NotAuthenticated => return Ok(None),
            _ => return Err("pull request provider did not return a PR".to_owned()),
        };
        let Some((owner, repo)) = thegn_core::forge::model::owner_repo_from_url(&pr.url) else {
            return Err("pull request URL has no repository identity".to_owned());
        };
        let conversation = forge
            .conversation(&loc, &thegn_core::forge::RepoRef { owner, repo }, pr.number)
            .map_err(|error| error.to_string())?;
        Ok(Some(ReviewView {
            base: pr.base_ref_name,
            head_oid: pr.head_ref_oid,
            mergeability: (!pr.mergeable.is_empty()).then_some(pr.mergeable),
            labels: pr.labels,
            body: pr.body,
            reviews: conversation
                .reviews
                .into_iter()
                .map(|review| ReviewSubmissionView {
                    author: review.author,
                    state: review.state,
                    body: review.body,
                    submitted_at: review.submitted_at,
                })
                .collect(),
            comments: conversation
                .comments
                .into_iter()
                .map(|comment| ReviewCommentView {
                    id: comment.id,
                    author: comment.author,
                    body: comment.body,
                    created_at: comment.created_at,
                })
                .collect(),
            threads: conversation
                .threads
                .into_iter()
                .map(|thread| ReviewThreadView {
                    id: thread.id,
                    path: thread.path,
                    line: thread.line,
                    resolved: thread.resolved,
                    comments: thread
                        .comments
                        .into_iter()
                        .map(|comment| ReviewCommentView {
                            id: comment.id,
                            author: comment.author,
                            body: comment.body,
                            created_at: comment.created_at,
                        })
                        .collect(),
                })
                .collect(),
            conversation_fetched_at: thegn_core::util::now(),
            truncated: false,
        }))
    })
    .await;
    match result {
        Ok(Ok(Some(view))) => {
            let bytes = encode_fitting(view);
            Built::Body(
                String::from_utf8(bytes)
                    .unwrap_or_else(|_| thegn_core::view::TRUNCATED_BODY.to_owned()),
            )
        }
        Ok(Ok(None)) => Built::Gone,
        Ok(Err(error)) => {
            tracing::warn!(target: "thegn::views", %error, "review topic provider failed");
            Built::Failed
        }
        Err(error) => {
            tracing::warn!(target: "thegn::views", %error, "review topic worker failed");
            Built::Failed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(worktree: &str, number: u64) -> thegn_svc::control::PrStatusRow {
        thegn_svc::control::PrStatusRow {
            worktree: worktree.into(),
            branch: "b".into(),
            number,
            title: String::new(),
            state: "OPEN".into(),
            url: String::new(),
            is_draft: false,
            fetched_at: 1,
        }
    }

    #[test]
    fn only_a_cached_pr_for_this_worktree_allows_a_conversation_fetch() {
        let rows = vec![row("/w/a", 7), row("/w/zero", 0)];
        assert!(cache_knows_a_pr(&rows, "/w/a"));
        assert!(cache_knows_a_pr(&rows, "/w/a/"));
        assert!(!cache_knows_a_pr(&rows, "/w/b"));
        assert!(!cache_knows_a_pr(&rows, "/w/zero"));
        assert!(!cache_knows_a_pr(&[], "/w/a"));
    }

    #[test]
    fn review_view_fits_and_keeps_resolved_threads() {
        let view = ReviewView {
            threads: vec![ReviewThreadView {
                id: "thread-1".into(),
                path: "src/lib.rs".into(),
                line: Some(7),
                resolved: true,
                comments: vec![ReviewCommentView {
                    author: "reviewer".into(),
                    body: "fixed".into(),
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        let bytes = encode_fitting(view);
        let parsed: ReviewView = serde_json::from_slice(&bytes).unwrap();
        assert!(parsed.threads[0].resolved);
        assert_eq!(parsed.threads[0].comments[0].body, "fixed");
    }
}
