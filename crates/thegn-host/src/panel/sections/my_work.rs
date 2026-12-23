//! "My Work" section — the unified, cross-repo, cross-tool actionable feed.
//!
//! Rows are grouped (Review requested · Needs attention · Assigned to me) and
//! within a group sorted by urgency. Each work row carries a `Row` hit; group
//! headers do not, so the live `ui.cursor` walks only actionable rows and the
//! Enter handler can index the same `work::sort_rows` order.

use crate::seg::{Line, seg, sp};
use thegn_core::pipeline_report::{display_cell, display_clip};
use thegn_core::work::{WorkGroup, WorkKind, WorkRow};
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EnterTarget {
    Jump(crate::sidebar::RowTarget),
    PrView {
        owner: String,
        repo: String,
        number: u64,
    },
    Browser(String),
    Nothing,
}

pub(crate) fn enter_target(
    row: &WorkRow,
    groups: &[(String, usize)],
    db: &[crate::sidebar::DbWorktree],
    active_repo_path: Option<&str>,
) -> EnterTarget {
    if let Some(path) = row.worktree_path.as_deref()
        && let Some(target) = crate::nav::worktree_row_target(path, groups, db)
    {
        return EnterTarget::Jump(target);
    }
    if row.kind == WorkKind::Pr
        && row
            .repo_root
            .as_deref()
            .is_some_and(|root| Some(root) == active_repo_path)
        && let Some((owner, repo)) = thegn_core::forge::model::owner_repo_from_url(&row.url)
        && let Ok(number) = row.number.trim_start_matches('#').parse::<u64>()
    {
        return EnterTarget::PrView {
            owner,
            repo,
            number,
        };
    }
    if !row.url.is_empty() {
        EnterTarget::Browser(row.url.clone())
    } else {
        EnterTarget::Nothing
    }
}

use super::{PanelHit, PanelRow, Section, SectionCtx, d, f, g, g2, hint_row, hue, rule, t};

fn provider_sigil(provider: &str) -> &'static str {
    match provider {
        "linear" => "⬡",
        "github" => "⊙",
        "jira" => "⬢",
        _ => "○",
    }
}

fn kind_hue(kind: WorkKind) -> crate::seg::Tok {
    match kind {
        WorkKind::Pr => hue(thegn_core::theme::Hue::Green),
        WorkKind::Issue => hue(thegn_core::theme::Hue::Blue),
        WorkKind::Notification => hue(thegn_core::theme::Hue::Amber),
    }
}

/// The whole feed in display order, before any lane scope. Cursor lookups go
/// through [`visible_rows`], which is what the section renders.
pub fn ordered_rows(panel: &crate::panel::PanelData) -> Vec<WorkRow> {
    let mut rows = panel.my_work.clone();
    thegn_core::work::sort_rows(&mut rows);
    rows
}

/// The rows Mine displays: `ordered_rows` narrowed to the selected pipeline
/// lane. Render, summary and every key handler index this list so the cursor
/// and the acted-on row agree.
pub fn visible_rows(model: &crate::chrome::FrameModel, lane: Option<&str>) -> Vec<WorkRow> {
    let mut rows = ordered_rows(&model.panel);
    if let Some(paths) = super::pipeline::lane_worktree_paths(model, lane) {
        rows.retain(|row| {
            row.worktree_path
                .as_deref()
                .is_some_and(|path| paths.contains(&crate::sidebar_pipeline::path_identity(path)))
                || row.issue_id.as_deref().is_some_and(|issue_id| {
                    lane.is_some_and(|key| {
                        issue_id.eq_ignore_ascii_case(key)
                            || issue_id
                                .rsplit(':')
                                .next()
                                .is_some_and(|issue_key| issue_key.eq_ignore_ascii_case(key))
                    })
                })
        });
    }
    rows
}

pub fn content(ctx: &SectionCtx) -> Vec<PanelRow> {
    let cols = ctx.cols;
    let rows_data = visible_rows(ctx.model, ctx.pipeline_lane.as_deref());
    let shared = thegn_core::issue::ids_shared_across_accounts(
        rows_data
            .iter()
            .filter(|row| row.kind == WorkKind::Issue)
            .filter_map(|row| {
                row.issue_id
                    .as_deref()
                    .map(|id| (id, row.account.as_deref()))
            }),
    );

    if rows_data.is_empty() {
        return empty_rows(ctx);
    }

    let all = crate::panel::scope::mine_all();
    let mut out = Vec::new();
    push_note(&mut out, ctx);
    // The full view leads with a count banner (also makes it visually distinct
    // from the half view, which is otherwise identical at wide column counts).
    if ctx.full() {
        let scope = if all {
            " · all repos"
        } else {
            " · this repo"
        };
        out.push(PanelRow::plain(Line::segs(vec![
            seg(d(), format!("MY WORK — {} items", rows_data.len())),
            seg(g2(), scope.to_string()),
        ])));
        out.push(rule());
    }
    let mut last_group: Option<WorkGroup> = None;

    // The enumerate index doubles as the actionable-row index: every `WorkRow`
    // emits exactly one `Row` hit (group headers carry none), and `ui.cursor`
    // counts only `Row` hits — so `ai` lines up with the cursor.
    for (ai, row) in rows_data.iter().enumerate() {
        // Group header (no hit — skipped by the cursor).
        if last_group != Some(row.group) {
            if last_group.is_some() {
                out.push(PanelRow::plain(Line::Blank));
            }
            out.push(PanelRow::plain(Line::segs(vec![seg(
                d(),
                row.group.label().to_uppercase(),
            )])));
            out.push(rule());
            last_group = Some(row.group);
        }

        // `⊙ acme/widget #42 Title…` — sigil + repo + number + title, plus a
        // ◈ marker when a worktree is already linked.
        let sigil = provider_sigil(&row.provider).to_string();
        let link_mark = if row.is_linked() { "◈ " } else { "" };
        let repo = display_cell(&short_repo(&row.repo));
        let number = display_cell(&row.number);
        let account_tag = super::issues::account_tag(
            row.issue_id
                .as_deref()
                .is_some_and(|id| shared.contains(id)),
            row.account.as_deref(),
        );
        let fixed_prefix_len =
            UnicodeWidthStr::width(sigil.as_str()) + 1 + UnicodeWidthStr::width(link_mark) + 1;
        let title_reserve = if row.title.is_empty() { 0 } else { 1 };
        let labels_budget = cols.saturating_sub(fixed_prefix_len + title_reserve);
        let repo_budget = (cols / 2).min(labels_budget);
        let repo_label = display_clip(&repo, repo_budget.saturating_sub(1));
        let repo_part = if repo_label.is_empty() {
            String::new()
        } else {
            format!("{repo_label} ")
        };
        let number_budget =
            labels_budget.saturating_sub(UnicodeWidthStr::width(repo_part.as_str()));
        let number = display_clip(&number, number_budget);
        let account_budget = number_budget.saturating_sub(UnicodeWidthStr::width(number.as_str()));
        let account_tag = display_clip(&account_tag, account_budget);
        let prefix_len = fixed_prefix_len
            + UnicodeWidthStr::width(repo_part.as_str())
            + UnicodeWidthStr::width(number.as_str())
            + UnicodeWidthStr::width(account_tag.as_str());
        let title = display_clip(&row.title, cols.saturating_sub(prefix_len));

        let mut segs = vec![seg(kind_hue(row.kind), sigil), seg(g(), " ".to_string())];
        if !link_mark.is_empty() {
            segs.push(seg(g2(), link_mark.to_string()));
        }
        if !repo_part.is_empty() {
            segs.push(seg(g2(), repo_part));
        }
        segs.push(seg(d(), number));
        segs.push(seg(g2(), account_tag));
        segs.push(seg(g(), " ".to_string()));
        segs.push(seg(t(), title));

        out.push(PanelRow::plain(Line::segs(segs)).with_hit(PanelHit::Row(Section::Mine, ai)));

        // In the deeper views, add a muted second line with the URL host/repo.
        if ctx.deep() && !row.url.is_empty() {
            out.push(PanelRow::plain(Line::segs(vec![
                sp(2),
                seg(f(), display_clip(&row.url, cols.saturating_sub(2))),
            ])));
        }
    }

    out.push(hint_row(&[
        ("↵", "go"),
        ("s", "start"),
        ("b", "branch"),
        ("o", "browser"),
        ("a", if all { "this repo" } else { "all repos" }),
        ("R", "refresh"),
    ]));
    out
}

/// Drop the leading `owner/` of `owner/repo` in tight widths.
fn short_repo(repo: &str) -> String {
    repo.rsplit('/').next().unwrap_or(repo).to_string()
}

/// Surface the aggregator's note (e.g. "no `origin` remote — PR search needs
/// it for repo scope") so a degraded fetch never looks like a clean feed.
fn push_note(out: &mut Vec<PanelRow>, ctx: &SectionCtx) {
    let note = &ctx.model.panel.my_work_note;
    if note.is_empty() {
        return;
    }
    for part in note.split(" · ") {
        out.push(PanelRow::plain(Line::segs(vec![
            seg(hue(thegn_core::theme::Hue::Amber), "⚠ ".to_string()),
            seg(g2(), display_clip(part, ctx.cols.saturating_sub(2))),
        ])));
    }
}

fn empty_rows(ctx: &SectionCtx) -> Vec<PanelRow> {
    let mut rows = Vec::new();
    push_note(&mut rows, ctx);
    rows.push(PanelRow::plain(Line::segs(vec![seg(
        g2(),
        "Nothing waiting on you.".to_string(),
    )])));
    rows.push(PanelRow::plain(Line::Blank));
    if ctx.deep() {
        let where_ = if crate::panel::scope::mine_all() {
            "PRs across every repo show up here."
        } else {
            "PRs for this repo show up here (a = all repos)."
        };
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            g2(),
            "Assigned issues, review requests, and your open ".to_string(),
        )])));
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            g2(),
            where_.to_string(),
        )])));
        rows.push(PanelRow::plain(Line::Blank));
    }
    if ctx.full() {
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            g2(),
            "Press R to refresh the feed.".to_string(),
        )])));
    }
    rows.push(PanelRow::plain(Line::segs(vec![
        seg(g2(), "Configure ".to_string()),
        seg(f(), "[issues] providers".to_string()),
        seg(g2(), " and authenticate ".to_string()),
        seg(f(), "gh".to_string()),
        seg(g2(), ".".to_string()),
    ])));
    rows
}

#[cfg(test)]
mod spec {
    use super::*;
    use crate::panel::PanelData;

    fn row(group: WorkGroup, number: &str, urgency: u8) -> WorkRow {
        WorkRow {
            group,
            number: number.into(),
            urgency,
            title: "t".into(),
            provider: "github".into(),
            ..Default::default()
        }
    }

    #[test]
    fn ordered_rows_sorts_by_group_then_urgency() {
        let panel = PanelData {
            my_work: vec![
                row(WorkGroup::Assigned, "ABC-2", 1),
                row(WorkGroup::ReviewRequested, "#9", 5),
                row(WorkGroup::Assigned, "ABC-1", 9),
            ],
            ..Default::default()
        };
        let ordered = ordered_rows(&panel);
        assert_eq!(ordered[0].group, WorkGroup::ReviewRequested);
        assert_eq!(ordered[1].number, "ABC-1"); // higher urgency first within group
    }

    #[test]
    fn visible_rows_narrows_to_the_selected_lane() {
        let mut model = crate::chrome::FrameModel::default();
        let mut a = row(WorkGroup::Assigned, "ABC-1", 9);
        a.worktree_path = Some("/wt/a".into());
        let mut b = row(WorkGroup::Assigned, "ABC-2", 1);
        b.worktree_path = Some("/wt/b".into());
        model.panel.my_work = vec![a, b];
        model.dispatches.rows = vec![thegn_core::issue::AgentDispatch {
            id: 1,
            issue_id: "THE-ISO-1".into(),
            worktree_path: "/wt/b".into(),
            agent_name: "worker".into(),
            dispatched_at_ms: 1_000,
            status: thegn_core::issue::AgentDispatchStatus::Running,
            stage: Some("code".into()),
            parent_id: None,
            session_id: None,
            artifact_path: None,
            note: None,
            chunk_path: None,
            report: None,
            exit_code: None,
            exited_at_ms: None,
        }];
        model.dispatches.lanes = crate::sidebar_pipeline::lanes(&model.dispatches.rows);
        let numbers = |rows: Vec<WorkRow>| rows.into_iter().map(|r| r.number).collect::<Vec<_>>();

        assert_eq!(numbers(visible_rows(&model, None)), ["ABC-1", "ABC-2"]);
        assert_eq!(numbers(visible_rows(&model, Some("THE-ISO-1"))), ["ABC-2"]);

        let ui = crate::panel::PanelUi::default();
        let rendered = format!(
            "{:?}",
            content(&SectionCtx {
                model: &model,
                ui: &ui,
                pipeline_lane: Some("THE-ISO-1".into()),
                cols: 80,
                rows: 30,
            })
        );
        assert!(rendered.contains("ABC-2"));
        assert!(!rendered.contains("ABC-1"));
    }

    #[test]
    fn truncate_replaces_terminal_and_format_controls_before_cutting() {
        let rendered = display_clip("ok\r\nforged\u{202e}\u{200b}", 40);
        assert!(
            !rendered
                .chars()
                .any(|ch| matches!(ch, '\r' | '\n' | '\u{202e}' | '\u{200b}'))
        );
        assert!(rendered.contains('\u{fffd}'));
    }

    #[test]
    fn content_replaces_hostile_work_row_cells() {
        let mut work = row(WorkGroup::Assigned, "#1\n", 1);
        work.title = "a\r\nb\x1b]52;c;QQ==\x07".into();
        work.repo = "o/r\r".into();
        work.url = "https://example.test/a\n".into();
        let model = crate::chrome::FrameModel {
            panel: PanelData {
                my_work: vec![work],
                ..Default::default()
            },
            ..Default::default()
        };
        let ui = crate::panel::PanelUi {
            open: Section::Mine,
            width: crate::layout::PanelWidth::Half,
            ..Default::default()
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 75,
            rows: 32,
        };
        let text = content(&ctx)
            .iter()
            .filter_map(|row| match &row.line {
                Line::Segs(segs) => {
                    Some(segs.iter().map(|seg| seg.text.clone()).collect::<String>())
                }
                _ => None,
            })
            .collect::<String>();
        assert!(
            !text
                .chars()
                .any(|ch| matches!(ch, '\r' | '\n' | '\x1b' | '\x07')),
            "{text:?}"
        );
        assert!(
            text.contains('\u{fffd}'),
            "hostile cells are visibly replaced: {text:?}"
        );
    }

    #[test]
    fn content_clips_long_repo_and_keeps_title_within_panel_width() {
        let mut work = row(WorkGroup::Assigned, "#1", 1);
        work.repo = format!("owner/{}", "r".repeat(120));
        work.title = "A title that should remain visible".into();
        let model = crate::chrome::FrameModel {
            panel: PanelData {
                my_work: vec![work],
                ..Default::default()
            },
            ..Default::default()
        };
        let ui = crate::panel::PanelUi {
            open: Section::Mine,
            width: crate::layout::PanelWidth::Half,
            ..Default::default()
        };
        let cols = 40;
        let rows = content(&SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols,
            rows: 24,
        });
        let rendered = rows
            .iter()
            .filter(|row| row.hit == Some(PanelHit::Row(Section::Mine, 0)))
            .flat_map(|row| match &row.line {
                Line::Segs(segs) => segs.iter().map(|seg| seg.text.as_str()).collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .collect::<Vec<_>>()
            .join("");

        assert!(rendered.contains('…'), "{rendered:?}");
        assert!(rendered.contains("A title"), "{rendered:?}");
        assert!(
            UnicodeWidthStr::width(rendered.as_str()) <= cols,
            "{rendered:?}"
        );

        let mut narrow = row(WorkGroup::Assigned, "#1234567", 1);
        narrow.repo = format!("owner/{}", "r".repeat(120));
        narrow.title = "Narrow title".into();
        narrow.issue_id = Some("linear:THE-1".into());
        narrow.account = Some("build-host-1".into());
        let mut narrow_duplicate = narrow.clone();
        narrow_duplicate.account = Some("example-host".into());
        let narrow_model = crate::chrome::FrameModel {
            panel: PanelData {
                my_work: vec![narrow, narrow_duplicate],
                ..Default::default()
            },
            ..Default::default()
        };
        let narrow_rows = content(&SectionCtx {
            pipeline_lane: None,
            model: &narrow_model,
            ui: &ui,
            cols: 20,
            rows: 24,
        });
        let narrow_rendered = narrow_rows
            .iter()
            .find(|row| row.hit == Some(PanelHit::Row(Section::Mine, 0)))
            .and_then(|row| match &row.line {
                Line::Segs(segs) => {
                    Some(segs.iter().map(|seg| seg.text.as_str()).collect::<String>())
                }
                _ => None,
            })
            .expect("the narrow My Work row is rendered");
        assert!(
            UnicodeWidthStr::width(narrow_rendered.as_str()) <= 20,
            "{narrow_rendered:?}"
        );
        assert!(narrow_rendered.ends_with('…'), "{narrow_rendered:?}");

        let mut tagged = row(WorkGroup::Assigned, "#1234567", 1);
        tagged.repo.clear();
        tagged.title = "Tagged title".into();
        tagged.issue_id = Some("linear:THE-2".into());
        tagged.account = Some("build-host-1".into());
        let mut tagged_duplicate = tagged.clone();
        tagged_duplicate.account = Some("example-host".into());
        let tagged_model = crate::chrome::FrameModel {
            panel: PanelData {
                my_work: vec![tagged, tagged_duplicate],
                ..Default::default()
            },
            ..Default::default()
        };
        let tagged_rows = content(&SectionCtx {
            pipeline_lane: None,
            model: &tagged_model,
            ui: &ui,
            cols: 20,
            rows: 24,
        });
        let tagged_rendered = tagged_rows
            .iter()
            .find(|row| row.hit == Some(PanelHit::Row(Section::Mine, 0)))
            .and_then(|row| match &row.line {
                Line::Segs(segs) => {
                    Some(segs.iter().map(|seg| seg.text.as_str()).collect::<String>())
                }
                _ => None,
            })
            .expect("the tagged My Work row is rendered");
        assert!(tagged_rendered.contains("(build…"), "{tagged_rendered:?}");
        assert!(
            UnicodeWidthStr::width(tagged_rendered.as_str()) <= 20,
            "{tagged_rendered:?}"
        );
    }

    #[test]
    fn account_tag_distinguishes_same_key_rows() {
        let shared = |account: &str| WorkRow {
            kind: WorkKind::Issue,
            group: WorkGroup::Assigned,
            number: "ENG-1".into(),
            issue_id: Some("linear:ENG-1".into()),
            account: Some(account.into()),
            ..Default::default()
        };
        let model = crate::chrome::FrameModel {
            panel: PanelData {
                my_work: vec![shared("work"), shared("home")],
                ..Default::default()
            },
            ..Default::default()
        };
        let ui = crate::panel::PanelUi {
            open: Section::Mine,
            width: crate::layout::PanelWidth::Half,
            ..Default::default()
        };
        let rows = content(&SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 75,
            rows: 24,
        });
        let rendered = rows
            .iter()
            .filter_map(|row| match &row.line {
                Line::Segs(segs) => {
                    Some(segs.iter().map(|seg| seg.text.as_str()).collect::<String>())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("(work)"), "{rendered}");
        assert!(rendered.contains("(home)"), "{rendered}");

        let single = crate::chrome::FrameModel {
            panel: PanelData {
                my_work: vec![shared("work")],
                ..Default::default()
            },
            ..Default::default()
        };
        let rows = content(&SectionCtx {
            pipeline_lane: None,
            model: &single,
            ui: &ui,
            cols: 75,
            rows: 24,
        });
        let rendered = rows
            .iter()
            .filter_map(|row| match &row.line {
                Line::Segs(segs) => {
                    Some(segs.iter().map(|seg| seg.text.as_str()).collect::<String>())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!rendered.contains("(work)"), "{rendered}");
    }

    #[test]
    fn issue_scope_notice_has_its_own_line_after_pr_warning() {
        for pr_note in [
            "no `origin` remote — PR search needs it for repo scope (a = all repos)",
            "PR search failed: unavailable",
        ] {
            let model = crate::chrome::FrameModel {
                panel: PanelData {
                    my_work_note: format!(
                        "{pr_note} · issues from all accounts · set [issues] accounts in .thegn.toml"
                    ),
                    ..Default::default()
                },
                ..Default::default()
            };
            let ui = crate::panel::PanelUi {
                open: Section::Mine,
                width: crate::layout::PanelWidth::Half,
                ..Default::default()
            };
            let rows = content(&SectionCtx {
                pipeline_lane: None,
                model: &model,
                ui: &ui,
                cols: 75,
                rows: 24,
            });
            let lines = rows
                .iter()
                .filter_map(|row| match &row.line {
                    Line::Segs(segs) => Some(
                        segs.iter()
                            .map(|segment| segment.text.as_str())
                            .collect::<String>(),
                    ),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let pr_fragment = if pr_note.starts_with("no `origin`") {
                "no `origin` remote"
            } else {
                "PR search failed"
            };
            assert!(
                lines.iter().any(|line| line.contains(pr_fragment)),
                "{lines:?}"
            );
            assert!(
                lines.iter().any(|line| line.contains("[issues] accounts")),
                "{lines:?}"
            );
            let pr_line = lines
                .iter()
                .position(|line| line.contains(pr_fragment))
                .unwrap();
            let issue_line = lines
                .iter()
                .position(|line| line.contains("[issues] accounts"))
                .unwrap();
            assert!(pr_line < issue_line, "{lines:?}");
        }
    }

    fn row_texts(model: &crate::chrome::FrameModel, cols: usize) -> Vec<(String, usize)> {
        let ui = crate::panel::PanelUi {
            open: Section::Mine,
            width: crate::layout::PanelWidth::Normal,
            ..Default::default()
        };
        content(&SectionCtx {
            pipeline_lane: None,
            model,
            ui: &ui,
            cols,
            rows: 24,
        })
        .into_iter()
        .filter(|row| matches!(row.hit, Some(PanelHit::Row(Section::Mine, _))))
        .filter_map(|row| match row.line {
            Line::Segs(segs) => Some((
                segs.iter().map(|s| s.text.as_str()).collect::<String>(),
                crate::seg::seg_width(&segs),
            )),
            _ => None,
        })
        .collect()
    }

    #[test]
    fn linked_row_title_budget_counts_cells_not_bytes() {
        // `⊙ ◈ #1 abcdef` is exactly 13 cells; the `◈` marker is 3 bytes but
        // one cell, so the title must not be clipped.
        let mut work = row(WorkGroup::Assigned, "#1", 1);
        work.title = "abcdef".into();
        work.worktree_path = Some("/wt".into());
        let model = crate::chrome::FrameModel {
            panel: PanelData {
                my_work: vec![work],
                ..Default::default()
            },
            ..Default::default()
        };
        let rows = row_texts(&model, 13);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].0.ends_with("abcdef"), "{:?}", rows[0]);
        assert_eq!(rows[0].1, 13);
    }

    #[test]
    fn wide_repo_and_key_never_push_the_row_past_cols() {
        let mut work = row(WorkGroup::Assigned, "#課題", 1);
        work.repo = "acme/倉庫倉庫".into();
        work.title = "a long title that must be clipped to fit".into();
        let model = crate::chrome::FrameModel {
            panel: PanelData {
                my_work: vec![work],
                ..Default::default()
            },
            ..Default::default()
        };
        let rows = row_texts(&model, 30);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].1 <= 30, "{:?}", rows[0]);
    }

    #[test]
    fn mine_enter_on_a_linked_row_jumps() {
        let row = WorkRow {
            worktree_path: Some("/wt".into()),
            ..Default::default()
        };
        assert_eq!(
            enter_target(&row, &[("/wt".into(), 1)], &[], None),
            EnterTarget::Jump(crate::sidebar::RowTarget::Tab(0, 1))
        );
    }

    #[test]
    fn mine_enter_on_a_same_repo_pr_opens_the_pr_view() {
        let row = WorkRow {
            kind: WorkKind::Pr,
            repo_root: Some("/repo".into()),
            number: "#12".into(),
            url: "https://github.com/acme/widget/pull/12".into(),
            ..Default::default()
        };
        assert_eq!(
            enter_target(&row, &[], &[], Some("/repo")),
            EnterTarget::PrView {
                owner: "acme".into(),
                repo: "widget".into(),
                number: 12
            }
        );
    }

    #[test]
    fn mine_enter_on_a_foreign_pr_opens_the_browser() {
        let row = WorkRow {
            kind: WorkKind::Pr,
            repo_root: Some("/other".into()),
            number: "#12".into(),
            url: "https://github.com/acme/widget/pull/12".into(),
            ..Default::default()
        };
        assert_eq!(
            enter_target(&row, &[], &[], Some("/repo")),
            EnterTarget::Browser(row.url)
        );
    }
}
