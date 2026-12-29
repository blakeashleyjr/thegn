//! Tracker (Issues/Mine) section glue: the issue↔worktree link toggle,
//! branch-from-issue, start-from-issue (`s`), the Issues action keys
//! (`o/r/a/D`), and the `pending_issue_starts` resolution that runs when a
//! branched or started worktree finishes creating. Extracted from the
//! ratchet-pinned `run.rs`.
//!
//! Threading contract: provider calls and worktree creation run on
//! `spawn_blocking`; DB mutations use `db_task`. Functions here execute ON the
//! loop and only clone what the off-thread work needs.

use std::path::Path;
use std::path::PathBuf;

use termwiz::terminal::TerminalWaker;
use thegn_core::store::{NotificationStore, WorkspaceStore, WorktreeAuxStore};
use tokio::sync::mpsc as tokio_mpsc;

use crate::chrome::FrameModel;
use crate::hydrate::active_tab_path;

pub(crate) fn panel_issue_router(
    app_cfg: &thegn_core::config::Config,
    repo_root: &Path,
    cwd: &Path,
) -> thegn_svc::issue::IssueRouter {
    let issues_cfg = app_cfg.repo_issues(Some(repo_root));
    let mut router = thegn_svc::issue::IssueRouter::from_config_at(&issues_cfg, Some(cwd));
    crate::plugin_providers::extend_issue_router(&mut router, &issues_cfg);
    router
}

async fn self_assign_issue(
    router: &thegn_svc::issue::IssueRouter,
    issue: &thegn_core::issue::Issue,
) -> Result<thegn_core::issue::Issue, thegn_svc::issue::IssueError> {
    // The caller already showed "Assigning…": an unconfigured tracker must
    // come back as an error toast, never as a silent no-op.
    if !router.is_configured() {
        return Err(thegn_svc::issue::IssueError::Policy(
            "no issue tracker is configured",
        ));
    }
    let patch = thegn_core::issue::IssuePatch {
        assignee_me: Some(true),
        ..Default::default()
    };
    if let Some(issue_ref) = thegn_core::issue::IssueRef::of(issue) {
        router.update_issue_ref(&issue_ref, &patch).await
    } else if issue.account.is_none() {
        router.update_issue(&issue.id, &patch).await
    } else {
        Err(thegn_svc::issue::IssueError::Policy(
            "issue row has an invalid account reference",
        ))
    }
}

fn self_assign_worker(
    router: &thegn_svc::issue::IssueRouter,
    issue: &thegn_core::issue::Issue,
    refresh_tx: &tokio_mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    waker: &TerminalWaker,
) -> bool {
    match thegn_svc::issue::block_on_tracker(self_assign_issue(router, issue)) {
        Ok(Ok(_)) => true,
        Ok(Err(error)) | Err(error) => {
            crate::hydrate_tracker::send_tracker_toast(
                refresh_tx,
                waker,
                format!("Issue assignment failed: {error}"),
                thegn_core::notification::Priority::Alert,
            );
            false
        }
    }
}

/// The loop locals the tracker keys need, borrowed for one keypress.
pub(crate) struct TrackerCtx<'a> {
    pub model: &'a mut FrameModel,
    pub panel_ui: &'a mut crate::panel::PanelUi,
    pub session: &'a crate::session::Session,
    /// The keymap's (workspace-resolved) config — worktree-create presets and
    /// agent dispatch read this, matching the wizard paths.
    pub cfg: &'a thegn_core::config::Config,
    /// The live reloadable config — issue-router calls read this.
    pub live_cfg: &'a thegn_core::config::Config,
    pub waker: &'a TerminalWaker,
    pub refresh_tx: &'a tokio_mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    // Worktree-creation plumbing (branch-from-issue / agent dispatch).
    pub create_gen: &'a mut u64,
    pub create_tx: &'a tokio_mpsc::UnboundedSender<crate::wizard::CreateEvent>,
    #[allow(dead_code)]
    pub inflight: &'a mut crate::handlers::creating::InFlight,
    pub wizard_ui: &'a mut Option<crate::wizard::NewWorktreeWizard>,
    pub pending_issue_starts: &'a mut std::collections::HashMap<u64, PendingIssueStart>,
    pub host_input: &'a mut Option<(crate::menu::InputOverlay, crate::run::HostInputKind)>,
    pub active_menu: &'a mut Option<crate::menu::MenuOverlay>,
}

/// The issue fields a started worktree's agent is seeded with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IssueAgentContext {
    pub number: String,
    pub title: String,
    pub body: String,
    pub url: String,
}

/// A worktree creation waiting to be linked to an issue when its
/// `CreateEvent::Done` lands. Both `b` (branch) and `s` (start) set it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingIssueStart {
    pub issue_id: String,
    /// The account-scoped identity recorded by `s`; `None` keeps `b`'s
    /// legacy unscoped link.
    pub issue_ref: Option<thegn_core::issue::IssueRef>,
    /// Seed for the agent `s` launched (`[issues.start] auto_launch_agent`);
    /// `None` for `b` and for a start without an agent.
    pub agent: Option<IssueAgentContext>,
}

impl PendingIssueStart {
    /// The `b` (branch-from-issue) entry: link only, no agent seeding.
    pub(crate) fn link_only(issue_id: String) -> Self {
        Self {
            issue_id,
            issue_ref: None,
            agent: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KaneoPanelAction {
    Create { account: String, project: String },
    Comment(thegn_core::issue::IssueRef),
    Label(thegn_core::issue::IssueRef),
    Move(thegn_core::issue::IssueRef),
}

fn kaneo_issue_ref(issue: &thegn_core::issue::Issue) -> Option<thegn_core::issue::IssueRef> {
    (issue.provider == "kaneo")
        .then(|| thegn_core::issue::IssueRef::of(issue))
        .flatten()
}

pub(crate) fn kaneo_create_scope(
    issue: Option<&thegn_core::issue::Issue>,
    project_filter: Option<&(String, String)>,
) -> Result<(String, String), thegn_svc::issue::IssueError> {
    if let Some((account, project)) = project_filter {
        if let Some(issue) = issue
            && (issue.provider != "kaneo"
                || issue.account.as_deref() != Some(account.as_str())
                || !issue.project_ids.iter().any(|id| id == project))
        {
            return Err(thegn_svc::issue::IssueError::Policy(
                "selected project does not match the Kaneo task",
            ));
        }
        return Ok((account.clone(), project.clone()));
    }
    let issue = issue.ok_or(thegn_svc::issue::IssueError::Policy(
        "Kaneo create requires a selected project/board",
    ))?;
    let issue_ref = kaneo_issue_ref(issue).ok_or(thegn_svc::issue::IssueError::Policy(
        "Kaneo create requires a selected Kaneo task with an account",
    ))?;
    let project = issue
        .project_ids
        .first()
        .ok_or(thegn_svc::issue::IssueError::Policy(
            "selected Kaneo task has no project",
        ))?;
    Ok((issue_ref.account, project.clone()))
}

fn start_kaneo_action(action: KaneoPanelAction, ctx: &mut TrackerCtx<'_>) {
    let title = match &action {
        KaneoPanelAction::Create { .. } => "Kaneo create — title",
        KaneoPanelAction::Comment(_) => "Kaneo comment",
        KaneoPanelAction::Label(_) => "Kaneo label (prefix - to remove)",
        KaneoPanelAction::Move(_) => "Kaneo move — project [status]",
    };
    *ctx.host_input = Some((
        crate::menu::InputOverlay::new(title, ""),
        crate::run::HostInputKind::KaneoTaskAction(action),
    ));
}

/// Execute a selected-row Kaneo action once on a blocking worker.
pub(crate) fn submit_kaneo_action(
    action: KaneoPanelAction,
    text: String,
    cfg: thegn_core::config::Config,
    cwd: PathBuf,
    refresh_tx: tokio_mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    waker: TerminalWaker,
) {
    tokio::task::spawn_blocking(move || {
        use thegn_core::issue::{IssueDraft, IssuePriority};
        let root = thegn_core::repo::main_worktree(&cwd).unwrap_or_else(|| cwd.clone());
        let router = panel_issue_router(&cfg, &root, &cwd);
        let result = thegn_svc::issue::block_on_tracker(async {
            match action {
                KaneoPanelAction::Create { account, project } => {
                    if text.trim().is_empty() {
                        return Err(thegn_svc::issue::IssueError::Parse(
                            "title is required".into(),
                        ));
                    }
                    router
                        .create_issue_on(
                            &thegn_svc::issue::CreateTarget {
                                provider: "kaneo".into(),
                                account: Some(account),
                            },
                            &IssueDraft {
                                title: text.trim().into(),
                                project_id: Some(project),
                                priority: IssuePriority::None,
                                ..Default::default()
                            },
                        )
                        .await
                        .map(Some)
                }
                KaneoPanelAction::Comment(issue_ref) => {
                    if text.trim().is_empty() {
                        return Err(thegn_svc::issue::IssueError::Parse(
                            "comment is empty".into(),
                        ));
                    }
                    router
                        .add_comment_ref(&issue_ref, text.trim())
                        .await
                        .map(|_| None)
                }
                KaneoPanelAction::Label(issue_ref) => {
                    let (detach, label) = parse_kaneo_label_input(&text)
                        .map_err(|error| thegn_svc::issue::IssueError::Parse(error.into()))?;
                    if detach {
                        router
                            .detach_label_ref(&issue_ref, &label)
                            .await
                            .map(|_| None)
                    } else {
                        router
                            .attach_label_ref(&issue_ref, &label)
                            .await
                            .map(|_| None)
                    }
                }
                KaneoPanelAction::Move(issue_ref) => {
                    let mut fields = text.split_whitespace();
                    let project = fields.next().ok_or_else(|| {
                        thegn_svc::issue::IssueError::Parse(
                            "destination project is required".into(),
                        )
                    })?;
                    let status = fields.next();
                    if fields.next().is_some() {
                        return Err(thegn_svc::issue::IssueError::Parse(
                            "enter project and optional status".into(),
                        ));
                    }
                    router
                        .kaneo_for_account(&issue_ref.account)?
                        .move_task(&issue_ref.id, project, status)
                        .await
                        .map(|_| None)
                }
            }
        });
        match result {
            Ok(Ok(created)) => {
                crate::hydrate_tracker::send_tracker_toast(
                    &refresh_tx,
                    &waker,
                    created.map_or_else(
                        || "Kaneo task action completed".into(),
                        |i| format!("Created Kaneo task {}", i.number),
                    ),
                    thegn_core::notification::Priority::Info,
                );
                let _ = crate::hydrate_tracker::request_issue_refresh(
                    cwd,
                    cfg,
                    Some(waker.clone()),
                    Some(crate::hydrate_tracker::RefreshReportTarget {
                        tx: refresh_tx,
                        waker,
                    }),
                );
            }
            Ok(Err(error)) | Err(error) => crate::hydrate_tracker::send_tracker_toast(
                &refresh_tx,
                &waker,
                format!("Kaneo task action failed: {error}"),
                thegn_core::notification::Priority::Alert,
            ),
        }
    });
}

fn parse_kaneo_label_input(text: &str) -> Result<(bool, String), &'static str> {
    let label = text.trim();
    if label.is_empty() {
        return Err("label is empty");
    }
    if let Some(label) = label.strip_prefix('-') {
        let label = label.trim();
        if label.is_empty() {
            return Err("label is empty");
        }
        Ok((true, label.to_string()))
    } else {
        Ok((false, label.to_string()))
    }
}

fn active_repo_root(session: &crate::session::Session) -> Option<PathBuf> {
    session.repo_root().map(Path::to_path_buf).or_else(|| {
        session
            .worktrees
            .iter()
            .find(|group| {
                group.kind == crate::session::GroupKind::Home && !group.path.is_empty()
            })
            .map(|group| PathBuf::from(&group.path))
    })
}

pub(crate) fn resolve_issue_branch_root(candidate: &Path) -> Result<PathBuf, String> {
    thegn_core::repo::main_worktree(candidate)
        .ok_or_else(|| "branch-from-issue: repository root could not be resolved".to_string())
}

fn resolve_issue_start_root(candidate: &Path) -> Result<PathBuf, String> {
    thegn_core::repo::main_worktree(candidate)
        .ok_or_else(|| "start-from-issue: repository root could not be resolved".to_string())
}

fn send_dispatch_failure_alert(
    refresh_tx: &tokio_mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    message: String,
) {
    if let Err(error) = refresh_tx.send(crate::hydrate::RefreshKind::Toast {
        message: crate::hydrate_tracker::prepare_tracker_toast_message(&message),
        priority: thegn_core::notification::Priority::Alert,
    }) {
        tracing::debug!(%error, "failed to send tracker toast");
    }
}

pub(crate) fn next_issue_project_filter(
    current: Option<&(String, String)>,
    issues: &[thegn_core::issue::Issue],
) -> Option<Option<(String, String)>> {
    let mut projects = Vec::new();
    for issue in issues {
        if issue.provider != "kaneo" || issue.account.is_none() {
            continue;
        }
        for project in &issue.project_ids {
            let board = (issue.account.clone().unwrap(), project.clone());
            if !projects.contains(&board) {
                projects.push(board);
            }
        }
    }
    if projects.is_empty() {
        return current.map(|_| None);
    }
    let next = current
        .and_then(|c| projects.iter().position(|p| p == c))
        .map_or(0, |i| (i + 1) % (projects.len() + 1));
    Some((next < projects.len()).then(|| projects[next].clone()))
}

fn cycle_issue_project(ctx: &mut TrackerCtx<'_>) {
    match next_issue_project_filter(
        ctx.panel_ui.issues_project_filter.as_ref(),
        &ctx.model.panel.tracker_issues,
    ) {
        Some(next) => {
            ctx.panel_ui.issues_project_filter = next.clone();
            ctx.panel_ui.cursor = 0;
            ctx.model.status = next.map_or_else(
                || "Issues: all projects".into(),
                |(account, project)| format!("Issues: project/board {account}/{project}"),
            );
        }
        None => ctx.model.status = "Issues: no project boards in the loaded rows".into(),
    }
}

/// The issue under the Issues-section cursor, selected from the same
/// sorted+filtered view the panel renders. Returned owned so the (immutable)
/// borrow of `ctx` is released before the caller mutates `ctx.model`.
/// While a detail page is open the keys act on that issue, not on whatever
/// row the hidden list cursor has drifted to.
fn cursor_issue(ctx: &TrackerCtx) -> Option<thegn_core::issue::Issue> {
    if let Some(id) = ctx.panel_ui.issues_detail.as_deref() {
        return detail_cursor_issue(
            &ctx.model.panel.tracker_issues,
            id,
            ctx.panel_ui.issues_detail_account.as_deref(),
        );
    }
    crate::panel::sections::issues::issue_at_cursor(&ctx.model.panel, ctx.panel_ui).cloned()
}

fn detail_cursor_issue(
    issues: &[thegn_core::issue::Issue],
    id: &str,
    account: Option<&str>,
) -> Option<thegn_core::issue::Issue> {
    issues
        .iter()
        .find(|issue| issue.id == id && issue.account.as_deref() == account)
        .cloned()
}

/// Enter on the Issues section: open (or close) the detail page of the cursor
/// issue. Opening shows the cached fields at once and fetches the full issue
/// (description, comments) from the tracker off-loop.
pub(crate) fn toggle_detail(ctx: &mut TrackerCtx) {
    if ctx.panel_ui.issues_detail.take().is_some() {
        ctx.panel_ui.issues_detail_account = None;
        ctx.panel_ui.issues_detail_loaded = None;
        ctx.model.status = "Closed issue details".into();
        return;
    }
    if let Some(issue) = cursor_issue(ctx) {
        ctx.model.status = format!("Details for {} — ↵ closes", issue.number);
        ctx.panel_ui.issues_detail = Some(issue.id.clone());
        ctx.panel_ui.issues_detail_account = issue.account.clone();
        ctx.panel_ui.issues_detail_loaded = None;
        spawn_detail_fetch(ctx, issue);
    }
}

/// Fetch the full issue behind the detail page on a blocking worker and post
/// it back as `RefreshKind::IssueDetail`.
fn spawn_detail_fetch(ctx: &TrackerCtx, issue: thegn_core::issue::Issue) {
    let full_cfg = ctx.live_cfg.clone();
    let tx = ctx.refresh_tx.clone();
    let waker = ctx.waker.clone();
    let cwd = active_tab_path(ctx.session);
    tokio::task::spawn_blocking(move || {
        let repo_root = thegn_core::repo::main_worktree(&cwd).unwrap_or_else(|| cwd.clone());
        let router = panel_issue_router(&full_cfg, &repo_root, &cwd);
        let detail = if !router.is_configured() {
            Err("no issue tracker is configured".to_string())
        } else {
            let fetched = match thegn_core::issue::IssueRef::of(&issue) {
                Some(issue_ref) => {
                    thegn_svc::issue::block_on_tracker(router.get_issue_ref(&issue_ref))
                }
                None if issue.account.is_none() => {
                    thegn_svc::issue::block_on_tracker(router.get_issue(&issue.id))
                }
                None => Ok(Err(thegn_svc::issue::IssueError::Policy(
                    "issue row has an invalid account reference",
                ))),
            };
            match fetched {
                Ok(Ok(detail)) => Ok(detail),
                Ok(Err(error)) | Err(error) => Err(thegn_core::ci_log::redact(&error.to_string())),
            }
        };
        let load = crate::panel::IssueDetailLoad {
            id: issue.id,
            account: issue.account,
            detail,
        };
        if let Err(error) = tx.send(crate::hydrate::RefreshKind::IssueDetail(Box::new(load))) {
            tracing::debug!(%error, "failed to send issue detail");
        }
        if let Err(error) = waker.wake() {
            tracing::debug!(%error, "failed to wake after issue detail");
        }
    });
}

/// Apply a fetched issue to the open detail page. A load for a page that has
/// since closed (or moved to another issue) is dropped. Returns "repaint".
pub(crate) fn apply_detail(
    panel_ui: &mut crate::panel::PanelUi,
    load: crate::panel::IssueDetailLoad,
) -> bool {
    if panel_ui.issues_detail.as_deref() != Some(load.id.as_str())
        || panel_ui.issues_detail_account != load.account
    {
        return false;
    }
    panel_ui.issues_detail_loaded = Some(load);
    true
}

/// `T` on the Issues section: switch the team scope (each team, then all).
fn cycle_team(ctx: &mut TrackerCtx) {
    let next = crate::panel::sections::issues::next_team_scope(&ctx.model.panel, ctx.panel_ui);
    ctx.model.status = if next.is_empty() {
        "Issues: all teams".into()
    } else {
        format!("Issues: team {next}")
    };
    ctx.panel_ui.issues_team = Some(next);
    ctx.panel_ui.cursor = 0;
}

pub(crate) const ISSUE_LINK_CONFIRM_TAG: &str = "issue-link";
pub(crate) const ISSUE_LINK_REMOVE_TAG: &str = "issue-unlink";

fn issue_link_prompt(
    issue: &thegn_core::issue::Issue,
    worktree: &Path,
    main: bool,
    account_known: bool,
    team_known: bool,
) -> Vec<String> {
    let target = if main { "main worktree" } else { "worktree" };
    let account = issue.account.as_deref().unwrap_or("legacy/unscoped");
    let mut lines = vec![
        format!("Target: {target}"),
        format!("Path: {}", worktree.display()),
        format!("Tracker account: {account}"),
    ];
    if !account_known {
        lines.push(
            "Warning: account may belong to another workspace; no links in this repository.".into(),
        );
    }
    if let Some(team) = crate::panel::sections::issues::team_key(&issue.number)
        && !team_known
    {
        lines.push(format!(
            "Warning: team {team} may belong to another workspace; no links for this account."
        ));
    }
    lines
}

fn link_history_matches(
    links: &[(String, String, Option<thegn_core::issue::IssueRef>, i64)],
    issue: &thegn_core::issue::Issue,
) -> (bool, bool) {
    let account_known = issue.account.as_ref().is_some_and(|account| {
        links.iter().any(|(_, _, link, _)| {
            link.as_ref()
                .is_some_and(|link| link.account.as_str() == account.as_str())
        })
    });
    let team_known = crate::panel::sections::issues::team_key(&issue.number).is_some_and(|team| {
        links.iter().any(|(_, id, link, _)| {
            let Some(link) = link else {
                return false;
            };
            if issue.account.as_deref() != Some(link.account.as_str()) {
                return false;
            }
            let number = id.split_once(':').map_or(id.as_str(), |(_, key)| key);
            crate::panel::sections::issues::team_key(number) == Some(team)
        })
    });
    (account_known, team_known)
}

/// Apply a confirmed issue↔worktree link. Returns false when the menu payload
/// cannot be decoded; malformed confirmations fail closed.
pub(crate) fn confirm_issue_link(
    arg: &str,
    refresh_tx: &tokio_mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    waker: &TerminalWaker,
) -> bool {
    let Ok((worktree, id, issue_ref, expected_exists, expected)) = serde_json::from_str::<(
        String,
        String,
        Option<thegn_core::issue::IssueRef>,
        bool,
        Option<thegn_core::issue::IssueRef>,
    )>(arg) else {
        return false;
    };
    if issue_ref
        .as_ref()
        .is_some_and(|issue_ref| issue_ref.id != id)
    {
        return false;
    }
    let refresh_tx = refresh_tx.clone();
    let waker = waker.clone();
    crate::db_task::persist(move |db| {
        let result = match (&issue_ref, expected_exists, &expected) {
            (Some(issue_ref), true, expected) => db
                .replace_issue_link_ref_if_matches(&worktree, &id, issue_ref, expected.as_ref())
                .and_then(|changed| {
                    if changed {
                        Ok(())
                    } else {
                        anyhow::bail!("link changed since confirmation")
                    }
                }),
            (Some(issue_ref), false, _) => db
                .link_issue_ref_if_absent(&worktree, issue_ref)
                .and_then(|changed| {
                    if changed {
                        Ok(())
                    } else {
                        anyhow::bail!("link changed since confirmation")
                    }
                }),
            (None, true, expected) => db
                .replace_issue_link_legacy_if_matches(&worktree, &id, expected.as_ref())
                .and_then(|changed| {
                    if changed {
                        Ok(())
                    } else {
                        anyhow::bail!("link changed since confirmation")
                    }
                }),
            (None, false, _) => db.link_issue_if_absent(&worktree, &id).and_then(|changed| {
                if changed {
                    Ok(())
                } else {
                    anyhow::bail!("link changed since confirmation")
                }
            }),
        };
        if let Err(error) = result {
            tracing::debug!(target: "thegn::db", %error, "issue link update failed");
            crate::hydrate_tracker::send_tracker_toast(
                &refresh_tx,
                &waker,
                format!("Issue link update failed: {error}"),
                thegn_core::notification::Priority::Alert,
            );
            return;
        }
        crate::hydrate_tracker::send_tracker_toast(
            &refresh_tx,
            &waker,
            format!("Linked {id}"),
            thegn_core::notification::Priority::Info,
        );
        pulse_model_refresh(refresh_tx, waker);
    });
    true
}

pub(crate) fn confirm_issue_unlink(
    arg: &str,
    refresh_tx: &tokio_mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    waker: &TerminalWaker,
) -> bool {
    let Ok((worktree, id, expected)) =
        serde_json::from_str::<(String, String, Option<thegn_core::issue::IssueRef>)>(arg)
    else {
        return false;
    };
    let refresh_tx = refresh_tx.clone();
    let waker = waker.clone();
    crate::db_task::persist(move |db| {
        let result = db.unlink_issue_ref_if_matches(&worktree, &id, expected.as_ref());
        match result {
            Ok(true) => {
                crate::hydrate_tracker::send_tracker_toast(
                    &refresh_tx,
                    &waker,
                    format!("Unlinked {id}"),
                    thegn_core::notification::Priority::Info,
                );
                pulse_model_refresh(refresh_tx, waker);
            }
            Ok(false) => crate::hydrate_tracker::send_tracker_toast(
                &refresh_tx,
                &waker,
                format!("Issue link changed since confirmation: {id}"),
                thegn_core::notification::Priority::Alert,
            ),
            Err(error) => crate::hydrate_tracker::send_tracker_toast(
                &refresh_tx,
                &waker,
                format!("Issue link update failed: {error}"),
                thegn_core::notification::Priority::Alert,
            ),
        }
    });
    true
}

/// `l` on the Issues section: unlink an existing association, or ask for
/// confirmation before creating one.
pub(crate) fn toggle_link(ctx: &mut TrackerCtx) {
    let Some(group) = ctx.session.active_group() else {
        ctx.model.status = "Cannot link an issue without an active worktree".into();
        return;
    };
    if !matches!(
        group.kind,
        crate::session::GroupKind::Home | crate::session::GroupKind::Branch
    ) || group.path.is_empty()
    {
        ctx.model.status = "Cannot link an issue without an active worktree".into();
        return;
    }
    let wt = Path::new(&group.path).to_path_buf();
    let wt_str = wt.to_string_lossy().to_string();
    if let Some(issue) = cursor_issue(ctx) {
        let id = issue.id.clone();
        let link_ref = thegn_core::issue::IssueRef::of(&issue);
        let existing = ctx
            .model
            .panel
            .tracker_link_metadata
            .iter()
            .find(|(path, linked_id, _, _)| path == &wt_str && linked_id == &id)
            .map(|(_, _, identity, _)| identity.clone());
        let already_linked = existing.is_some() || ctx.model.panel.tracker_links.contains(&id);
        let same_identity = existing
            .as_ref()
            .is_some_and(|identity| identity == &link_ref);
        if already_linked && same_identity {
            let refresh_tx = ctx.refresh_tx.clone();
            let waker = ctx.waker.clone();
            let status = format!("Unlinking {id}…");
            let expected = existing.clone().unwrap_or(None);
            crate::db_task::persist(move |db| {
                match db.unlink_issue_ref_if_matches(&wt_str, &id, expected.as_ref()) {
                    Ok(true) => {}
                    Ok(false) => {
                        crate::hydrate_tracker::send_tracker_toast(
                            &refresh_tx,
                            &waker,
                            format!("Issue link changed since it was loaded: {id}"),
                            thegn_core::notification::Priority::Alert,
                        );
                        return;
                    }
                    Err(error) => {
                        tracing::debug!(target: "thegn::db", %error, "issue link update failed");
                        crate::hydrate_tracker::send_tracker_toast(
                            &refresh_tx,
                            &waker,
                            format!("Issue link update failed: {error}"),
                            thegn_core::notification::Priority::Alert,
                        );
                        return;
                    }
                }
                crate::hydrate_tracker::send_tracker_toast(
                    &refresh_tx,
                    &waker,
                    format!("Unlinked {id}"),
                    thegn_core::notification::Priority::Info,
                );
                pulse_model_refresh(refresh_tx, waker);
            });
            ctx.model.status = status;
        } else {
            let main = group.kind == crate::session::GroupKind::Home;
            let (account_known, team_known) =
                link_history_matches(&ctx.model.panel.tracker_link_metadata, &issue);
            let expected_identity = existing.clone().flatten();
            match serde_json::to_string(&(
                wt_str.clone(),
                id.clone(),
                link_ref,
                already_linked,
                expected_identity,
            )) {
                Ok(arg) => {
                    let replacing = already_linked;
                    let title = if replacing {
                        format!(
                            "Replace link for {}?",
                            thegn_core::pipeline_report::display_cell(&issue.number)
                        )
                    } else if main {
                        format!(
                            "Link {} to main?",
                            thegn_core::pipeline_report::display_cell(&issue.number)
                        )
                    } else {
                        format!(
                            "Link {} to worktree?",
                            thegn_core::pipeline_report::display_cell(&issue.number)
                        )
                    };
                    let mut lines = issue_link_prompt(&issue, &wt, main, account_known, team_known);
                    if let Some(existing_identity) = existing.clone().flatten() {
                        lines.insert(
                            0,
                            format!(
                                "Existing link account: {}",
                                thegn_core::pipeline_report::display_cell(
                                    &existing_identity.account
                                )
                            ),
                        );
                    }
                    for line in &mut lines {
                        if let Some(value) = line.strip_prefix("Path: ") {
                            *line = format!(
                                "Path: {}",
                                thegn_core::pipeline_report::display_cell(value)
                            );
                        } else if let Some(value) = line.strip_prefix("Tracker account: ") {
                            *line = format!(
                                "Tracker account: {}",
                                thegn_core::pipeline_report::display_cell(value)
                            );
                        } else if let Some(value) = line.strip_prefix("Warning: team ") {
                            *line = format!(
                                "Warning: team {}",
                                thegn_core::pipeline_report::display_cell(value)
                            );
                        }
                    }
                    let first_line = lines.remove(0);
                    let menu = if replacing {
                        let remove_arg = serde_json::to_string(&(
                            wt_str,
                            id.clone(),
                            existing.clone().unwrap_or(None),
                        ));
                        match remove_arg {
                            Ok(remove_arg) => crate::menu::MenuOverlay::new_with_default(
                                crate::menu::MenuKindTag::Confirm,
                                title,
                                vec![
                                    crate::menu::MenuItem {
                                        key: Some('r'),
                                        label: "replace stored account".into(),
                                        note: None,
                                        choice: crate::menu::MenuChoice::Confirm {
                                            tag: ISSUE_LINK_CONFIRM_TAG,
                                            arg,
                                        },
                                        danger: true,
                                    },
                                    crate::menu::MenuItem {
                                        key: Some('u'),
                                        label: "unlink stored association".into(),
                                        note: None,
                                        choice: crate::menu::MenuChoice::Confirm {
                                            tag: ISSUE_LINK_REMOVE_TAG,
                                            arg: remove_arg,
                                        },
                                        danger: true,
                                    },
                                    crate::menu::MenuItem {
                                        key: Some('n'),
                                        label: "cancel".into(),
                                        note: None,
                                        choice: crate::menu::MenuChoice::Dismiss,
                                        danger: false,
                                    },
                                ],
                                2,
                            )
                            .with_body_lines(std::iter::once(first_line).chain(lines)),
                            Err(error) => {
                                tracing::debug!(%error, "could not encode issue unlink confirmation");
                                ctx.model.status =
                                    "Could not prepare issue-link confirmation".into();
                                return;
                            }
                        }
                    } else {
                        crate::menu::confirm_menu_default_cancel(
                            title,
                            first_line,
                            ISSUE_LINK_CONFIRM_TAG,
                            arg,
                        )
                        .with_body_lines(lines)
                    };
                    *ctx.active_menu = Some(menu);
                    ctx.model.status = format!(
                        "Confirm linking {}",
                        thegn_core::pipeline_report::display_cell(&id)
                    );
                }
                Err(error) => {
                    tracing::debug!(%error, "could not encode issue-link confirmation");
                    ctx.model.status = "Could not prepare issue-link confirmation".into();
                }
            }
        }
    }
}

/// `b` on Mine or Issues: branch-a-worktree-from-this-issue — the keystone
/// that turns the dashboard into a launchpad. Reuses the headless
/// worktree-create preset and links the new worktree to the issue on
/// completion (via `pending_issue_starts` → `on_worktree_created`).
pub(crate) fn branch_from_issue(ctx: &mut TrackerCtx) {
    if let Some(refusal) =
        crate::worktree_lifecycle::remote_connection_refusal("Creating a worktree")
    {
        ctx.model.status = refusal;
        return;
    }
    let mine = ctx.panel_ui.open == crate::panel::Section::Mine;
    let mine_row = mine
        .then(|| mine_cursor_row(ctx.model, ctx.panel_ui.cursor))
        .flatten();
    // `Session::repo_root` is hydrated from the workspace identity and is
    // safe to read on the event loop; resolving `main_worktree` here can fork git.
    let active_root = active_repo_root(ctx.session);
    let fields: Option<(String, String, String, Option<String>)> = if mine {
        mine_row.as_ref().and_then(|r| {
            r.issue_id
                .clone()
                .map(|id| (id, r.number.clone(), r.title.clone(), r.branch_hint.clone()))
        })
    } else {
        cursor_issue(ctx).map(|i| {
            (
                i.id.clone(),
                i.number.clone(),
                i.title.clone(),
                i.branch_hint.clone(),
            )
        })
    };
    if mine
        && mine_row
            .as_ref()
            .is_some_and(|r| r.kind != thegn_core::work::WorkKind::Issue || r.issue_id.is_none())
    {
        ctx.model.status = "b branches from an issue row".into();
        return;
    }
    if let Some((issue_id, number, title, hint)) = fields {
        let root_result = if mine {
            mine_row
                .as_ref()
                .map(|r| branch_root(r, crate::panel::scope::mine_all(), active_root.as_deref()))
                .unwrap_or_else(|| Err("b branches from an issue row".into()))
        } else {
            active_root.ok_or_else(|| "branch-from-issue: not inside a git repository".to_string())
        };
        match root_result {
            Ok(candidate) => {
                let tx = ctx.refresh_tx.clone();
                let waker = ctx.waker.clone();
                ctx.model.status = format!("Resolving repository for {number}…");
                tokio::task::spawn_blocking(move || {
                    let result = resolve_issue_branch_root(&candidate);
                    if let Err(error) =
                        tx.send(crate::hydrate::RefreshKind::IssueBranchRootResolved {
                            issue_id,
                            number,
                            title,
                            hint,
                            result,
                        })
                    {
                        tracing::debug!(%error, "failed to send branch-from-issue root");
                    }
                    if let Err(error) = waker.wake() {
                        tracing::debug!(%error, "failed to wake after branch-from-issue root");
                    }
                });
            }
            Err(error) => ctx.model.status = error,
        }
    } else if mine {
        ctx.model.status = "b branches from an issue row".into();
    }
}

/// A path candidate for Start. Git validation runs on the worktree worker.
/// The workspace root comes first, as for `b`: the active group may be a
/// linked branch checkout, and creating from it would register the new
/// worktree against that checkout instead of the workspace.
fn active_repo_candidate(session: &crate::session::Session) -> Option<PathBuf> {
    active_repo_root(session)
        .or_else(|| {
            session
                .active_group()
                .filter(|g| !g.path.is_empty())
                .map(|g| PathBuf::from(&g.path))
        })
        .or_else(|| std::env::current_dir().ok())
}

/// What `s` (start) does for the selected issue, decided from config and the
/// link store alone so the decision is testable off the loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StartPlan {
    /// The issue already has a worktree that resolves to a tab or workspace.
    Focus { path: String },
    /// Create a worktree with this branch tail; launch `agent` when `Some`.
    Create {
        tail: String,
        agent: Option<String>,
        /// `auto_launch_agent` is on but only the shell is configured.
        agent_missing: bool,
    },
    /// Nothing to do; the message says why.
    Refuse(String),
}

/// Decide the start action. `linked` is the first linked worktree path that
/// resolves to something focusable; `default_agent` is the configured agent
/// (`Config::default_agent_name`).
pub(crate) fn plan_issue_start(
    start: &thegn_core::config::IssueStartConfig,
    default_agent: Option<&str>,
    provider: &str,
    number: &str,
    title: &str,
    linked: Option<&str>,
) -> StartPlan {
    if let Some(path) = linked {
        return StartPlan::Focus {
            path: path.to_string(),
        };
    }
    if !start.auto_create_worktree {
        return StartPlan::Refuse(format!(
            "{} has no linked worktree and [issues.start] auto_create_worktree is off — b branches one",
            thegn_core::pipeline_report::display_cell(number)
        ));
    }
    let tail = thegn_core::worktree::issue_branch_name(
        &start.session_name_template,
        provider,
        number,
        title,
    );
    let agent = start
        .auto_launch_agent
        .then_some(default_agent)
        .flatten()
        .map(str::to_string);
    StartPlan::Create {
        agent_missing: start.auto_launch_agent && agent.is_none(),
        tail,
        agent,
    }
}

/// Worktree paths linked to `issue_id`, most recently linked first. A link
/// stored under another account never matches an account-scoped issue; a
/// legacy (unscoped) link matches by id.
pub(crate) fn linked_worktree_paths(
    links: &[thegn_core::store::RepoIssueLink],
    issue_id: &str,
    issue_ref: Option<&thegn_core::issue::IssueRef>,
) -> Vec<String> {
    let accounts: std::collections::HashSet<thegn_core::issue::IssueRef> = links
        .iter()
        .filter_map(|(_, id, issue_ref, _)| {
            (id == issue_id)
                .then_some(issue_ref.as_ref())
                .flatten()
                .cloned()
        })
        .collect();
    let legacy_is_unambiguous = accounts.len() <= 1;
    let mut hits: Vec<&thegn_core::store::RepoIssueLink> = links
        .iter()
        .filter(|(_, id, link, _)| {
            id == issue_id
                && match (link, issue_ref) {
                    (Some(link), Some(want)) => link == want,
                    (None, Some(_)) => legacy_is_unambiguous,
                    _ => true,
                }
        })
        .collect();
    hits.sort_by_key(|(_, _, _, at)| std::cmp::Reverse(*at));
    let mut out: Vec<String> = Vec::new();
    for (path, ..) in hits {
        if !out.contains(path) {
            out.push(path.clone());
        }
    }
    out
}

/// The Mine row under the cursor, indexed in the lane-filtered display order.
fn mine_cursor_row(model: &FrameModel, cursor: usize) -> Option<thegn_core::work::WorkRow> {
    let lane = crate::panel::scope::pipeline_lane();
    crate::panel::sections::my_work::visible_rows(model, lane.as_deref())
        .into_iter()
        .nth(cursor)
}

fn mine_issue_id_has_multiple_accounts(rows: &[thegn_core::work::WorkRow], issue_id: &str) -> bool {
    rows.iter()
        .filter(|row| row.issue_id.as_deref() == Some(issue_id))
        .filter_map(|row| {
            row.account
                .as_deref()
                .map(|account| (row.provider.as_str(), account))
        })
        .collect::<std::collections::BTreeSet<_>>()
        .len()
        > 1
}

fn issue_start_is_pending(
    pending: &std::collections::HashMap<u64, PendingIssueStart>,
    issue_id: &str,
    issue_ref: Option<&thegn_core::issue::IssueRef>,
) -> bool {
    pending
        .values()
        .any(|start| start.issue_id == issue_id && start.issue_ref.as_ref() == issue_ref)
}

/// The selected issue as `s` needs it.
struct StartSubject {
    issue_id: String,
    issue_ref: Option<thegn_core::issue::IssueRef>,
    provider: String,
    number: String,
    title: String,
    body: String,
    url: String,
    /// Linked worktree candidates, best first.
    linked: Vec<String>,
}

fn start_subject(ctx: &TrackerCtx) -> Result<StartSubject, String> {
    const NOT_AN_ISSUE: &str = "s starts an issue row";
    if ctx.panel_ui.open == crate::panel::Section::Mine {
        let row = mine_cursor_row(ctx.model, ctx.panel_ui.cursor).ok_or(NOT_AN_ISSUE)?;
        let Some(issue_id) = row
            .issue_id
            .clone()
            .filter(|_| row.kind == thegn_core::work::WorkKind::Issue)
        else {
            return Err(NOT_AN_ISSUE.into());
        };
        let issue_ref = row.account.as_deref().and_then(|account| {
            thegn_core::issue::IssueRef::new(row.provider.as_str(), account, issue_id.as_str()).ok()
        });
        // The Mine row carries no body; the Issues cache has it when loaded.
        let body = ctx
            .model
            .panel
            .tracker_issues
            .iter()
            .find(|i| i.id == issue_id && i.account == row.account)
            .and_then(|i| i.body.clone())
            .unwrap_or_default();
        // Ambiguity is a property of the whole feed: a lane that hides the
        // other account's row must not make this id look unique.
        let ambiguous = mine_issue_id_has_multiple_accounts(&ctx.model.panel.my_work, &issue_id);
        let mut linked: Vec<String> = if ambiguous {
            Vec::new()
        } else {
            row.worktree_path.iter().cloned().collect()
        };
        for path in linked_worktree_paths(
            &ctx.model.panel.tracker_link_metadata,
            &issue_id,
            issue_ref.as_ref(),
        ) {
            if !linked.contains(&path) {
                linked.push(path);
            }
        }
        return Ok(StartSubject {
            issue_ref,
            provider: row.provider.clone(),
            number: row.number.clone(),
            title: row.title.clone(),
            body,
            url: row.url.clone(),
            linked,
            issue_id,
        });
    }
    let issue = cursor_issue(ctx).ok_or(NOT_AN_ISSUE)?;
    let issue_ref = thegn_core::issue::IssueRef::of(&issue);
    let linked = linked_worktree_paths(
        &ctx.model.panel.tracker_link_metadata,
        &issue.id,
        issue_ref.as_ref(),
    );
    Ok(StartSubject {
        issue_ref,
        linked,
        issue_id: issue.id,
        provider: issue.provider,
        number: issue.number,
        title: issue.title,
        body: issue.body.unwrap_or_default(),
        url: issue.url,
    })
}

fn start_root(ctx: &TrackerCtx) -> Result<PathBuf, String> {
    let active_root = active_repo_candidate(ctx.session);
    if ctx.panel_ui.open == crate::panel::Section::Mine {
        let row = mine_cursor_row(ctx.model, ctx.panel_ui.cursor)
            .ok_or_else(|| "s starts an issue row".to_string())?;
        branch_root(
            &row,
            crate::panel::scope::mine_all(),
            active_root.as_deref(),
        )
    } else {
        active_root.ok_or_else(|| "start-from-issue: not inside a git repository".to_string())
    }
}

/// `s` on Mine or Issues: start work on the selected issue. Focuses its
/// linked worktree when one is open or registered (returned for the loop to
/// activate through the sidebar door), otherwise creates one off-loop via the
/// headless worktree preset — branch from `[issues.start]
/// session_name_template`, deduped by the worker — and links it on `Done`.
/// With `auto_launch_agent` the configured agent runs as the new tab's
/// visible pane, seeded with the issue at `Done`; without it, or with no
/// agent configured, the worktree opens with a plain shell.
pub(crate) fn start_issue(ctx: &mut TrackerCtx) -> Option<crate::sidebar::RowTarget> {
    let subject = match start_subject(ctx) {
        Ok(subject) => subject,
        Err(error) => {
            ctx.model.status = error;
            return None;
        }
    };
    if issue_start_is_pending(
        ctx.pending_issue_starts,
        &subject.issue_id,
        subject.issue_ref.as_ref(),
    ) {
        ctx.model.status = "worktree creation or issue linking is already pending".into();
        return None;
    }
    let groups: Vec<(String, usize)> = ctx
        .session
        .worktrees
        .iter()
        .map(|g| (g.path.clone(), g.active_tab))
        .collect();
    let focusable = subject.linked.iter().find_map(|path| {
        crate::nav::worktree_row_target(path, &groups, &ctx.model.sidebar_db_worktrees)
            .map(|target| (path.clone(), target))
    });
    let start = &ctx.cfg.issues.start;
    let number = thegn_core::pipeline_report::display_cell(&subject.number);
    match plan_issue_start(
        start,
        ctx.cfg.default_agent_name(),
        &subject.provider,
        &subject.number,
        &subject.title,
        focusable.as_ref().map(|(path, _)| path.as_str()),
    ) {
        StartPlan::Focus { .. } => {
            ctx.model.status = format!("Focused the linked worktree for {number}");
            focusable.map(|(_, target)| target)
        }
        StartPlan::Refuse(message) => {
            ctx.model.status = message;
            None
        }
        StartPlan::Create {
            tail,
            agent,
            agent_missing,
        } => {
            if let Some(refusal) =
                crate::worktree_lifecycle::remote_connection_refusal("Creating a worktree")
            {
                ctx.model.status = refusal;
                return None;
            }
            let candidate = match start_root(ctx) {
                Ok(candidate) => candidate,
                Err(error) => {
                    ctx.model.status = error;
                    return None;
                }
            };
            if ctx.wizard_ui.is_some() {
                ctx.model.status = "worktree creation already in progress".into();
                return None;
            }
            let seed = agent.as_ref().map(|_| IssueAgentContext {
                number: subject.number.clone(),
                title: subject.title.clone(),
                body: subject.body.clone(),
                url: subject.url.clone(),
            });
            let agent_name = agent.clone();
            let status = match (agent_name, agent_missing) {
                (Some(agent), _) => format!("Starting {number} with {agent}…"),
                (None, true) => {
                    format!("Starting {number} without an agent (none configured)…")
                }
                (None, false) => format!("Starting {number}…"),
            };
            let pending = PendingIssueStart {
                issue_id: subject.issue_id,
                issue_ref: subject.issue_ref,
                agent: seed,
            };
            let tx = ctx.refresh_tx.clone();
            let waker = ctx.waker.clone();
            ctx.model.status = format!("Resolving repository for {number}…");
            tokio::task::spawn_blocking(move || {
                let result = resolve_issue_start_root(&candidate);
                if let Err(error) = tx.send(crate::hydrate::RefreshKind::IssueStartRootResolved {
                    tail,
                    agent,
                    pending,
                    status,
                    result,
                }) {
                    tracing::debug!(%error, "failed to send start-from-issue root");
                }
                if let Err(error) = waker.wake() {
                    tracing::debug!(%error, "failed to wake after start-from-issue root");
                }
            });
            None
        }
    }
}

pub(crate) fn branch_root(
    row: &thegn_core::work::WorkRow,
    mine_all: bool,
    active_root: Option<&Path>,
) -> Result<PathBuf, String> {
    if row.kind != thegn_core::work::WorkKind::Issue || row.issue_id.is_none() {
        return Err("b branches from an issue row".into());
    }
    if mine_all {
        row.repo_root.as_deref().map(PathBuf::from).ok_or_else(|| {
            "no local checkout for this issue's repo — switch to it and use this-repo scope (a)"
                .into()
        })
    } else {
        active_root
            .map(Path::to_path_buf)
            .ok_or_else(|| "branch-from-issue: not inside a git repository".into())
    }
}

/// The Issues section's plain action keys (`o/r/a/D`). Returns whether the
/// key was consumed.
pub(crate) fn issues_key(key: char, ctx: &mut TrackerCtx) -> bool {
    match key {
        'p' => {
            cycle_issue_project(ctx);
            true
        }
        'n' => {
            let issue = cursor_issue(ctx);
            match kaneo_create_scope(issue.as_ref(), ctx.panel_ui.issues_project_filter.as_ref()) {
                Ok((account, project)) => {
                    start_kaneo_action(KaneoPanelAction::Create { account, project }, ctx)
                }
                Err(error) => ctx.model.status = format!("Kaneo create refused: {error}"),
            }
            true
        }
        'c' | 'L' | 'm' => {
            let Some(issue) = cursor_issue(ctx) else {
                return true;
            };
            let Some(issue_ref) = kaneo_issue_ref(&issue) else {
                ctx.model.status = "Kaneo actions require a selected Kaneo task".into();
                return true;
            };
            start_kaneo_action(
                match key {
                    'c' => KaneoPanelAction::Comment(issue_ref),
                    'L' => KaneoPanelAction::Label(issue_ref),
                    _ => KaneoPanelAction::Move(issue_ref),
                },
                ctx,
            );
            true
        }
        'l' => {
            toggle_link(ctx);
            true
        }
        'T' => {
            cycle_team(ctx);
            true
        }
        'o' => {
            if let Some(issue) = cursor_issue(ctx) {
                crate::actions::spawn_open_url(
                    issue.url.clone(),
                    String::new(),
                    format!("Opened {} in browser", issue.number),
                    ctx.refresh_tx,
                    ctx.waker,
                );
            }
            true
        }
        'r' => {
            ctx.model.status = match crate::hydrate_tracker::request_issue_refresh(
                active_tab_path(ctx.session),
                ctx.live_cfg.clone(),
                Some(ctx.waker.clone()),
                Some(crate::hydrate_tracker::RefreshReportTarget {
                    tx: ctx.refresh_tx.clone(),
                    waker: ctx.waker.clone(),
                }),
            ) {
                crate::hydrate_tracker::RefreshStart::Started => "Refreshing issues…".into(),
                crate::hydrate_tracker::RefreshStart::Coalesced => {
                    "Issue refresh already running; another pass queued".into()
                }
                crate::hydrate_tracker::RefreshStart::Busy => {
                    "Issue refresh busy — try again shortly".into()
                }
            };
            true
        }
        'a' => {
            // Self-assign the cursor issue.
            if let Some(issue) = cursor_issue(ctx) {
                let full_cfg = ctx.live_cfg.clone();
                let waker2 = ctx.waker.clone();
                let refresh_tx2 = ctx.refresh_tx.clone();
                let cwd2 = active_tab_path(ctx.session);
                let number = issue.number.clone();
                tokio::task::spawn_blocking(move || {
                    let repo_root =
                        thegn_core::repo::main_worktree(&cwd2).unwrap_or_else(|| cwd2.clone());
                    let router = panel_issue_router(&full_cfg, &repo_root, &cwd2);
                    // Don't swallow a provider failure on this user action: the
                    // optimistic "Assigning…" status was already set on the loop,
                    // so surface the error (matches dispatch_agent's off-thread
                    // reporting) instead of silently claiming success.
                    if !self_assign_worker(&router, &issue, &refresh_tx2, &waker2) {
                        return;
                    }
                    let wake_on_busy = waker2.clone();
                    let report = crate::hydrate_tracker::RefreshReportTarget {
                        tx: refresh_tx2,
                        waker: waker2.clone(),
                    };
                    if crate::hydrate_tracker::request_issue_refresh(
                        cwd2,
                        full_cfg,
                        Some(waker2),
                        Some(report.clone()),
                    ) == crate::hydrate_tracker::RefreshStart::Busy
                    {
                        crate::hydrate_tracker::send_tracker_toast(
                            &report.tx,
                            &wake_on_busy,
                            "Issue refresh busy after assignment; try again shortly".into(),
                            thegn_core::notification::Priority::Alert,
                        );
                    }
                });
                ctx.model.status = format!("Assigning {} to you…", number);
            }
            true
        }
        'D' => {
            dispatch_agent(ctx);
            true
        }
        _ => false,
    }
}

/// `D` on Issues: dispatch a Claude Code agent to a new worktree for the
/// selected issue. Reuses the wizard's `Done` path.
fn dispatch_agent(ctx: &mut TrackerCtx) {
    if let Some(refusal) =
        crate::worktree_lifecycle::remote_connection_refusal("Creating a worktree")
    {
        ctx.model.status = refusal;
        return;
    }
    if let Some(issue) = cursor_issue(ctx) {
        // Fresh generation for this headless dispatch: it sends `Done`
        // directly (no worker channel / progress entry) and leaves concurrent
        // creations undisturbed.
        *ctx.create_gen += 1;
        let dispatch_gen = *ctx.create_gen;

        let cfg2 = ctx.cfg.clone();
        let tx2 = ctx.create_tx.clone();
        let wk2 = ctx.waker.clone();
        let refresh_tx = ctx.refresh_tx.clone();
        let src_path = ctx
            .session
            .active_group()
            .map(|g| g.path.clone())
            .unwrap_or_default();
        let issue_id = issue.id.clone();
        let issue_number = issue.number.clone();
        let issue_title = issue.title.clone();
        let issue_body = issue.body.clone().unwrap_or_default();
        let issue_url = issue.url.clone();
        // The configured coding agent, not a hardcoded vendor: an operator who
        // put `codex` first in `[[agents]]` gets codex. Falls back to `claude`
        // only when nothing but the shell is configured (the D key IS an agent
        // dispatch, so it must resolve to some agent).
        let agent_name = ctx.cfg.default_agent_name().unwrap_or("claude").to_string();

        tokio::task::spawn_blocking(move || {
            use thegn_core::{repo, worktree as wt};

            let fail = |message: &str| {
                thegn_core::msg::warn(message);
                send_dispatch_failure_alert(&refresh_tx, message.to_string());
                if let Err(error) = wk2.wake() {
                    tracing::debug!(%error, "failed to wake after tracker toast");
                }
            };

            // Find the repo root from the active worktree path.
            let root_opt = (!src_path.is_empty())
                .then(|| repo::main_worktree(std::path::Path::new(&src_path)))
                .flatten()
                .or_else(|| {
                    std::env::current_dir()
                        .ok()
                        .and_then(|c| repo::main_worktree(&c))
                });
            let Some(root) = root_opt else {
                fail("agent dispatch: no repository root found");
                return;
            };

            let base = wt::resolve_base(&root, &cfg2);
            let taken = match taken_or_refuse(&root) {
                Ok(taken) => taken,
                Err(e) => {
                    fail(&format!("agent dispatch: {e}"));
                    return;
                }
            };
            // Shared derivation with the headless `worktrees.create` door, so
            // the TUI action and the catalog door never diverge.
            let raw_branch = match thegn_core::issue::issue_branch_seed(
                issue.branch_hint.as_deref(),
                &issue_number,
            ) {
                Ok(branch) => branch,
                Err(e) => {
                    fail(&format!("agent dispatch: {e}"));
                    return;
                }
            };
            let branch = wt::dedupe(&raw_branch, &taken);
            // THE-516: the checkout path and workspace slug are identities;
            // resolution failures refuse instead of falling back to aliases.
            let path = match wt::allocate_worktree_path(&root, &branch, &cfg2) {
                Ok(path) => path,
                Err(e) => {
                    fail(&format!("agent dispatch: {e}"));
                    return;
                }
            };
            // Display label for the hook's `$THEGN_WORKSPACE`. The tab key is
            // resolved below from the registration handle itself, so a busy
            // second connection cannot abandon a finished checkout.
            let hook_workspace = repo::repo_slug(&root);

            let pre = crate::worktree_lifecycle::run_event(
                &cfg2,
                &root,
                &path,
                &branch,
                &hook_workspace,
                thegn_core::hooks::HookEvent::PreCreate,
                thegn_core::hooks::HookExecutionMode::User,
            );
            if pre.blocked() {
                fail(&format!("agent dispatch: {}", pre.message()));
                return;
            }

            if let Err(e) = wt::add_checked_with_state(&root, &branch, &base, &path, &cfg2) {
                let message = crate::worktree_lifecycle::create_failure_after_add(
                    format!("agent dispatch: {}", e.message),
                    &cfg2,
                    &root,
                    &path,
                    &branch,
                    &e,
                );
                fail(&message);
                return;
            }
            if let Err(e) = crate::git_worktree::initialize(&cfg2, &root, &path, None) {
                fail(&e);
            }

            let wt_str = path.to_string_lossy().into_owned();

            // Render the worker's task prompt through the agent-task engine's
            // Issue kind: the issue's fields substituted into the built-in
            // prompt (the body framed as data, not instructions). Passed via
            // `LaunchExtras.prompt` → `THEGN_PROMPT`, so the worker starts with
            // its task rather than only the `THEGN_ISSUE_*` env below. Rendering
            // (not shell-quoting) is correct here: the value rides an env var,
            // where the shell never re-parses it.
            let rendered_prompt = issue_dispatch_prompt(
                &issue_number,
                &issue_title,
                &issue_body,
                &issue_url,
                &branch,
                &wt_str,
            );

            let mut spec = match crate::direnv_warm::launch_spec_synced_with(
                &cfg2,
                &wt_str,
                Some(&branch),
                &agent_name,
                crate::agent::LaunchExtras {
                    cmd_override: None,
                    prompt: Some(rendered_prompt.as_str()).filter(|p| !p.is_empty()),
                    // A real agent dispatch: record it as the worktree's agent
                    // (only preset application suppresses that).
                    suppress_agent_record: false,
                    stage: None,
                    permissions: &[],
                    widen_permissions: false,
                    interactive_session_identity: None,
                    working_directory: None,
                    env: &[],
                    handoff_issue: None,
                },
            ) {
                Ok(spec) => spec,
                Err(error) => {
                    let message = crate::worktree_lifecycle::create_failure_with_rollback(
                        format!("agent dispatch launch spec failed: {error}"),
                        &cfg2,
                        &root,
                        &path,
                        &branch,
                    );
                    fail(&message);
                    return;
                }
            };

            // Inject issue context for the agent, with each value bounded by
            // the same per-kind limits used before prompt rendering.
            spec.env.extend(bounded_issue_env(
                &issue_id,
                &issue_title,
                &issue_body,
                &issue_url,
            ));

            let root_s = root.to_string_lossy();

            // Register the dispatch in the DB. A missing/failed primary row
            // leaves no usable create result, so force-clean the speculative
            // checkout while preserving the original error in the warning.
            let db = match thegn_core::db::Db::open() {
                Ok(db) => db,
                Err(error) => {
                    let message = crate::worktree_lifecycle::create_failure_with_rollback(
                        format!("agent dispatch database open failed: {error}"),
                        &cfg2,
                        &root,
                        &path,
                        &branch,
                    );
                    fail(&message);
                    return;
                }
            };
            // THE-516: the tab key is DB-assigned identity, resolved from the
            // same handle that registers the row — never the unsuffixed
            // basename fallback.
            let tab = match repo::repo_slug_with_checked(&db, &root) {
                Ok(slug) => repo::branch_tab(&slug, &branch),
                Err(error) => {
                    let message = crate::worktree_lifecycle::create_failure_with_rollback(
                        format!("agent dispatch workspace identity unavailable: {error}"),
                        &cfg2,
                        &root,
                        &path,
                        &branch,
                    );
                    fail(&message);
                    return;
                }
            };
            if let Err(error) = db.put_worktree(&tab, &root_s, &wt_str, &branch, None, None) {
                let message = crate::worktree_lifecycle::create_failure_with_rollback(
                    format!("agent dispatch registration failed: {error}"),
                    &cfg2,
                    &root,
                    &path,
                    &branch,
                );
                fail(&message);
                return;
            }
            let dispatch_id: Option<i64>;
            let link_inserted: bool;
            {
                // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
                dispatch_id = db
                    .put_agent_dispatch(thegn_core::issue::NewDispatch::new(
                        &issue_id,
                        &wt_str,
                        &agent_name,
                    ))
                    .ok();
                // Insert only when absent so a pre-existing (possibly
                // account-scoped) association is never overwritten or
                // withdrawn by a rolled-back dispatch.
                link_inserted = match db.link_issue_if_absent(&wt_str, &issue_id) {
                    Ok(inserted) => inserted,
                    Err(error) => {
                        tracing::warn!(target: "thegn::db", %error, "could not link a dispatched worktree to its issue");
                        false
                    }
                };
                if let Err(report) = crate::worktree_lifecycle::schedule_post_create(
                    &cfg2,
                    &root,
                    &path,
                    &branch,
                    &hook_workspace,
                    Some(&db),
                    None,
                ) {
                    let primary = format!("agent dispatch post_create: {}", report.message());
                    let rollback = FailedDispatchRollback {
                        cfg: &cfg2,
                        root: &root,
                        path: &path,
                        branch: &branch,
                        db: &db,
                        dispatch_id,
                        issue_id: &issue_id,
                        link_inserted,
                    };
                    let message = reconcile_failed_dispatch(&rollback, &primary);
                    fail(&message);
                    return;
                }
            }
            // THE-733: tell the daemon which row this launch is, so it binds the
            // session id at session start (see `DISPATCH_ROW_ENV`).
            if let Some(row) = dispatch_id {
                spec.env
                    .push((thegn_core::issue::DISPATCH_ROW_ENV.into(), row.to_string()));
            }
            // The dispatch lands on the repo's ambient env (no wizard pick).
            let env = crate::wizard::ambient_env_name(Some(&db), &cfg2, &root);
            let payload = crate::wizard::CreatedWorktree {
                tab: tab.clone(),
                branch: branch.clone(),
                git_identity: crate::drawer_state::capture_registered_identity(
                    &db,
                    &cfg2,
                    &tab,
                    &root,
                    std::path::Path::new(&wt_str),
                ),
                path: wt_str,
                agent: agent_name.clone(),
                spec,
                env,
                dispatch_id,
            };
            // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
            let _ = tx2.send(crate::wizard::CreateEvent::Done {
                generation: dispatch_gen,
                payload: Box::new(payload),
            });
            let _ = wk2.wake(); // best-effort: waker pulse: an input nudge must never fail the calling path
        });
        ctx.model.status = format!("Dispatching agent to {}…", issue.number);
    }
}

/// The inputs a failed pre-launch dispatch rollback reconciles against.
struct FailedDispatchRollback<'a> {
    cfg: &'a thegn_core::config::Config,
    root: &'a Path,
    path: &'a Path,
    branch: &'a str,
    db: &'a thegn_core::db::Db,
    dispatch_id: Option<i64>,
    issue_id: &'a str,
    link_inserted: bool,
}

/// Roll back a failed dispatch before launch, then reconcile the rows it
/// wrote. Registry and link cleanup runs only when the checkout was actually
/// removed; the queued roster row is retired either way because no worker will
/// ever launch for it.
fn reconcile_failed_dispatch(rollback: &FailedDispatchRollback<'_>, primary: &str) -> String {
    match crate::worktree_lifecycle::rollback_remove(
        rollback.cfg,
        rollback.root,
        rollback.path,
        rollback.branch,
    ) {
        Ok(()) => {
            let worktree = rollback.path.to_string_lossy();
            if let Err(error) = rollback.db.del_worktree(worktree.as_ref()) {
                tracing::warn!(target: "thegn::db", %error, "could not remove a rolled-back agent dispatch worktree");
            }
            retire_rolled_back_dispatch(
                rollback.db,
                rollback.dispatch_id,
                worktree.as_ref(),
                rollback.issue_id,
                rollback.link_inserted,
            );
            primary.to_string()
        }
        Err(cleanup) => {
            retire_dispatch_after_rollback(rollback.db, rollback.dispatch_id);
            format!("{primary}; rollback failed: {cleanup}")
        }
    }
}

/// Retire a still-`queued` dispatch only while it is still queued, preserving
/// a concurrent verdict such as `Abandoned`.
fn retire_dispatch_after_rollback(db: &thegn_core::db::Db, dispatch_id: Option<i64>) {
    let Some(id) = dispatch_id else {
        return;
    };
    match db.compare_and_set_dispatch_status(
        id,
        thegn_core::issue::AgentDispatchStatus::Queued,
        thegn_core::issue::AgentDispatchStatus::Failed,
        None,
    ) {
        Ok(true) => {}
        Ok(false) => {
            tracing::debug!(target: "thegn::db", dispatch_id = id, "rolled-back dispatch already advanced; status preserved");
        }
        Err(error) => {
            tracing::warn!(target: "thegn::db", %error, dispatch_id = id, "could not retire a rolled-back agent dispatch");
        }
    }
}

/// Undo the roster and link rows a dispatch wrote before its checkout was
/// rolled back. A still-`queued` row would hold an active roster slot for a
/// worktree that no longer exists, and a newly inserted link would badge a
/// deleted path. Existing or concurrently replaced links are preserved.
fn retire_rolled_back_dispatch(
    db: &thegn_core::db::Db,
    dispatch_id: Option<i64>,
    worktree: &str,
    issue_id: &str,
    link_inserted: bool,
) {
    retire_dispatch_after_rollback(db, dispatch_id);
    if !link_inserted {
        return;
    }
    match db.unlink_issue_ref_if_matches(worktree, issue_id, None) {
        Ok(true) => {}
        Ok(false) => {
            tracing::debug!(target: "thegn::db", "rolled-back issue link changed; preserved");
        }
        Err(error) => {
            tracing::warn!(target: "thegn::db", %error, "could not unlink a rolled-back agent dispatch");
        }
    }
}

fn issue_dispatch_prompt(
    issue_number: &str,
    issue_title: &str,
    issue_body: &str,
    issue_url: &str,
    branch: &str,
    worktree: &str,
) -> String {
    use thegn_core::agent_task::{TaskKind, TaskVars, default_prompt, render_kind_prompt};

    let vars = TaskVars::new()
        .set("issue_number", issue_number)
        .set("issue_title", issue_title)
        .set("issue_body", issue_body)
        .set("issue_url", issue_url)
        .set("branch", branch)
        .set("worktree", worktree);
    render_kind_prompt(TaskKind::Issue, default_prompt(TaskKind::Issue), &vars).unwrap_or_default()
}

fn bounded_issue_env(
    issue_id: &str,
    issue_title: &str,
    issue_body: &str,
    issue_url: &str,
) -> [(String, String); 4] {
    use thegn_core::agent_task::{TaskKind, bound_text, input_max_bytes};

    [
        (
            "THEGN_ISSUE_ID".into(),
            bound_text(issue_id, input_max_bytes(TaskKind::Issue, "issue_number")),
        ),
        (
            "THEGN_ISSUE_TITLE".into(),
            bound_text(issue_title, input_max_bytes(TaskKind::Issue, "issue_title")),
        ),
        (
            "THEGN_ISSUE_BODY".into(),
            bound_text(issue_body, input_max_bytes(TaskKind::Issue, "issue_body")),
        ),
        (
            "THEGN_ISSUE_URL".into(),
            bound_text(issue_url, input_max_bytes(TaskKind::Issue, "issue_url")),
        ),
    ]
}

/// Branch/start-from-issue completion: link the freshly created worktree to
/// the issue it was created for, so its tab carries the issue badge, and seed
/// a started agent with the issue's context before its pane spawns. Called
/// from the wizard `CreateEvent::Done` arm (before `attach_agent_pane`);
/// the generation-keyed entry stays reserved until the DB link result arrives.
pub(crate) fn on_worktree_created(
    pending_issue_starts: &mut std::collections::HashMap<u64, PendingIssueStart>,
    generation: u64,
    payload: &mut crate::wizard::CreatedWorktree,
    create_tx: tokio_mpsc::UnboundedSender<crate::wizard::CreateEvent>,
    refresh_tx: tokio_mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    waker: TerminalWaker,
) {
    let Some(pending) = pending_issue_start(pending_issue_starts, generation) else {
        return;
    };
    if let Some(seed) = &pending.agent {
        seed_issue_agent_env(
            &mut payload.spec.env,
            &payload.agent,
            &pending.issue_id,
            seed,
            &payload.branch,
            &payload.path,
        );
    }
    persist_issue_link(
        pending,
        generation,
        &payload.path,
        create_tx,
        refresh_tx,
        waker,
    );
}

/// Bind a retained worktree after a recoverable launch failure, when it has no
/// CreatedWorktree payload to pass through the normal completion path.
pub(crate) fn on_worktree_retained(
    pending_issue_starts: &std::collections::HashMap<u64, PendingIssueStart>,
    generation: u64,
    path: &str,
    create_tx: tokio_mpsc::UnboundedSender<crate::wizard::CreateEvent>,
    refresh_tx: tokio_mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    waker: TerminalWaker,
) {
    let Some(pending) = pending_issue_start(pending_issue_starts, generation) else {
        return;
    };
    persist_issue_link(pending, generation, path, create_tx, refresh_tx, waker);
}

fn persist_issue_link(
    pending: PendingIssueStart,
    generation: u64,
    path: &str,
    create_tx: tokio_mpsc::UnboundedSender<crate::wizard::CreateEvent>,
    refresh_tx: tokio_mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    waker: TerminalWaker,
) {
    let path = path.to_owned();
    let report_tx = create_tx;
    let tx = report_tx.clone();
    let accepted = crate::db_task::persist_critical_reported(move |db| {
        let result = match &pending.issue_ref {
            Some(issue_ref) => db.link_issue_ref(&path, issue_ref),
            None => db.link_issue(&path, &pending.issue_id),
        }
        .map_err(|error| error.to_string());
        if let Err(error) = &result {
            tracing::warn!(target: "thegn::db", %error, "created-worktree issue link failed");
        }
        let event = crate::wizard::CreateEvent::IssueLinkPersisted {
            generation,
            error: result.err(),
        };
        if let Err(error) = tx.send(event) {
            tracing::warn!(target: "thegn::db", %error, "could not report created-worktree issue link result");
        }
        pulse_model_refresh(refresh_tx, waker);
    });
    if !accepted {
        let event = crate::wizard::CreateEvent::IssueLinkPersisted {
            generation,
            error: Some("database writer could not accept the required issue link".into()),
        };
        if let Err(error) = report_tx.send(event) {
            tracing::warn!(target: "thegn::db", %error, "could not report rejected issue-link write");
        }
    }
}

fn pending_issue_start(
    pending_issue_starts: &std::collections::HashMap<u64, PendingIssueStart>,
    generation: u64,
) -> Option<PendingIssueStart> {
    pending_issue_starts.get(&generation).cloned()
}

/// Seed a started agent's launch env with the issue: the rendered task
/// prompt (`THEGN_PROMPT`) and the bounded `THEGN_ISSUE_*` values — the same
/// context the `D` dispatch injects. A shell pane (`agent == "shell"`: no
/// agent configured or `auto_launch_agent` off) is left untouched. Returns
/// whether anything was seeded.
pub(crate) fn seed_issue_agent_env(
    env: &mut Vec<(String, String)>,
    agent: &str,
    issue_id: &str,
    seed: &IssueAgentContext,
    branch: &str,
    worktree: &str,
) -> bool {
    if agent.is_empty() || agent == "shell" {
        return false;
    }
    let issue_env = bounded_issue_env(issue_id, &seed.title, &seed.body, &seed.url);
    let prompt = issue_dispatch_prompt(
        &seed.number,
        &seed.title,
        &seed.body,
        &seed.url,
        branch,
        worktree,
    );
    env.retain(|(key, _)| key != "THEGN_PROMPT" && !issue_env.iter().any(|(k, _)| k == key));
    if !prompt.is_empty() {
        env.push(("THEGN_PROMPT".into(), prompt));
    }
    env.extend(issue_env);
    true
}

fn pulse_model_refresh(
    refresh_tx: tokio_mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    waker: TerminalWaker,
) {
    if let Err(error) = refresh_tx.send(crate::hydrate::RefreshKind::Model) {
        tracing::debug!(%error, "failed to request model refresh after issue link update");
    }
    if let Err(error) = waker.wake() {
        tracing::debug!(%error, "failed to wake after issue link update");
    }
}

pub(crate) fn move_linked_issues_done(
    router: &thegn_svc::issue::IssueRouter,
    linked: &[(String, Option<thegn_core::issue::IssueRef>)],
) -> Vec<(String, String)> {
    let patch = thegn_core::issue::IssuePatch {
        status: Some(thegn_core::issue::IssueStatus::Done),
        ..Default::default()
    };
    let mut failures = Vec::new();
    for (id, issue_ref) in linked {
        let result = match issue_ref {
            Some(issue_ref) => {
                thegn_svc::issue::block_on_tracker(router.update_issue_ref(issue_ref, &patch))
            }
            None => thegn_svc::issue::block_on_tracker(router.update_issue(id, &patch)),
        }
        .and_then(|inner| inner);
        if let Err(error) = result {
            tracing::warn!(target: "thegn::issues", error = %error, "failed to move linked issue {id} to Done on merge");
            failures.push((id.clone(), error.to_string()));
        }
    }
    failures
}

/// Branch inventory for agent dispatch. Fails closed: an unavailable
/// inventory must refuse rather than pick a possibly-taken branch name.
fn taken_or_refuse(root: &Path) -> Result<thegn_core::worktree::BranchSet, String> {
    thegn_core::worktree::BranchSet::load_checked(root)
}

#[cfg(test)]
mod taken_refuse_tests {
    use super::taken_or_refuse;

    #[test]
    fn taken_or_refuse_errors_on_non_repo() {
        let dir = tempfile::tempdir().unwrap();
        assert!(taken_or_refuse(dir.path()).is_err());
    }
}

#[cfg(test)]
#[path = "tracker_tests.rs"]
mod tests;
