//! `thegn issue tracker create|get|update|comment` and `issue tracker close` verbs.

use thegn_core::issue::{
    Issue, IssueDetail, IssueDraft, IssuePatch, IssuePriority, IssueRef, IssueStatus,
};
use thegn_core::{msg, outln};
use thegn_svc::issue::{IssueError, IssueRouter};

#[derive(clap::Subcommand, Clone)]
pub enum TrackerAction {
    /// Create a Linear issue through the configured tracker account.
    Create {
        #[arg(long)]
        title: Option<String>,
        /// The body of the `--title` issue. Without `--title` there is no
        /// issue to attach it to, so the flag is refused rather than dropped.
        #[arg(long, requires = "title")]
        body_file: Option<std::path::PathBuf>,
        #[arg(long)]
        children_file: Option<std::path::PathBuf>,
        #[arg(long)]
        parent: Option<String>,
        #[arg(long = "label")]
        labels: Vec<String>,
        #[arg(long, value_parser = ["urgent", "high", "medium", "low", "none"])]
        priority: Option<String>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        account: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show a tracker issue with its comments (exact account).
    Get {
        /// Tracker issue id as `issue list --json` prints it: `<provider>:<key>`.
        id: String,
        /// The configured `[[issues.issue_accounts]]` name that owns the issue.
        #[arg(long)]
        account: String,
        #[arg(long)]
        json: bool,
    },
    /// Patch a tracker issue (exact account).
    Update {
        id: String,
        #[arg(long)]
        account: String,
        #[arg(long, value_parser = ["backlog", "todo", "in_progress", "done", "cancelled"])]
        status: Option<String>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long, value_parser = ["urgent", "high", "medium", "low", "none"])]
        priority: Option<String>,
        /// Assign the issue to the authenticated user.
        #[arg(long)]
        assign_me: bool,
        /// Unassign the authenticated user.
        #[arg(long, conflicts_with = "assign_me")]
        unassign_me: bool,
        #[arg(long)]
        json: bool,
    },
    /// Add a comment to a tracker issue (exact account).
    Comment {
        id: String,
        #[arg(long)]
        account: String,
        body: String,
    },
    /// Close a tracker issue and optionally add a comment.
    Close {
        id: String,
        #[arg(long)]
        account: String,
        /// Comment text, or `@PATH` to read a UTF-8 file.
        #[arg(long)]
        comment: Option<String>,
    },
}

/// What one invocation asks of the router (built purely, before any I/O).
pub(crate) enum Op {
    Get(IssueRef),
    Update(IssueRef, IssuePatch),
    Comment(IssueRef, String),
}

/// What the router answered.
pub(crate) enum Outcome {
    Detail(IssueDetail),
    Updated(Issue),
    Commented(IssueRef),
}

/// `<provider>:<key>` + account -> a typed ref.
pub(crate) fn tracker_ref(id: &str, account: &str) -> std::result::Result<IssueRef, String> {
    let shown = id.chars().take(256).collect::<String>();
    if id.starts_with("plugin:") {
        return Err(format!(
            "plugin issue providers are served only by the running thegn UI: {shown}"
        ));
    }
    let Some((provider, _)) = id.split_once(':') else {
        return Err(format!(
            "an account-qualified issue id must be `<provider>:<key>`: {shown}"
        ));
    };
    IssueRef::new(provider, account, id).map_err(|error| format!("{error} for {shown}"))
}

/// Flags -> `IssuePatch`.
pub(crate) fn build_patch(
    status: Option<&str>,
    title: Option<String>,
    priority: Option<&str>,
    assign_me: bool,
    unassign_me: bool,
) -> std::result::Result<IssuePatch, String> {
    if assign_me && unassign_me {
        return Err("--assign-me and --unassign-me conflict".into());
    }
    if title
        .as_deref()
        .is_some_and(|value| value.trim().is_empty())
    {
        return Err("--title may not be empty".into());
    }
    let status = status
        .map(|value| match value {
            "backlog" => Ok(IssueStatus::Backlog),
            "todo" => Ok(IssueStatus::Todo),
            "in_progress" => Ok(IssueStatus::InProgress),
            "done" => Ok(IssueStatus::Done),
            "cancelled" => Ok(IssueStatus::Cancelled),
            _ => Err(format!("unknown issue status: {value}")),
        })
        .transpose()?;
    let priority = priority
        .map(|value| match value {
            "urgent" => Ok(IssuePriority::Urgent),
            "high" => Ok(IssuePriority::High),
            "medium" => Ok(IssuePriority::Medium),
            "low" => Ok(IssuePriority::Low),
            "none" => Ok(IssuePriority::None),
            _ => Err(format!("unknown issue priority: {value}")),
        })
        .transpose()?;
    let assignee_me = if assign_me {
        Some(true)
    } else if unassign_me {
        Some(false)
    } else {
        None
    };
    if status.is_none() && title.is_none() && priority.is_none() && assignee_me.is_none() {
        return Err(
            "nothing to update: pass --status, --title, --priority, --assign-me or --unassign-me"
                .into(),
        );
    }
    Ok(IssuePatch {
        status,
        title,
        assignee_me,
        priority,
    })
}

pub(crate) async fn execute(
    router: &IssueRouter,
    op: Op,
) -> std::result::Result<Outcome, IssueError> {
    match op {
        Op::Get(issue_ref) => router.get_issue_ref(&issue_ref).await.map(Outcome::Detail),
        Op::Update(issue_ref, patch) => router
            .update_issue_ref(&issue_ref, &patch)
            .await
            .map(Outcome::Updated),
        Op::Comment(issue_ref, body) => router
            .add_comment_ref(&issue_ref, &body)
            .await
            .map(|()| Outcome::Commented(issue_ref)),
    }
}

/// Render provider data only after making every supplied string terminal-safe.
pub(crate) fn render_text(outcome: &Outcome) -> Vec<String> {
    let safe = |value: &str| msg::terminal_safe(value).into_owned();
    match outcome {
        Outcome::Detail(detail) => {
            let issue = &detail.issue;
            let mut lines = vec![format!(
                "{} {} {}",
                issue.status.glyph(),
                safe(&issue.number),
                safe(&issue.title)
            )];
            lines.push(safe(&issue.url));
            lines.push(format!(
                "Status: {}  Priority: {}  Account: {}",
                issue.status.label(),
                issue.priority.label(),
                issue
                    .account
                    .as_deref()
                    .map(safe)
                    .unwrap_or_else(|| "-".into())
            ));
            if !issue.labels.is_empty() {
                lines.push(format!(
                    "Labels: {}",
                    issue
                        .labels
                        .iter()
                        .map(|label| safe(label))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            if let Some(body) = issue.body.as_deref().filter(|body| !body.is_empty()) {
                lines.push(String::new());
                lines.push(safe(body));
            }
            for comment in &detail.comments {
                lines.push(String::new());
                lines.push(format!(
                    "{} (unix ms {}):",
                    safe(&comment.author),
                    comment.created_at_ms
                ));
                lines.push(safe(&comment.body));
            }
            if !detail.comments_complete {
                lines.push("(comments incomplete: the provider returned a partial page)".into());
            }
            if !detail.labels_complete {
                lines.push("(labels incomplete: the provider returned a partial page)".into());
            }
            lines
        }
        Outcome::Updated(issue) => vec![format!(
            "Updated {} {} [{}]",
            safe(&issue.number),
            safe(&issue.title),
            issue.status.as_str()
        )],
        Outcome::Commented(issue_ref) => vec![format!(
            "Comment added to {} ({})",
            safe(&issue_ref.id),
            safe(&issue_ref.account)
        )],
    }
}

fn render_created(issue: &Issue) -> Vec<String> {
    let safe = |value: &str| msg::terminal_safe(value).into_owned();
    vec![format!(
        "Created {} {} ({})",
        safe(&issue.number),
        safe(&issue.title),
        safe(&issue.url)
    )]
}

/// Parse a `--children-file`. A child that names no priority reads as `none`,
/// so it takes `--priority`; [`IssueDraft`]'s own default is `low`, which would
/// read as an explicit choice.
fn parse_children(raw: &str) -> serde_json::Result<Vec<IssueDraft>> {
    let mut children: Vec<serde_json::Value> = serde_json::from_str(raw)?;
    for child in &mut children {
        if let Some(fields) = child.as_object_mut() {
            fields
                .entry("priority")
                .or_insert_with(|| IssuePriority::None.as_str().into());
        }
    }
    children.into_iter().map(serde_json::from_value).collect()
}

fn prepare_create_drafts(
    parent_draft: Option<&IssueDraft>,
    children: Vec<IssueDraft>,
    parent_id: Option<&str>,
    priority: IssuePriority,
    prepare: impl Fn(&IssueDraft) -> std::result::Result<IssueDraft, IssueError>,
) -> std::result::Result<(bool, Vec<IssueDraft>), IssueError> {
    let prepared_parent = match parent_draft {
        Some(draft) => Some(prepare(draft)?),
        None => None,
    };
    let has_parent = prepared_parent.is_some();
    let mut drafts = Vec::with_capacity(children.len() + if has_parent { 1 } else { 0 });
    if let Some(draft) = prepared_parent {
        drafts.push(draft);
    }
    for mut child in children {
        child.parent_id = parent_id.map(str::to_owned);
        child.priority = if child.priority == IssuePriority::None {
            priority
        } else {
            child.priority
        };
        drafts.push(prepare(&child)?);
    }
    Ok((has_parent, drafts))
}

pub fn run(
    cfg: &thegn_core::config::Config,
    action: TrackerAction,
    config_path: &std::path::Path,
) -> anyhow::Result<()> {
    if let TrackerAction::Create {
        title,
        body_file,
        children_file,
        parent,
        labels,
        priority,
        project,
        account,
        dry_run,
        json,
    } = action
    {
        let priority = priority
            .as_deref()
            .map(parse_priority)
            .unwrap_or(IssuePriority::None);
        let parent_draft = title.map(|title| {
            let body = body_file
                .as_deref()
                .map(|path| read_bounded_body(path, 64 * 1024))
                .transpose()
                .unwrap_or_else(|error| msg::die(&format!("issue tracker create failed: {error}")));
            IssueDraft {
                title,
                body,
                priority,
                project_id: project.clone(),
                parent_id: parent.clone(),
                labels: labels.clone(),
            }
        });
        let children: Vec<IssueDraft> = children_file
            .as_deref()
            .map(|path| {
                let raw = read_bounded_body(path, 1024 * 1024).unwrap_or_else(|error| {
                    msg::die(&format!("issue tracker children file: {error}"))
                });
                parse_children(&raw).unwrap_or_else(|error| {
                    msg::die(&format!("issue tracker children file: {error}"))
                })
            })
            .unwrap_or_default();
        if children.len() > 50 {
            msg::die("issue tracker create failed: --children-file supports at most 50 children");
        }
        if parent_draft.is_none() && children_file.is_none() {
            msg::die("issue tracker create requires --title or --children-file");
        }
        if children_file.is_some() && parent_draft.is_none() && parent.is_none() {
            msg::die("issue tracker create with --children-file requires --parent or --title");
        }
        if children_file.is_some() && children.is_empty() && parent_draft.is_none() {
            msg::die("issue tracker create --children-file must contain at least one child");
        }
        if labels.iter().any(|label| label.trim().is_empty()) {
            msg::die("issue tracker create label names may not be empty");
        }
        let (has_parent, drafts) = prepare_create_drafts(
            parent_draft.as_ref(),
            children,
            parent.as_deref(),
            priority,
            thegn_svc::issue::prepare_issue_draft,
        )
        .unwrap_or_else(|error| msg::die(&format!("issue tracker create failed: {error}")));
        if drafts.is_empty() {
            msg::die("issue tracker create has no issues to create");
        }
        let cwd = current_dir_optional();
        let scoped = crate::repo_issues::for_dir(cfg, cwd.as_deref());
        let (router, target) = thegn_svc::issue::IssueRouter::for_create(
            &scoped,
            cwd.as_deref(),
            "linear",
            account.as_deref(),
        )
        .unwrap_or_else(|error| msg::die(&format!("issue tracker create failed: {error}")));
        if dry_run {
            let payload = serde_json::json!({
                "provider": target.provider,
                "account": target.account,
                "drafts": drafts
            });
            super::emit_json(&payload)?;
            return Ok(());
        }
        let runtime = tokio::runtime::Runtime::new()?;
        let mut created = Vec::new();
        let mut parent_id = parent;
        for (index, mut draft) in drafts.into_iter().enumerate() {
            if index > 0 {
                draft.parent_id = parent_id.clone();
            }
            match runtime.block_on(router.create_issue_on(&target, &draft)) {
                Ok(issue) => {
                    if index == 0 && has_parent {
                        parent_id = Some(issue.id.clone());
                    }
                    created.push(issue);
                }
                Err(error) => {
                    for issue in &created {
                        for line in render_created(issue) {
                            outln!("{line}");
                        }
                    }
                    msg::die(&format!(
                        "issue tracker create failed after {} writes: {error}",
                        created.len()
                    ));
                }
            }
        }
        if json {
            super::emit_json(&created)
        } else {
            for issue in &created {
                for line in render_created(issue) {
                    outln!("{line}");
                }
            }
            Ok(())
        }
    } else {
        if let TrackerAction::Close {
            id,
            account,
            comment,
        } = action
        {
            let issue_ref = tracker_ref(&id, &account)
                .unwrap_or_else(|error| msg::die(&format!("issue tracker: {error}")));
            let comment = comment.map(|value| {
                if let Some(path) = value.strip_prefix('@') {
                    read_bounded_body(std::path::Path::new(path), 64 * 1024).unwrap_or_else(
                        |error| msg::die(&format!("issue tracker close comment: {error}")),
                    )
                } else {
                    value
                }
            });
            let cwd = current_dir_optional();
            let router = super::issue::tracker_router(cfg, cwd.as_deref());
            let runtime = tokio::runtime::Runtime::new()?;
            let patch = IssuePatch {
                status: Some(IssueStatus::Done),
                ..Default::default()
            };
            let closed = runtime.block_on(router.update_issue_ref(&issue_ref, &patch));
            let issue = match closed {
                Ok(issue) => issue,
                Err(error) => msg::die(&format!("issue tracker close failed: {error}")),
            };
            if let Some(comment) = comment.filter(|body| !body.trim().is_empty())
                && let Err(error) = runtime.block_on(router.add_comment_ref(&issue_ref, &comment))
            {
                outln!(
                    "Closed {} ({})",
                    msg::terminal_safe(&issue.number),
                    msg::terminal_safe(&issue.url)
                );
                msg::die(&format!(
                    "issue tracker close comment failed after closing: {error}"
                ));
            }
            outln!(
                "Closed {} ({})",
                msg::terminal_safe(&issue.number),
                msg::terminal_safe(&issue.url)
            );
            return Ok(());
        }
        let (op, verb, json) = match action {
            TrackerAction::Get { id, account, json } => (
                Op::Get(
                    tracker_ref(&id, &account)
                        .unwrap_or_else(|error| msg::die(&format!("issue tracker: {error}"))),
                ),
                "get",
                json,
            ),
            TrackerAction::Update {
                id,
                account,
                status,
                title,
                priority,
                assign_me,
                unassign_me,
                json,
            } => (
                Op::Update(
                    tracker_ref(&id, &account)
                        .unwrap_or_else(|error| msg::die(&format!("issue tracker: {error}"))),
                    build_patch(
                        status.as_deref(),
                        title,
                        priority.as_deref(),
                        assign_me,
                        unassign_me,
                    )
                    .unwrap_or_else(|error| msg::die(&format!("issue tracker: {error}"))),
                ),
                "update",
                json,
            ),
            TrackerAction::Comment { id, account, body } => {
                if body.trim().is_empty() {
                    msg::die("issue tracker: the comment body may not be empty");
                }
                (
                    Op::Comment(
                        tracker_ref(&id, &account)
                            .unwrap_or_else(|error| msg::die(&format!("issue tracker: {error}"))),
                        body,
                    ),
                    "comment",
                    false,
                )
            }
            TrackerAction::Close { .. } => unreachable!(),
            TrackerAction::Create { .. } => unreachable!(),
        };
        let cwd = current_dir_optional();
        let router = super::issue::tracker_router(cfg, cwd.as_deref());
        if !router.is_configured() {
            msg::die(&super::issue::no_tracker_message(
                &super::issue::skipped_plugin_issue_providers(
                    cfg,
                    config_path.parent().unwrap_or(std::path::Path::new("")),
                ),
            ));
        }
        let runtime = tokio::runtime::Runtime::new()?;
        match runtime.block_on(execute(&router, op)) {
            Ok(outcome) => match (&outcome, json) {
                (Outcome::Detail(detail), true) => super::emit_json(detail),
                (Outcome::Updated(issue), true) => super::emit_json(issue),
                _ => {
                    for line in render_text(&outcome) {
                        outln!("{line}");
                    }
                    Ok(())
                }
            },
            Err(error) => msg::die(&format!("issue tracker {verb} failed: {error}")),
        }
    }
}

fn read_bounded_body(path: &std::path::Path, limit: usize) -> std::io::Result<String> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    // Read bytes and judge the size before decoding: the cap can fall inside
    // a multi-byte character, and decoding the cut read would report an
    // oversized file as invalid UTF-8.
    let mut body = Vec::new();
    file.take(limit.saturating_add(1) as u64)
        .read_to_end(&mut body)?;
    if body.len() > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("issue body exceeds {limit} bytes"),
        ));
    }
    String::from_utf8(body).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "issue body is not valid UTF-8",
        )
    })
}

fn current_dir_optional() -> Option<std::path::PathBuf> {
    match std::env::current_dir() {
        Ok(path) => Some(path),
        Err(error) => {
            tracing::debug!(%error, "current directory unavailable for tracker routing");
            None
        }
    }
}

fn parse_priority(value: &str) -> IssuePriority {
    match value {
        "urgent" => IssuePriority::Urgent,
        "high" => IssuePriority::High,
        "medium" => IssuePriority::Medium,
        "low" => IssuePriority::Low,
        _ => IssuePriority::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use thegn_core::config::IssuesConfig;
    use thegn_core::issue::{ISSUE_REF_VERSION, IssueComment};
    use thegn_svc::issue::{IssueBackend, IssueCaps};

    type BackendResult<T> = std::result::Result<T, IssueError>;

    #[derive(clap::Parser)]
    struct Wrapper {
        #[command(subcommand)]
        action: TrackerAction,
    }

    #[test]
    fn body_file_reader_stops_at_the_configured_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("body.txt");
        std::fs::write(&path, "12345").unwrap();
        assert_eq!(
            read_bounded_body(&path, 4).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        std::fs::write(&path, "1234").unwrap();
        assert_eq!(read_bounded_body(&path, 4).unwrap(), "1234");
    }

    /// The size cap can land inside a multi-byte character. The cut read then
    /// failed UTF-8 decoding, so an oversized body was reported as "stream did
    /// not contain valid UTF-8" instead of as too large.
    #[test]
    fn an_oversized_body_cut_inside_a_character_reports_the_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("body.txt");
        // 3 + 3 bytes: a 4-byte cap reads 5, ending mid-character.
        std::fs::write(&path, "123\u{20ac}").unwrap();
        let error = read_bounded_body(&path, 4).unwrap_err();
        assert!(error.to_string().contains("exceeds 4 bytes"), "{error}");
        assert_eq!(read_bounded_body(&path, 6).unwrap(), "123\u{20ac}");
        // Bytes that are not UTF-8 at all still say so.
        std::fs::write(&path, [b'a', 0xff, b'b']).unwrap();
        let error = read_bounded_body(&path, 16).unwrap_err();
        assert!(error.to_string().contains("not valid UTF-8"), "{error}");
    }

    /// `--body-file` belongs to the `--title` issue. In a children-only batch
    /// it was parsed and then silently dropped, so the body never reached the
    /// tracker.
    #[test]
    fn body_file_without_a_title_is_refused() {
        let error = Wrapper::try_parse_from([
            "issue",
            "create",
            "--children-file",
            "children.json",
            "--parent",
            "linear:THE-1",
            "--body-file",
            "body.md",
        ])
        .err()
        .expect("--body-file without --title must be refused");
        assert!(error.to_string().contains("--title"), "{error}");
        assert!(
            Wrapper::try_parse_from([
                "issue",
                "create",
                "--title",
                "Parent",
                "--body-file",
                "body.md",
                "--children-file",
                "children.json",
            ])
            .is_ok()
        );
    }

    #[test]
    fn parser_accepts_children_batches_and_close_comments() {
        let batch = Wrapper::try_parse_from([
            "issue",
            "create",
            "--children-file",
            "children.json",
            "--parent",
            "linear:THE-1",
        ])
        .unwrap();
        assert!(matches!(
            batch.action,
            TrackerAction::Create {
                children_file: Some(_),
                ..
            }
        ));
        let close = Wrapper::try_parse_from([
            "issue",
            "close",
            "linear:THE-1",
            "--account",
            "work",
            "--comment",
            "@close.md",
        ])
        .unwrap();
        assert!(matches!(
            close.action,
            TrackerAction::Close {
                comment: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn create_batch_prepares_the_parent_once_and_keeps_child_order() {
        let parent = IssueDraft {
            title: "Parent".into(),
            priority: IssuePriority::High,
            labels: vec!["bug".into()],
            ..Default::default()
        };
        // The children file: A names no priority and inherits, B keeps its own.
        let children =
            parse_children(r#"[{"title":"Child A"},{"title":"Child B","priority":"low"}]"#)
                .unwrap();
        let calls = std::cell::RefCell::new(Vec::new());
        let (has_parent, drafts) = prepare_create_drafts(
            Some(&parent),
            children,
            Some("linear:THE-1"),
            IssuePriority::Urgent,
            |draft| {
                calls.borrow_mut().push(draft.title.clone());
                Ok(draft.clone())
            },
        )
        .unwrap();
        assert!(has_parent);
        assert_eq!(
            calls.into_inner(),
            vec![
                "Parent".to_owned(),
                "Child A".to_owned(),
                "Child B".to_owned()
            ]
        );
        assert_eq!(drafts.len(), 3);
        assert_eq!(drafts[0].title, "Parent");
        assert_eq!(drafts[1].parent_id.as_deref(), Some("linear:THE-1"));
        assert_eq!(drafts[1].priority, IssuePriority::Urgent);
        assert_eq!(drafts[2].priority, IssuePriority::Low);
    }

    #[test]
    fn invalid_parent_is_rejected_before_any_child_is_prepared() {
        let calls = std::cell::Cell::new(0);
        let result = prepare_create_drafts(
            Some(&IssueDraft {
                title: "  ".into(),
                ..Default::default()
            }),
            vec![IssueDraft {
                title: "Child".into(),
                ..Default::default()
            }],
            None,
            IssuePriority::None,
            |draft| {
                calls.set(calls.get() + 1);
                thegn_svc::issue::prepare_issue_draft(draft)
            },
        );
        assert!(result.is_err());
        assert_eq!(calls.get(), 1);
    }

    struct RecordingBackend {
        account: &'static str,
        calls: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
    }

    impl IssueBackend for RecordingBackend {
        fn provider_id(&self) -> &str {
            "plugin:demo"
        }

        fn caps(&self) -> IssueCaps {
            IssueCaps {
                patch_status: true,
                patch_assignee_me: true,
                ..Default::default()
            }
        }

        fn list_issues<'a>(
            &'a self,
            _filter: &'a thegn_core::issue::IssueFilter,
        ) -> futures::future::BoxFuture<'a, BackendResult<Vec<Issue>>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn get_issue<'a>(
            &'a self,
            _id: &'a str,
        ) -> futures::future::BoxFuture<'a, BackendResult<IssueDetail>> {
            Box::pin(async { Err(IssueError::Api("unused".into())) })
        }

        fn create_issue<'a>(
            &'a self,
            _draft: &'a thegn_core::issue::IssueDraft,
        ) -> futures::future::BoxFuture<'a, BackendResult<Issue>> {
            Box::pin(async { Err(IssueError::Api("unused".into())) })
        }

        fn update_issue<'a>(
            &'a self,
            id: &'a str,
            _patch: &'a IssuePatch,
        ) -> futures::future::BoxFuture<'a, BackendResult<Issue>> {
            let account = self.account;
            let calls = self.calls.clone();
            Box::pin(async move {
                calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(account);
                Ok(Issue {
                    id: id.to_owned(),
                    provider: "plugin:demo".into(),
                    number: "1".into(),
                    ..Default::default()
                })
            })
        }

        fn search<'a>(
            &'a self,
            _query: &'a str,
            _limit: usize,
        ) -> futures::future::BoxFuture<'a, BackendResult<Vec<Issue>>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn add_comment<'a>(
            &'a self,
            _id: &'a str,
            _body: &'a str,
        ) -> futures::future::BoxFuture<'a, BackendResult<()>> {
            let account = self.account;
            let calls = self.calls.clone();
            Box::pin(async move {
                calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(account);
                Ok(())
            })
        }
    }

    fn recording_router(
        accounts: &[&'static str],
        calls: &std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
    ) -> IssueRouter {
        let mut router = IssueRouter::from_config(&IssuesConfig::default());
        for account in accounts {
            router
                .push_backend(
                    (*account).into(),
                    Box::new(RecordingBackend {
                        account,
                        calls: calls.clone(),
                    }),
                )
                .unwrap();
        }
        router
    }

    fn run_op(router: &IssueRouter, op: Op) -> BackendResult<Outcome> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(execute(router, op))
    }

    fn issue_ref(account: &str) -> IssueRef {
        IssueRef::new("plugin:demo", account, "plugin:demo:1").unwrap()
    }

    #[test]
    fn tracker_ref_splits_the_provider_from_the_id_and_binds_the_account() {
        let reference = tracker_ref("linear:THE-76", "work").unwrap();
        assert_eq!(reference.provider, "linear");
        assert_eq!(reference.account, "work");
        assert_eq!(reference.id, "linear:THE-76");
        assert_eq!(reference.v, ISSUE_REF_VERSION);
    }

    #[test]
    fn tracker_ref_refuses_an_unqualified_id() {
        assert!(
            tracker_ref("THE-76", "work")
                .unwrap_err()
                .contains("<provider>:<key>")
        );
    }

    #[test]
    fn tracker_ref_refuses_a_plugin_provider_id() {
        assert!(
            tracker_ref("plugin:demo:1", "home")
                .unwrap_err()
                .contains("only by the running thegn UI")
        );
        let long_id = format!("linear:{}", "x".repeat(600));
        let error = tracker_ref(&long_id, "work").unwrap_err();
        assert!(error.contains("invalid issue ref id for linear:"));
        assert!(error.matches('x').count() <= 256);
        assert!(error.len() < 400);
    }

    #[test]
    fn build_patch_maps_every_flag() {
        let patch = build_patch(
            Some("in_progress"),
            Some("New".into()),
            Some("urgent"),
            true,
            false,
        )
        .unwrap();
        assert_eq!(patch.status, Some(IssueStatus::InProgress));
        assert_eq!(patch.title.as_deref(), Some("New"));
        assert_eq!(patch.priority, Some(IssuePriority::Urgent));
        assert_eq!(patch.assignee_me, Some(true));
        let patch = build_patch(None, None, None, false, true).unwrap();
        assert_eq!(patch.assignee_me, Some(false));
    }

    #[test]
    fn build_patch_refuses_an_empty_patch_and_conflicting_assignee_flags() {
        assert!(
            build_patch(None, None, None, false, false)
                .unwrap_err()
                .contains("nothing to update")
        );
        assert!(
            build_patch(None, None, None, true, true)
                .unwrap_err()
                .contains("conflict")
        );
        assert!(
            build_patch(None, Some("  ".into()), None, false, false)
                .unwrap_err()
                .contains("may not be empty")
        );
        assert!(build_patch(Some("wip"), None, None, false, false).is_err());
    }

    #[test]
    fn tracker_verbs_parse_and_require_an_account() {
        let parsed =
            Wrapper::try_parse_from(["w", "get", "linear:THE-1", "--account", "work"]).unwrap();
        assert!(matches!(parsed.action, TrackerAction::Get { .. }));
        assert!(Wrapper::try_parse_from(["w", "get", "linear:THE-1"]).is_err());
        assert!(
            Wrapper::try_parse_from([
                "w",
                "update",
                "linear:THE-1",
                "--account",
                "work",
                "--assign-me",
                "--unassign-me"
            ])
            .is_err()
        );
        assert!(
            Wrapper::try_parse_from([
                "w",
                "update",
                "linear:THE-1",
                "--account",
                "work",
                "--status",
                "wip"
            ])
            .is_err()
        );
        assert!(
            Wrapper::try_parse_from(["w", "comment", "linear:THE-1", "--account", "work", "hi"])
                .is_ok()
        );
    }

    #[test]
    fn tracker_create_parses_parent_labels_and_dry_run() {
        let parsed = Wrapper::try_parse_from([
            "w",
            "create",
            "--title",
            "Follow up",
            "--body-file",
            "body.md",
            "--parent",
            "linear:THE-1",
            "--label",
            "bug",
            "--label",
            "urgent-work",
            "--priority",
            "high",
            "--project",
            "project-id",
            "--account",
            "work",
            "--dry-run",
        ])
        .unwrap();
        assert!(matches!(
            parsed.action,
            TrackerAction::Create {
                labels,
                dry_run: true,
                ..
            } if labels == vec!["bug".to_string(), "urgent-work".to_string()]
        ));
    }

    #[test]
    fn get_with_an_unknown_account_is_refused_before_any_backend_call() {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let router = recording_router(&["work"], &calls);
        let result = run_op(&router, Op::Get(issue_ref("other")));
        assert!(matches!(result, Err(IssueError::UnknownAccount { .. })));
        assert!(
            calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
    }

    #[test]
    fn unknown_account_is_refused_for_update_and_comment_too() {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let router = recording_router(&["work"], &calls);
        let patch = IssuePatch {
            status: Some(IssueStatus::Done),
            ..Default::default()
        };
        assert!(matches!(
            run_op(&router, Op::Update(issue_ref("other"), patch)),
            Err(IssueError::UnknownAccount { .. })
        ));
        assert!(matches!(
            run_op(&router, Op::Comment(issue_ref("other"), "hi".into())),
            Err(IssueError::UnknownAccount { .. })
        ));
        assert!(
            calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
    }

    #[test]
    fn comment_reaches_only_the_named_account() {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let router = recording_router(&["work", "home"], &calls);
        let result = run_op(&router, Op::Comment(issue_ref("home"), "hello".into())).unwrap();
        assert!(matches!(result, Outcome::Commented(reference) if reference.account == "home"));
        assert_eq!(
            calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_slice(),
            &["home"]
        );
    }

    #[test]
    fn render_text_sanitises_provider_text_and_flags_incomplete_comments() {
        let detail = IssueDetail {
            issue: Issue {
                id: "linear:THE-1".into(),
                number: "THE-1".into(),
                provider: "linear".into(),
                title: "\x1b[2Jhi".into(),
                body: Some("issue body".into()),
                status: IssueStatus::Todo,
                priority: IssuePriority::High,
                labels: vec!["bug".into()],
                url: "https://example.test/issue".into(),
                account: Some("work".into()),
                ..Default::default()
            },
            comments: vec![IssueComment {
                author: "author".into(),
                body: "comment\u{202e}".into(),
                created_at_ms: 7,
            }],
            comments_complete: false,
            labels_complete: true,
        };
        let lines = render_text(&Outcome::Detail(detail));
        assert!(
            lines
                .iter()
                .all(|line| !line.contains('\x1b') && !line.contains('\u{202e}'))
        );
        assert!(lines[0].starts_with(&format!("{} THE-1", IssueStatus::Todo.glyph())));
        assert!(
            lines
                .last()
                .is_some_and(|line| line.contains("comments incomplete"))
        );
        assert_eq!(
            render_text(&Outcome::Commented(issue_ref("home"))),
            vec!["Comment added to plugin:demo:1 (home)".to_owned()]
        );
    }

    #[test]
    fn render_text_flags_incomplete_labels() {
        let detail = IssueDetail {
            issue: Issue {
                id: "linear:THE-2".into(),
                number: "THE-2".into(),
                provider: "linear".into(),
                title: "t".into(),
                ..Default::default()
            },
            labels_complete: false,
            ..Default::default()
        };
        let lines = render_text(&Outcome::Detail(detail.clone()));
        assert!(
            lines
                .last()
                .is_some_and(|line| line.contains("labels incomplete"))
        );

        let complete = IssueDetail {
            labels_complete: true,
            ..detail
        };
        let lines = render_text(&Outcome::Detail(complete));
        assert!(lines.iter().all(|line| !line.contains("labels incomplete")));
    }
}
