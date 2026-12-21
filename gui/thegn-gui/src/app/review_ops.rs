//! Review-surface opening and existing control-route results.
use super::reqs::ReqKind;
use super::{App, Effect, NetCmd, UiAction};
use crate::net::ReviewSurface;
use crate::surfaces::toast::Level;
use crate::surfaces::{
    Overlay,
    checks::ChecksState,
    pr::{PrState, PullRequest},
    queues::{Issue, QueueRow},
};

impl App {
    pub(super) fn on_review_topic(&mut self, worktree: &str) {
        if !self.daemon_features.review_v1 {
            return;
        }
        let Some(review) = self.store.review(worktree).cloned() else {
            return;
        };
        if let Some(Overlay::PullRequest(state)) = &mut self.surfaces.overlay
            && state.worktree == worktree
        {
            state.truncated = review.truncated;
            state.conversation_fetched_at = review.conversation_fetched_at;
            if let Some(pr) = &mut state.pull_request {
                pr.base = review.base;
                pr.mergeability = review.mergeability;
                pr.labels = review.labels;
                if let Some(body) = review.body {
                    pr.description = body;
                }
                pr.reviewers = review
                    .reviews
                    .into_iter()
                    .map(|r| crate::surfaces::pr::Reviewer {
                        name: r.author,
                        state: r.state,
                    })
                    .collect();
                pr.comments = review
                    .comments
                    .into_iter()
                    .map(|c| crate::surfaces::pr::Comment {
                        author: c.author,
                        body: c.body,
                        created_at: c.created_at,
                    })
                    .collect();
                pr.threads = review.threads;
            }
            state.unavailable = None;
            self.input_chrome();
        }
    }

    pub(super) fn dispatch_review_action(&mut self, action: &UiAction, fx: &mut Vec<Effect>) {
        let Some(worktree) = self.panel_worktree() else {
            self.notify(
                Level::Warn,
                "review action unavailable: select a worktree first",
            );
            return;
        };
        let (overlay, surface) = match action {
            UiAction::OpenPr => (
                Overlay::PullRequest(Box::new(PrState {
                    worktree: worktree.clone(),
                    ..PrState::default()
                })),
                ReviewSurface::PullRequest,
            ),
            UiAction::OpenCi => {
                let mut checks = crate::surfaces::checks::ChecksState::default();
                checks.worktree = worktree.clone();
                (Overlay::Checks(Box::new(checks)), ReviewSurface::Checks)
            }
            UiAction::OpenMergeQueue | UiAction::OpenPrQueue => {
                (Overlay::Queues(Box::default()), ReviewSurface::Queues)
            }
            _ => return,
        };
        self.close_overlay();
        self.surfaces.overlay = Some(overlay);
        self.motion.palette_opened(self.now);
        // A new surface: whatever the last one was waiting for is stale.
        self.surfaces.reqs.retire(ReqKind::Logs);
        let req = self.surfaces.reqs.issue(ReqKind::Review);
        fx.push(Effect::Net(NetCmd::ReviewFetch {
            surface,
            worktree,
            req,
        }));
        self.input_chrome();
    }

    pub(super) fn on_review_data(
        &mut self,
        req: u64,
        surface: ReviewSurface,
        result: Result<serde_json::Value, String>,
        fx: &mut Vec<Effect>,
    ) {
        let kind = if surface == ReviewSurface::CheckLogs {
            ReqKind::Logs
        } else {
            ReqKind::Review
        };
        if !self.surfaces.reqs.accepts(kind, req) {
            return;
        }
        let worktree = match &self.surfaces.overlay {
            Some(Overlay::Checks(state)) => state.worktree.clone(),
            _ => self.panel_worktree().unwrap_or_default(),
        };
        let value = match result {
            Ok(v) => v,
            Err(e) => {
                let message = format!("Review data unavailable: {e}");
                match (surface, &mut self.surfaces.overlay) {
                    (ReviewSurface::PullRequest, Some(Overlay::PullRequest(state))) => {
                        // The previous worktree's pull request, with its
                        // "Open in browser" link, must not survive a failure.
                        state.pull_request = None;
                        state.unavailable = Some(message.clone());
                    }
                    (ReviewSurface::Checks, Some(Overlay::Checks(state))) => {
                        state.unavailable = Some(message.clone());
                    }
                    (ReviewSurface::CheckLogs, Some(Overlay::Checks(state))) => {
                        if let Some(check) = state.checks.get_mut(state.selected) {
                            check.log = Some(format!("Logs unavailable: {e}"));
                        }
                    }
                    (ReviewSurface::Queues, Some(Overlay::Queues(state))) => {
                        state.unavailable = Some(message.clone());
                    }
                    _ => {}
                }
                self.notify(Level::Warn, &format!("review data unavailable: {e}"));
                self.input_chrome();
                return;
            }
        };
        match (surface, &mut self.surfaces.overlay) {
            (ReviewSurface::PullRequest, Some(Overlay::PullRequest(state))) => {
                let row = value
                    .get("pr")
                    .and_then(|p| p.get("prs"))
                    .and_then(|p| p.as_array())
                    .and_then(|a| a.first())
                    .or_else(|| {
                        value
                            .get("pr")
                            .filter(|p| p.is_object() && p.get("title").is_some())
                    });
                state.pull_request = row.map(pull_request);
                if state.pull_request.is_none() {
                    state.unavailable = Some(
                        value
                            .get("pr_error")
                            .and_then(|v| v.as_str())
                            .map(str::to_owned)
                            .unwrap_or_else(|| {
                                "No pull request is associated with this worktree".into()
                            }),
                    );
                } else if let Some(row) = row {
                    let missing = missing_pr_fields(row);
                    state.unavailable = if !self.daemon_features.review_v1 && !missing.is_empty() {
                        Some(crate::surfaces::pr::MISSING_REVIEW_DTO.into())
                    } else {
                        (!missing.is_empty())
                            .then(|| format!("Not supplied by pr.status: {}", missing.join(", ")))
                    };
                }
            }
            (ReviewSurface::Checks, Some(Overlay::Checks(state))) => {
                let reply = value.get("checks");
                let parsed = reply
                    .and_then(crate::surfaces::checks::parse_runs)
                    .or_else(|| {
                        reply
                            .and_then(|r| r.get("runs"))
                            .and_then(crate::surfaces::checks::parse_runs)
                    });
                if let Some(checks) = parsed {
                    // A reload (after a rerun, say) keeps the user on the same
                    // job when it is still listed.
                    let was = state
                        .checks
                        .get(state.selected)
                        .map(|c| (c.run_id.clone(), c.job_id.clone()));
                    if let Some(run_id) = state.refresh_run_id.take() {
                        let mut refreshed = checks
                            .into_iter()
                            .filter(|check| check.run_id.as_deref() == Some(run_id.as_str()))
                            .collect::<Vec<_>>();
                        state
                            .checks
                            .retain(|check| check.run_id.as_deref() != Some(run_id.as_str()));
                        state.checks.append(&mut refreshed);
                    } else {
                        state.checks = checks;
                    }
                    state.selected = was
                        .and_then(|(run, job)| {
                            state
                                .checks
                                .iter()
                                .position(|c| c.run_id == run && c.job_id == job)
                        })
                        .unwrap_or(0)
                        .min(state.checks.len().saturating_sub(1));
                    state.unavailable = None;
                } else {
                    state.unavailable = Some(
                        value
                            .get("checks_error")
                            .and_then(|v| v.as_str())
                            .unwrap_or("CI run rows are not available")
                            .to_owned(),
                    );
                }
                state.revision = state.revision.wrapping_add(1);
                if let Some(check) = state.checks.get(state.selected)
                    && let (Some(run), Some(job)) = (&check.run_id, &check.job_id)
                {
                    let req = self.surfaces.reqs.issue(ReqKind::Logs);
                    fx.push(Effect::Net(NetCmd::ReviewLogs {
                        worktree,
                        run: run.clone(),
                        job: job.clone(),
                        req,
                    }));
                }
            }
            (ReviewSurface::CheckLogs, Some(Overlay::Checks(state))) => {
                let log = value
                    .get("logs")
                    .and_then(serde_json::Value::as_array)
                    .map(|rows| {
                        rows.iter()
                            .filter_map(|r| r.get("text").and_then(|v| v.as_str()))
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                if let Some(check) = state.checks.get_mut(state.selected) {
                    ChecksState::set_log(check, log);
                }
                state.revision = state.revision.wrapping_add(1);
            }
            (ReviewSurface::Queues, Some(Overlay::Queues(state))) => {
                if let Some(rows) = value
                    .get("merge")
                    .and_then(|v| v.get("queue"))
                    .and_then(serde_json::Value::as_array)
                {
                    state.merge_queue = rows.iter().map(queue_row).collect();
                }
                if let Some(reply) = value.get("pr_queue_reply") {
                    state.pr_queue_configured =
                        reply.get("configured").and_then(serde_json::Value::as_bool);
                    state.pr_queue = reply
                        .get("rows")
                        .and_then(serde_json::Value::as_array)
                        .map(|rows| rows.iter().map(pr_queue_row).collect())
                        .unwrap_or_default();
                }
                if let Some(rows) = value
                    .get("issues")
                    .and_then(|v| v.get("issues"))
                    .and_then(serde_json::Value::as_array)
                {
                    state.issues = rows
                        .iter()
                        .map(|r| Issue {
                            id: r
                                .get("number")
                                .and_then(|v| v.as_str())
                                .map(str::to_owned)
                                .unwrap_or_else(|| json_text(r, "id")),
                            title: json_text(r, "title"),
                            status: json_text(r, "status"),
                            assignee: r
                                .get("assignee")
                                .and_then(|v| v.as_str())
                                .map(str::to_owned)
                                .or_else(|| {
                                    r.get("assignees")
                                        .and_then(serde_json::Value::as_array)
                                        .and_then(|a| a.first())
                                        .and_then(serde_json::Value::as_str)
                                        .map(str::to_owned)
                                }),
                        })
                        .collect();
                }
                let mut errors = ["merge_error", "issues_error", "pr_queue_reply_error"]
                    .into_iter()
                    .filter_map(|key| value.get(key).and_then(|v| v.as_str()))
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                if let Some(gaps) = value
                    .get("issues")
                    .and_then(|v| v.get("incomplete"))
                    .and_then(serde_json::Value::as_array)
                {
                    errors.extend(gaps.iter().filter_map(|gap| {
                        let account = gap.get("account")?.as_str()?;
                        let reason = gap.get("reason")?.as_str()?;
                        Some(format!("{account}: {reason}"))
                    }));
                }
                if !errors.is_empty() {
                    state.unavailable = Some(errors.join(" · "));
                } else {
                    state.unavailable = None;
                }
            }
            _ => return,
        }
        if surface == ReviewSurface::PullRequest {
            let target = match &self.surfaces.overlay {
                Some(Overlay::PullRequest(state)) => Some(state.worktree.clone()),
                _ => None,
            };
            if let Some(target) = target {
                self.on_review_topic(&target);
            }
        }
        self.input_chrome();
    }
}

fn json_text(v: &serde_json::Value, key: &str) -> String {
    v.get(key).and_then(|x| x.as_str()).unwrap_or("").to_owned()
}

fn pull_request(row: &serde_json::Value) -> PullRequest {
    let text = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| row.get(*key).and_then(serde_json::Value::as_str))
            .unwrap_or("")
            .to_owned()
    };
    let reviewers = row
        .get("reviewers")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .map(|r| crate::surfaces::pr::Reviewer {
            name: r
                .get("name")
                .or_else(|| r.get("login"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("reviewer")
                .to_owned(),
            state: r
                .get("state")
                .or_else(|| r.get("decision"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown")
                .to_owned(),
        })
        .collect();
    let comments = row
        .get("comments")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .map(|c| crate::surfaces::pr::Comment {
            author: c
                .get("author")
                .or_else(|| c.get("login"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown")
                .to_owned(),
            body: c
                .get("body")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned(),
            created_at: c
                .get("created_at")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned(),
        })
        .collect();
    let threads = row
        .get("threads")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .map(|t| crate::net::review::ReviewThread {
            id: json_text(t, "id"),
            path: json_text(t, "path"),
            line: t.get("line").and_then(serde_json::Value::as_u64),
            resolved: t
                .get("resolved")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            comments: t
                .get("comments")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .map(|c| crate::net::review::ReviewComment {
                    id: json_text(c, "id"),
                    author: c
                        .get("author")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown")
                        .to_owned(),
                    body: json_text(c, "body"),
                    created_at: json_text(c, "created_at"),
                })
                .collect(),
        })
        .collect();
    PullRequest {
        number: row
            .get("number")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default(),
        title: {
            let title = text(&["title"]);
            if title.is_empty() {
                "Pull request".into()
            } else {
                title
            }
        },
        state: {
            let state = text(&["state"]);
            if state.is_empty() {
                "unknown".into()
            } else {
                state
            }
        },
        head: text(&["head", "branch"]),
        base: {
            let base = text(&["base", "base_branch"]);
            if base.is_empty() {
                "unavailable".into()
            } else {
                base
            }
        },
        url: text(&["url"]),
        draft: row
            .get("is_draft")
            .or_else(|| row.get("draft"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        mergeability: row
            .get("mergeability")
            .or_else(|| row.get("mergeable_state"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        labels: row
            .get("labels")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|v| {
                v.as_str()
                    .or_else(|| v.get("name").and_then(serde_json::Value::as_str))
                    .map(str::to_owned)
            })
            .collect(),
        description: text(&["description", "body"]),
        reviewers,
        comments,
        threads,
    }
}

fn missing_pr_fields(row: &serde_json::Value) -> Vec<&'static str> {
    [
        (&["base", "base_branch"][..], "base branch"),
        (&["mergeability", "mergeable_state"][..], "mergeability"),
        (&["labels"][..], "labels"),
        (&["description", "body"][..], "description"),
        (&["reviewers"][..], "reviewer decisions"),
        (&["comments"][..], "comments"),
    ]
    .into_iter()
    .filter_map(|(keys, label)| (!keys.iter().any(|key| row.get(*key).is_some())).then_some(label))
    .collect()
}

fn queue_row(v: &serde_json::Value) -> QueueRow {
    QueueRow {
        id: json_text(v, "id"),
        title: v
            .get("title")
            .or_else(|| v.get("branch"))
            .or_else(|| v.get("worktree"))
            .and_then(|x| x.as_str())
            .unwrap_or("Queue item")
            .to_owned(),
        state: v
            .get("state")
            .or_else(|| v.get("status"))
            .and_then(|x| x.as_str())
            .unwrap_or("unknown")
            .to_owned(),
        detail: v
            .get("error_detail")
            .and_then(|x| x.as_str())
            .map(str::to_owned),
        can_add: false,
        can_retry: false,
        can_land: false,
    }
}
fn pr_queue_row(v: &serde_json::Value) -> QueueRow {
    QueueRow {
        id: v
            .get("key")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_owned(),
        title: v
            .get("title")
            .and_then(|x| x.as_str())
            .unwrap_or("Pull request")
            .to_owned(),
        state: v
            .get("state")
            .and_then(|x| x.as_str())
            .unwrap_or("unknown")
            .to_owned(),
        detail: v
            .get("waiting_reason")
            .and_then(|x| x.as_str())
            .map(str::to_owned)
            .or_else(|| {
                v.get("author")
                    .and_then(|x| x.as_str())
                    .map(|a| format!("by {a}"))
            }),
        ..QueueRow::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_queue_rows_are_read_only_and_keep_the_daemon_status() {
        let row = queue_row(
            &serde_json::json!({"branch":"topic","status":"held","error_detail":"checks pending"}),
        );
        assert_eq!(row.title, "topic");
        assert_eq!(row.state, "held");
        assert_eq!(row.detail.as_deref(), Some("checks pending"));
        assert_eq!(
            crate::surfaces::queues::queue_action(&row, crate::surfaces::queues::QueueAction::Land),
            crate::surfaces::queues::QueueAction::Disabled
        );
    }

    #[test]
    fn existing_pr_route_uses_richer_fields_when_the_response_contains_them() {
        let row = serde_json::json!({
            "number": 9,
            "title": "A change",
            "state": "OPEN",
            "branch": "feature",
            "base": "main",
            "url": "https://example.test/pr/9",
            "labels": [{"name":"ready"}],
            "description": "Body",
            "mergeability": "mergeable",
            "reviewers": [{"login":"reviewer", "decision":"APPROVED"}],
            "comments": [{"author":"reviewer", "body":"ship it", "created_at":"now"}]
        });
        let pr = pull_request(&row);
        assert_eq!(pr.head, "feature");
        assert_eq!(pr.base, "main");
        assert_eq!(pr.labels, vec!["ready".to_owned()]);
        assert_eq!(pr.reviewers[0].state, "APPROVED");
        assert_eq!(pr.comments[0].body, "ship it");
        assert!(missing_pr_fields(&row).is_empty());
    }

    #[test]
    fn current_pr_route_lists_each_detail_field_it_does_not_publish() {
        let row = serde_json::json!({"number": 9, "title": "A change", "branch": "feature"});
        assert_eq!(
            missing_pr_fields(&row),
            vec![
                "base branch",
                "mergeability",
                "labels",
                "description",
                "reviewer decisions",
                "comments"
            ]
        );
    }

    #[test]
    fn pr_threads_keep_file_resolution_and_nested_comment_data() {
        let pr = pull_request(
            &serde_json::json!({"number":3,"threads":[{"id":"t1","path":"src/main.rs","line":8,"resolved":true,"comments":[{"id":"c1","author":"sam","body":"**ok**","created_at":"today"}]}]}),
        );
        assert_eq!(pr.threads[0].path, "src/main.rs");
        assert!(pr.threads[0].resolved);
        assert_eq!(pr.threads[0].comments[0].body, "**ok**");
    }

    #[test]
    fn pr_queue_rows_use_the_published_key_and_waiting_reason() {
        let row = pr_queue_row(
            &serde_json::json!({"key":"prq-3","title":"PR #3","state":"blocked","waiting_reason":"checks pending"}),
        );
        assert_eq!(row.id, "prq-3");
        assert_eq!(row.title, "PR #3");
        assert_eq!(row.detail.as_deref(), Some("checks pending"));
    }
}
