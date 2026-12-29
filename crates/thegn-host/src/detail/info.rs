//! The project/worktree Info popup.
//!
//! The first frame is a cheap loading shell.  Gathering the report is blocking
//! work and happens on a worker; the result is only applied while the popup
//! it was spawned for is still open — matched by a per-open ticket, because
//! titles are not unique (two workspaces can share a display label).

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use termwiz::terminal::TerminalWaker;
use tokio::sync::mpsc::UnboundedSender;

use super::{DaemonSessions, DetailOverlay, Placement, Section, TableSection};
use crate::chrome::{FrameModel, S};
use crate::hydrate::RefreshKind;
use crate::seg::Tok;
use crate::sidebar::{ActivityState, RowKind, SidebarRow};
use thegn_core::config::Config;
use thegn_core::info_model::{self, GitFacts, InfoReport, InfoTarget, LiveFacts, Source, Tone};
use thegn_core::theme::Hue;

#[derive(Debug, Clone)]
pub(crate) struct InfoPayload {
    pub title: String,
    /// The ticket of the open this report belongs to; see `next_ticket`.
    pub ticket: u64,
    pub config_repo: Option<String>,
    pub report: Result<InfoReport, String>,
}

#[derive(Debug, Clone)]
pub(crate) struct ConfigExplainPayload {
    pub request_id: u64,
    pub repo: String,
    pub title: String,
    pub text: String,
}

pub(crate) fn config_explain_is_current(
    payload: &ConfigExplainPayload,
    request_id: u64,
    requested_repo: Option<&str>,
    selected_repo: Option<&str>,
) -> bool {
    payload.request_id == request_id
        && requested_repo == Some(payload.repo.as_str())
        && selected_repo == Some(payload.repo.as_str())
}

pub(crate) fn config_explain_title(key: &str) -> String {
    format!("Config: {}", info_model::clean(key, 80))
}

/// Resolve the row under the cursor (or the active worktree fallback) into
/// the target and the cheap facts already present in the sidebar/cache.
pub(crate) fn target_for(
    row: Option<&SidebarRow>,
    model: &FrameModel,
    active: Option<String>,
    sessions: &DaemonSessions,
    sessions_at: Option<Instant>,
) -> Option<(InfoTarget, LiveFacts, String)> {
    let row = row.or_else(|| {
        active.as_deref().and_then(|path| {
            model.sidebar_rows.iter().find(|candidate| {
                candidate.kind.is_worktree() && candidate.worktree_path.as_deref() == Some(path)
            })
        })
    })?;

    let (target, label) = match row.kind {
        RowKind::Workspace => (
            InfoTarget {
                repo_root: row.worktree_path.clone()?,
                worktree: None,
            },
            row.label.clone(),
        ),
        RowKind::Worktree | RowKind::PipelineWorktree => {
            let worktree = row.worktree_path.clone()?;
            (
                InfoTarget {
                    repo_root: String::new(),
                    worktree: Some(worktree),
                },
                format!(
                    "{}/{}",
                    row.workspace_slug,
                    row.branch.clone().unwrap_or_else(|| row.label.clone())
                ),
            )
        }
        _ => return None,
    };

    // Only visible siblings count, so a collapsed workspace has none: report
    // "not measured" then rather than a measured "0 of 0 ahead".
    let workspace_ahead = if row.kind == RowKind::Workspace {
        let mut ahead = 0;
        let mut known = 0;
        for sibling in model.sidebar_rows.iter().filter(|candidate| {
            candidate.visible
                && candidate.kind.is_worktree()
                && candidate.workspace_slug == row.workspace_slug
        }) {
            if let Some(meta) = sibling.branch_meta.as_ref()
                && let Some(ahead_base) = meta.ahead_base
            {
                known += 1;
                if ahead_base > 0 {
                    ahead += 1;
                }
            }
        }
        (known > 0).then_some((ahead, known))
    } else {
        None
    };

    let git = (row.branch_meta.is_some() || row.git.is_some()).then(|| GitFacts {
        dirty_files: row.branch_meta.as_ref().and_then(|meta| meta.dirty_files),
        ahead_base: row.branch_meta.as_ref().and_then(|meta| meta.ahead_base),
        behind_base: row.branch_meta.as_ref().and_then(|meta| meta.behind_base),
        ahead_upstream: None,
        behind_upstream: None,
        upstream: None,
    });

    let (sessions, sessions_source) = match sessions {
        DaemonSessions::Live(v) => (
            Some(
                v.iter()
                    .filter(|session| session.exited_at_ms.is_none())
                    .map(crate::cmd::info::session_row)
                    .collect(),
            ),
            Some(Source::Cache {
                name: "daemon sessions".into(),
                at: sessions_at.map(|timestamp| {
                    thegn_core::util::now() - timestamp.elapsed().as_secs() as i64
                }),
            }),
        ),
        _ => (None, None),
    };

    let facts = LiveFacts {
        read_git: false,
        git,
        git_source: Some(Source::Sidebar),
        activity: (row.activity != ActivityState::None)
            .then(|| format!("{:?}", row.activity).to_lowercase()),
        pipeline_stage: row.pipeline_stage.clone(),
        devcontainer: row.devcontainer_status.clone(),
        sessions,
        sessions_source,
        workspace_ahead,
    };
    Some((target, facts, format!("Info: {label}")))
}

/// A fresh ticket for one Info open. The loading shell and its worker carry it,
/// and `apply` only lands a report whose ticket matches the open popup's.
pub(crate) fn next_ticket() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn loading(title: &str, ticket: u64, screen: crate::compositor::Rect) -> DetailOverlay {
    let mut overlay = super::sections(
        title,
        100,
        vec![Section::Heading {
            label: "reading…".into(),
            note: None,
        }],
        Placement::Center,
        screen,
    );
    overlay.info_ticket = Some(ticket);
    overlay
}

pub(crate) fn spawn(
    tx: UnboundedSender<RefreshKind>,
    waker: TerminalWaker,
    cfg: Config,
    target: InfoTarget,
    facts: LiveFacts,
    title: String,
    ticket: u64,
) {
    let config_repo = target
        .worktree
        .clone()
        .or_else(|| (!target.repo_root.is_empty()).then(|| target.repo_root.clone()));
    tokio::task::spawn_blocking(move || {
        let report = build_report(&cfg, target, facts).map_err(|error| format!("{error:#}"));

        if let Err(error) = tx.send(RefreshKind::Info(Box::new(InfoPayload {
            title,
            ticket,
            config_repo,
            report,
        }))) {
            tracing::debug!(target: "thegn::info", %error, "info result receiver is gone");
        }
        if let Err(error) = waker.wake() {
            tracing::debug!(target: "thegn::info", %error, "info result wake failed");
        }
    });
}

pub(crate) fn spawn_config_explain(
    tx: UnboundedSender<RefreshKind>,
    waker: TerminalWaker,
    cfg: Config,
    key: String,
    repo: String,
    request_id: u64,
) {
    tokio::task::spawn_blocking(move || {
        let title = config_explain_title(&key);
        let text = crate::cmd::config::explain_for_ui(
            &cfg,
            &key,
            Path::new(&repo),
            crate::hydrate::config_source_path().unwrap_or_else(Config::path),
        );
        if let Err(error) = tx.send(RefreshKind::ConfigExplain(Box::new(ConfigExplainPayload {
            request_id,
            repo,
            title,
            text,
        }))) {
            tracing::debug!(target: "thegn::info", %error, "config explanation receiver is gone");
        }
        if let Err(error) = waker.wake() {
            tracing::debug!(target: "thegn::info", %error, "config explanation wake failed");
        }
    });
}

fn build_report(
    cfg: &Config,
    mut target: InfoTarget,
    facts: LiveFacts,
) -> anyhow::Result<InfoReport> {
    // One connection for both the target lookup and the report.
    let db = thegn_core::db::Db::open()?;
    if target.repo_root.is_empty() {
        let worktree = target
            .worktree
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Info target has no worktree path"))?;
        target = thegn_core::info_facts::resolve_target(
            &db,
            None,
            Some(&worktree),
            Path::new(&worktree),
        )?;
    }
    crate::cmd::info::gather_with_db(
        cfg,
        Some(crate::hydrate::config_source_path().unwrap_or_else(thegn_core::config::Config::path)),
        &target,
        facts,
        &db,
    )
}

pub(crate) fn apply(
    slot: &mut Option<DetailOverlay>,
    payload: InfoPayload,
    screen: crate::compositor::Rect,
) -> bool {
    let Some(open) = slot.as_ref() else {
        return false;
    };
    if open.title != payload.title || open.info_ticket != Some(payload.ticket) {
        return false;
    }

    let sections = match payload.report {
        Ok(report) => {
            let mut sections = Vec::new();
            for section in info_model::sections(&report) {
                let rows = section
                    .lines
                    .into_iter()
                    .map(|line| {
                        vec![
                            super::Cell::Text(line.label, Tok::Slot(S::Dim)),
                            super::Cell::Text(line.value, line_tone(line.tone)),
                            super::Cell::Text(line.source, Tok::Slot(S::Ghost)),
                        ]
                    })
                    .collect();
                sections.push(Section::Heading {
                    label: section.title,
                    note: None,
                });
                sections.push(Section::Table(TableSection {
                    header: vec![],
                    rows,
                    sel: None,
                }));
            }
            if payload.config_repo.is_some() {
                sections.push(Section::Heading {
                    label: "c: explain a configuration key".into(),
                    note: None,
                });
            }
            sections
        }
        Err(error) => {
            let mut sections = vec![
                Section::Heading {
                    label: "could not build the Info screen".into(),
                    note: None,
                },
                Section::Table(TableSection {
                    header: vec![],
                    rows: vec![vec![super::Cell::Text(
                        info_model::clean(&error, 200),
                        Tok::Slot(S::Text),
                    )]],
                    sel: None,
                }),
            ];
            if payload.config_repo.is_some() {
                sections.push(Section::Heading {
                    label: "c: explain a configuration key".into(),
                    note: None,
                });
            }
            sections
        }
    };
    let mut overlay = super::sections(&payload.title, 100, sections, Placement::Center, screen);
    overlay.info_ticket = Some(payload.ticket);
    *slot = Some(match payload.config_repo {
        Some(repo) => overlay.with_info_repo(repo),
        None => overlay,
    });
    true
}

pub(crate) fn apply_config_explain(
    slot: &mut Option<DetailOverlay>,
    payload: ConfigExplainPayload,
    screen: crate::compositor::Rect,
) -> bool {
    if slot
        .as_ref()
        .is_none_or(|open| open.title() != payload.title)
    {
        return false;
    }
    let sections = vec![Section::Table(TableSection {
        header: vec![],
        rows: payload
            .text
            .lines()
            .map(|line| {
                vec![super::Cell::Text(
                    info_model::clean(line, 240),
                    Tok::Slot(S::Text),
                )]
            })
            .collect(),
        sel: None,
    })];
    *slot = Some(super::sections(
        &payload.title,
        100,
        sections,
        Placement::Center,
        screen,
    ));
    true
}

fn line_tone(tone: Tone) -> Tok {
    match tone {
        Tone::Normal => Tok::Slot(S::Text),
        Tone::Muted => Tok::Slot(S::Ghost),
        Tone::Warn => Tok::Hue(Hue::Amber),
    }
}

#[cfg(test)]
mod config_explain_tests {
    use super::*;

    #[test]
    fn config_explanation_result_is_discarded_after_repository_change() {
        let payload = ConfigExplainPayload {
            request_id: 7,
            repo: "/repo/first".into(),
            title: "Config: theme.accent".into(),
            text: "theme.accent = blue".into(),
        };
        assert!(!config_explain_is_current(
            &payload,
            7,
            Some("/repo/first"),
            Some("/repo/second"),
        ));
        assert!(!config_explain_is_current(
            &payload,
            8,
            Some("/repo/first"),
            Some("/repo/first"),
        ));
        assert!(config_explain_is_current(
            &payload,
            7,
            Some("/repo/first"),
            Some("/repo/first"),
        ));
    }

    #[test]
    fn info_popup_shortcut_requests_a_key_for_its_repository() {
        let mut overlay = loading("Info: project", 1, crate::compositor::Rect::full(120, 40))
            .with_info_repo("/repo/project".into());
        assert_eq!(
            overlay.handle_key(
                &termwiz::input::KeyCode::Char('c'),
                termwiz::input::Modifiers::NONE
            ),
            crate::detail::DetailOutcome::Act(crate::detail::DetailAction::ExplainConfig {
                repo: "/repo/project".into(),
            })
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detail::{DetailContent, SectionsDetail};
    use crate::sidebar::SidebarRow;
    use thegn_core::info_model::{Field, InfoReport};
    use thegn_svc::git::BranchMeta;

    fn report() -> InfoReport {
        InfoReport {
            schema: 1,
            generated_at: 0,
            target: InfoTarget {
                repo_root: "/repo".into(),
                worktree: None,
            },
            workspace: vec![Field::value("name", "name", "app", Source::Sidebar)],
            workspace_stats: vec![],
            worktree: vec![],
            sessions: None,
            settings_scope: "workspace".into(),
            settings: vec![],
            backends: vec![],
            overrides: vec![],
            notes: vec![],
        }
    }

    /// Regression: a sidebar row without a repo root resolved its target on
    /// one connection, dropped it, and opened another for the report.
    #[test]
    fn build_report_resolves_and_gathers_on_one_connection() {
        let _state = crate::testenv::IsolatedState::new();
        let (_dir, root) = crate::cmd::info::seed_worktree_fixture();

        let before = thegn_core::db_open_stats::total_opens();
        let report = build_report(
            &Config::default(),
            InfoTarget {
                repo_root: String::new(),
                worktree: Some(root.clone()),
            },
            LiveFacts::default(),
        )
        .unwrap();
        assert_eq!(report.target.repo_root, root);
        assert_eq!(
            thegn_core::db_open_stats::total_opens() - before,
            1,
            // This exact count relies on nextest running each test in its own process.
            "one Info report must open the state database once"
        );
    }

    #[test]
    fn apply_ignores_other_title_and_replaces_matching_overlay() {
        let screen = crate::compositor::Rect::full(120, 40);
        let mut slot = Some(loading("Info: app", 7, screen));
        assert!(!apply(
            &mut slot,
            InfoPayload {
                title: "Info: other".into(),
                ticket: 7,
                config_repo: None,
                report: Ok(report()),
            },
            screen,
        ));
        assert!(matches!(
            slot.as_ref().unwrap().content,
            DetailContent::Sections(_)
        ));
        assert!(apply(
            &mut slot,
            InfoPayload {
                title: "Info: app".into(),
                ticket: 7,
                config_repo: Some("/repo".into()),
                report: Ok(report()),
            },
            screen,
        ));
        let overlay = slot.unwrap();
        let DetailContent::Sections(SectionsDetail { sections, .. }) = &overlay.content else {
            panic!("expected sections");
        };
        assert_eq!(sections.len(), 3);
        assert!(matches!(sections[0], Section::Heading { .. }));
        assert!(matches!(sections[1], Section::Table(_)));
        assert!(matches!(sections[2], Section::Heading { .. }));
        assert_eq!(overlay.info_repo.as_deref(), Some("/repo"));
    }

    /// THE-3442: titles are not unique, so a slow worker from an earlier open
    /// (A, then Esc) must not replace the report of a later open (B) that shares
    /// its title, whichever worker finishes first.
    #[test]
    fn apply_drops_stale_report_from_earlier_open_with_same_title() {
        let screen = crate::compositor::Rect::full(120, 40);
        let a = next_ticket();
        let b = next_ticket();
        assert_ne!(a, b);
        // A was opened and closed; B is open now, with the same title.
        let mut slot = Some(loading("Info: app", b, screen));
        // B's worker finishes first and lands.
        assert!(apply(
            &mut slot,
            InfoPayload {
                title: "Info: app".into(),
                ticket: b,
                config_repo: None,
                report: Ok(report()),
            },
            screen,
        ));
        // A's late report must not replace B's.
        assert!(!apply(
            &mut slot,
            InfoPayload {
                title: "Info: app".into(),
                ticket: a,
                config_repo: None,
                report: Err("stale A".into()),
            },
            screen,
        ));
        let overlay = slot.unwrap();
        let DetailContent::Sections(SectionsDetail { sections, .. }) = &overlay.content else {
            panic!("expected sections");
        };
        assert!(
            matches!(&sections[0], Section::Heading { label, .. } if label != "could not build the Info screen"),
            "B's report must stay on screen"
        );
        assert_eq!(overlay.info_ticket, Some(b));
    }

    #[test]
    fn apply_renders_error_message() {
        let screen = crate::compositor::Rect::full(120, 40);
        let mut slot = Some(loading("Info: app", 7, screen));
        assert!(apply(
            &mut slot,
            InfoPayload {
                title: "Info: app".into(),
                ticket: 7,
                config_repo: None,
                report: Err("bad config".into()),
            },
            screen,
        ));
        let overlay = slot.unwrap();
        let DetailContent::Sections(SectionsDetail { sections, .. }) = &overlay.content else {
            panic!("expected sections");
        };
        let Section::Table(table) = &sections[1] else {
            panic!("expected error table");
        };
        assert!(
            matches!(&table.rows[0][0], super::super::Cell::Text(text, _) if text == "bad config")
        );
    }

    #[test]
    fn target_for_workspace_counts_visible_siblings() {
        let mut model = FrameModel::default();
        let mut workspace = SidebarRow::base(RowKind::Workspace, 0, "app", "app");
        workspace.worktree_path = Some("/repo".into());
        let mut ahead = SidebarRow::base(RowKind::Worktree, 1, "feat", "app");
        ahead.branch_meta = Some(BranchMeta {
            ahead_base: Some(2),
            ..Default::default()
        });
        let mut clean = SidebarRow::base(RowKind::Worktree, 1, "main", "app");
        clean.branch_meta = Some(BranchMeta {
            ahead_base: Some(0),
            ..Default::default()
        });
        model.sidebar_rows = vec![workspace, ahead, clean];
        let (target, facts, title) = target_for(
            model.sidebar_rows.first(),
            &model,
            None,
            &DaemonSessions::Unknown,
            None,
        )
        .expect("workspace target");
        assert_eq!(target.repo_root, "/repo");
        assert_eq!(facts.workspace_ahead, Some((1, 2)));
        assert_eq!(title, "Info: app");
    }

    /// A visible worktree whose base comparison is unavailable (for example
    /// detached HEAD) has no measured ahead count, so it must not become a
    /// known denominator entry claiming "0 of 1 ahead".
    #[test]
    fn target_for_unmeasured_worktree_reports_ahead_as_not_measured() {
        let mut model = FrameModel::default();
        let mut workspace = SidebarRow::base(RowKind::Workspace, 0, "app", "app");
        workspace.worktree_path = Some("/repo".into());
        let mut unmeasured = SidebarRow::base(RowKind::Worktree, 1, "detached", "app");
        unmeasured.branch_meta = Some(BranchMeta {
            ahead_base: None,
            ..Default::default()
        });
        model.sidebar_rows = vec![workspace, unmeasured];
        let (_, facts, _) = target_for(
            model.sidebar_rows.first(),
            &model,
            None,
            &DaemonSessions::Unknown,
            None,
        )
        .expect("workspace target");
        assert_eq!(facts.workspace_ahead, None);
    }

    /// An unmeasured visible sibling is left out of the denominator instead of
    /// being counted as known with zero worktrees ahead.
    #[test]
    fn target_for_mixed_worktrees_excludes_unmeasured_from_denominator() {
        let mut model = FrameModel::default();
        let mut workspace = SidebarRow::base(RowKind::Workspace, 0, "app", "app");
        workspace.worktree_path = Some("/repo".into());
        let mut unmeasured = SidebarRow::base(RowKind::Worktree, 1, "detached", "app");
        unmeasured.branch_meta = Some(BranchMeta {
            ahead_base: None,
            ..Default::default()
        });
        let mut measured = SidebarRow::base(RowKind::Worktree, 1, "feat", "app");
        measured.branch_meta = Some(BranchMeta {
            ahead_base: Some(1),
            ..Default::default()
        });
        model.sidebar_rows = vec![workspace, unmeasured, measured];
        let (_, facts, _) = target_for(
            model.sidebar_rows.first(),
            &model,
            None,
            &DaemonSessions::Unknown,
            None,
        )
        .expect("workspace target");
        assert_eq!(facts.workspace_ahead, Some((1, 1)));
    }

    /// A collapsed workspace hides its worktree rows; the Info stats must say
    /// the ahead count is not measured, not that 0 of 0 worktrees are ahead.
    #[test]
    fn target_for_collapsed_workspace_does_not_claim_zero_of_zero() {
        let mut model = FrameModel::default();
        let mut workspace = SidebarRow::base(RowKind::Workspace, 0, "app", "app");
        workspace.worktree_path = Some("/repo".into());
        let mut hidden = SidebarRow::base(RowKind::Worktree, 1, "feat", "app");
        hidden.visible = false;
        hidden.branch_meta = Some(BranchMeta {
            ahead_base: Some(2),
            ..Default::default()
        });
        model.sidebar_rows = vec![workspace, hidden];
        let (_, facts, _) = target_for(
            model.sidebar_rows.first(),
            &model,
            None,
            &DaemonSessions::Unknown,
            None,
        )
        .expect("workspace target");
        assert_eq!(facts.workspace_ahead, None);
    }

    #[test]
    fn target_for_folder_is_none() {
        let row = SidebarRow::base(RowKind::Folder, 1, "folder", "app");
        assert!(
            target_for(
                Some(&row),
                &FrameModel::default(),
                None,
                &DaemonSessions::Unknown,
                None,
            )
            .is_none()
        );
    }
}
