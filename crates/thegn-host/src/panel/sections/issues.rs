//! Issues section — browse tracked issues from Linear / GitHub / Jira.
//!
//! Three view widths:
//!   Normal (39 cols): compact one-liners, status glyph + number + title.
//!   Half   (75 cols): two-line rows with priority/labels/assignee.
//!   Full   (150 cols): left list + right detail panel side-by-side.

use thegn_core::issue::{Issue, IssuePriority, IssueStatus};
use thegn_core::pipeline_report::{display_cell, display_clip};
use thegn_core::theme::Hue;
use unicode_width::UnicodeWidthStr;

use crate::panel::gitui::DocLoad;
use crate::seg::{Line, Seg, seg, sp};

use super::{
    PanelHit, PanelRow, Section, SectionCtx, d, f, g, g2, g3, hint_row, hue, list_detail, rule, t,
};

pub(super) fn account_tag(shared: bool, account: Option<&str>) -> String {
    if shared {
        format!(
            " ({})",
            account
                .map(|account| display_clip(account, 16))
                .unwrap_or_else(|| "?".to_string())
        )
    } else {
        String::new()
    }
}

// ---- status colour mapping --------------------------------------------------

fn status_hue(s: IssueStatus) -> crate::seg::Tok {
    match s {
        IssueStatus::InProgress => hue(Hue::Amber),
        IssueStatus::Todo => hue(Hue::Blue),
        IssueStatus::Backlog => g2(),
        IssueStatus::Done => hue(Hue::Green),
        IssueStatus::Cancelled => g3(),
    }
}

fn status_segment(issue: &Issue) -> Seg {
    if issue.blocked_by.is_empty() {
        seg(status_hue(issue.status), issue.status.glyph().to_string())
    } else {
        seg(hue(Hue::Red), "⊘")
    }
}

fn priority_hue(p: IssuePriority) -> crate::seg::Tok {
    match p {
        IssuePriority::Urgent => hue(Hue::Red),
        IssuePriority::High => hue(Hue::Amber),
        IssuePriority::Medium => hue(Hue::Blue),
        IssuePriority::Low => g(),
        IssuePriority::None => g3(),
    }
}

fn provider_sigil(provider: &str) -> &'static str {
    match provider {
        "linear" => "⬡",
        "github" => "⊙",
        "jira" => "⬢",
        _ => "○",
    }
}

// ---- sorted + filtered issue list ------------------------------------------

/// The team key of an issue number: `THE` for `THE-2748`. `None` for numbers
/// without a `<KEY>-<digits>` shape (GitHub's `#42`), which no team scope hides.
pub(crate) fn team_key(number: &str) -> Option<&str> {
    let (key, n) = number.rsplit_once('-')?;
    (!key.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then_some(key)
}

/// Every team key present in the loaded issues, commonest first.
pub(crate) fn team_keys(data: &crate::panel::PanelData) -> Vec<String> {
    let mut counts: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for issue in &data.tracker_issues {
        if let Some(key) = team_key(&issue.number) {
            *counts.entry(key).or_default() += 1;
        }
    }
    let mut keys: Vec<(&str, usize)> = counts.into_iter().collect();
    keys.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    keys.into_iter().map(|(key, _)| key.to_string()).collect()
}

/// The team scope in force: the explicit `T` choice, else the active
/// worktree's linked-issue team, else the commonest team. `None` = unscoped
/// (explicitly, or because only one team is present).
pub(crate) fn effective_team(
    data: &crate::panel::PanelData,
    ui: &crate::panel::PanelUi,
) -> Option<String> {
    match ui.issues_team.as_deref() {
        Some("") => return None,
        Some(key) => return Some(key.to_string()),
        None => {}
    }
    let keys = team_keys(data);
    if keys.len() < 2 {
        return None;
    }
    data.tracker_links
        .iter()
        .find_map(|id| {
            let number = id.split_once(':').map_or(id.as_str(), |(_, n)| n);
            team_key(number).filter(|k| keys.iter().any(|x| x == k))
        })
        .map(str::to_string)
        .or_else(|| keys.into_iter().next())
}

/// The scope `T` switches to: the next team key, then "all teams" (`""`).
pub(crate) fn next_team_scope(
    data: &crate::panel::PanelData,
    ui: &crate::panel::PanelUi,
) -> String {
    let mut order = team_keys(data);
    order.push(String::new());
    let current = effective_team(data, ui).unwrap_or_default();
    match order.iter().position(|key| *key == current) {
        Some(i) => order[(i + 1) % order.len()].clone(),
        None => order[0].clone(),
    }
}

/// Returns issues sorted by priority (Urgent first, Done/Cancelled last) and
/// filtered by the active text query, project filter and team scope (`None` =
/// every team). Shared by the render path and the Issues action-key handlers
/// (`handlers::tracker`) so a cursor index means the same row in both.
pub(crate) fn sorted_filtered_issues_scoped<'a>(
    data: &'a crate::panel::PanelData,
    query: &str,
    project: Option<&(String, String)>,
    team: Option<&str>,
) -> Vec<&'a Issue> {
    let query = query.to_lowercase();
    let mut list: Vec<&Issue> = data
        .tracker_issues
        .iter()
        .filter(|i| {
            if !query.is_empty() {
                let haystack = format!("{} {}", i.number, i.title).to_lowercase();
                if !haystack.contains(&query) {
                    return false;
                }
            }
            if let Some((account, pid)) = project
                && (i.provider != "kaneo"
                    || i.account.as_deref() != Some(account.as_str())
                    || !i.project_ids.iter().any(|p| p == pid))
            {
                return false;
            }
            if let Some(team) = team
                && let Some(key) = team_key(&i.number)
                && key != team
            {
                return false;
            }
            true
        })
        .collect();

    list.sort_by_key(|i| {
        // Active issues sort by priority descending; done/cancelled float to bottom.
        let terminal = matches!(i.status, IssueStatus::Done | IssueStatus::Cancelled);
        (terminal, i.priority) // (bool, IssuePriority) — IssuePriority derives Ord
    });
    list
}

pub(crate) fn issue_at_cursor<'a>(
    panel: &'a crate::panel::PanelData,
    ui: &crate::panel::PanelUi,
) -> Option<&'a Issue> {
    sorted_filtered_issues_scoped(
        panel,
        &ui.issues_filter,
        ui.issues_project_filter.as_ref(),
        effective_team(panel, ui).as_deref(),
    )
    .into_iter()
    .nth(ui.cursor)
}

pub(super) fn sorted_issues<'a>(ctx: &'a SectionCtx) -> Vec<&'a Issue> {
    sorted_filtered_issues_scoped(
        &ctx.model.panel,
        &ctx.ui.issues_filter,
        ctx.ui.issues_project_filter.as_ref(),
        effective_team(&ctx.model.panel, ctx.ui).as_deref(),
    )
}

// ---- main entry point -------------------------------------------------------

pub fn content(ctx: &SectionCtx) -> Vec<PanelRow> {
    if let Some(id) = ctx.ui.issues_detail.as_deref() {
        let load = ctx.ui.issues_detail_loaded.as_ref().filter(|l| l.id == id);
        let fetched = load.and_then(|l| l.detail.as_ref().ok());
        let cached = ctx
            .model
            .panel
            .tracker_issues
            .iter()
            .find(|i| i.id == id && i.account == ctx.ui.issues_detail_account);
        if let Some(issue) = fetched.map(|d| &d.issue).or(cached) {
            return detail_page(ctx, issue, load);
        }
    }
    if ctx.full() {
        full_view(ctx)
    } else if ctx.deep() {
        half_view(ctx)
    } else {
        normal_view(ctx)
    }
}

// ---- Normal view (39 cols) --------------------------------------------------

fn normal_view(ctx: &SectionCtx) -> Vec<PanelRow> {
    let cols = ctx.cols;
    let issues = sorted_issues(ctx);

    if issues.is_empty() {
        return empty_rows(
            ctx.model.panel.issues_configured,
            &ctx.model.panel.tracker_load,
            !ctx.model.panel.tracker_issues.is_empty(),
        );
    }

    let mut rows = Vec::new();
    if !ctx.model.panel.tracker_partial.is_empty() {
        let accounts = ctx
            .model
            .panel
            .tracker_partial
            .iter()
            .map(|partial| display_cell(&partial.account))
            .collect::<Vec<_>>()
            .join(", ");
        let rows_label = if ctx
            .model
            .panel
            .tracker_partial
            .iter()
            .all(|partial| partial.showing_last_good == Some(true))
        {
            "showing the last complete list"
        } else if ctx
            .model
            .panel
            .tracker_partial
            .iter()
            .all(|partial| partial.showing_last_good == Some(false))
        {
            "showing the partial list"
        } else {
            "showing cached rows"
        };
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            hue(Hue::Amber),
            display_clip(&format!("partial results: {accounts} — {rows_label}"), cols),
        )])));
    }
    let cursor = ctx.ui.cursor;
    let data = &ctx.model.panel;
    let scope = team_tag(data, ctx.ui);
    if !scope.is_empty() {
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            g2(),
            format!("scope{scope} · T switches"),
        )])));
    }
    let shared = thegn_core::issue::ids_shared_across_accounts(
        data.tracker_issues
            .iter()
            .map(|issue| (issue.id.as_str(), issue.account.as_deref())),
    );

    for (i, issue) in issues.iter().enumerate() {
        let linked = linked_for_identity(data, issue);
        let selected = i == cursor;

        // Compact: `● ABC-123 Title…` (⊘ when blocked)
        let link_mark = if linked { "◈ " } else { "" };
        // Budget: 1 glyph + 1 space + number + 1 space + title
        let number_part = display_cell(&issue.number);
        let number_width = UnicodeWidthStr::width(number_part.as_str());
        let account_tag = account_tag(shared.contains(issue.id.as_str()), issue.account.as_deref());
        let account_width = UnicodeWidthStr::width(account_tag.as_str());
        let project_tag = (issue.provider == "kaneo")
            .then(|| issue.project_ids.first())
            .flatten()
            .map(|project| format!(" [{}]", display_clip(project, 12)))
            .unwrap_or_default();
        let project_width = UnicodeWidthStr::width(project_tag.as_str());
        let budget = cols
            .saturating_sub(1) // glyph
            .saturating_sub(1) // space
            .saturating_sub(number_width)
            .saturating_sub(account_width)
            .saturating_sub(project_width)
            .saturating_sub(1) // space
            .saturating_sub(UnicodeWidthStr::width(link_mark));
        let title = display_clip(&issue.title, budget);

        let row = PanelRow::plain(Line::segs(vec![
            status_segment(issue),
            seg(g(), " "),
            seg(g2(), link_mark.to_string()),
            seg(d(), number_part.clone()),
            seg(g2(), account_tag),
            seg(g(), " "),
            seg(t(), title),
            seg(g2(), project_tag),
        ]))
        .with_hit(PanelHit::Row(Section::Issues, i));

        let row = if selected {
            row.with_bg(crate::seg::Tok::SelAccent)
        } else {
            row
        };
        rows.push(row);
    }
    // No `T team` here: the scope row above advertises `T` exactly when there
    // are two or more teams to switch between, and the full set would
    // overflow the 60-column view. Labels match the statusbar table.
    rows.push(hint_row(&[
        ("p", "project/board"),
        ("n", "new task"),
        ("c", "comment"),
        ("L", "label"),
        ("m", "move"),
    ]));
    // `s start` made the row wider than the 60-column view: wrap `b branch`.
    rows.push(hint_row(&[
        ("↵", "details"),
        ("s", "start"),
        ("l", "link"),
        ("o", "browser"),
        ("a", "assign me"),
    ]));
    rows.push(hint_row(&[("b", "branch")]));
    rows
}

// ---- Half view (75 cols) ----------------------------------------------------

fn half_view(ctx: &SectionCtx) -> Vec<PanelRow> {
    let cols = ctx.cols;
    let issues = sorted_issues(ctx);

    if issues.is_empty() {
        return empty_rows(
            ctx.model.panel.issues_configured,
            &ctx.model.panel.tracker_load,
            !ctx.model.panel.tracker_issues.is_empty(),
        );
    }

    let mut rows = Vec::new();
    if !ctx.model.panel.tracker_partial.is_empty() {
        let accounts = ctx
            .model
            .panel
            .tracker_partial
            .iter()
            .map(|partial| display_cell(&partial.account))
            .collect::<Vec<_>>()
            .join(", ");
        let rows_label = if ctx
            .model
            .panel
            .tracker_partial
            .iter()
            .all(|partial| partial.showing_last_good == Some(true))
        {
            "showing the last complete list"
        } else if ctx
            .model
            .panel
            .tracker_partial
            .iter()
            .all(|partial| partial.showing_last_good == Some(false))
        {
            "showing the partial list"
        } else {
            "showing cached rows"
        };
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            hue(Hue::Amber),
            display_clip(&format!("partial results: {accounts} — {rows_label}"), cols),
        )])));
    }
    let cursor = ctx.ui.cursor;
    let data = &ctx.model.panel;
    let shared = thegn_core::issue::ids_shared_across_accounts(
        data.tracker_issues
            .iter()
            .map(|issue| (issue.id.as_str(), issue.account.as_deref())),
    );

    for (i, issue) in issues.iter().enumerate() {
        let linked = linked_for_identity(data, issue);
        let selected = i == cursor;

        // Line 1: status glyph (⊘ if blocked) + number + title
        let blocked = !issue.blocked_by.is_empty();
        let account_tag = account_tag(shared.contains(issue.id.as_str()), issue.account.as_deref());
        let account_width = UnicodeWidthStr::width(account_tag.as_str());
        let linked_str = if linked { " ◈" } else { "" };
        let number = display_clip(&issue.number, cols.saturating_sub(account_width + 3));
        let title_budget = cols.saturating_sub(
            UnicodeWidthStr::width(number.as_str())
                + account_width
                + UnicodeWidthStr::width(linked_str)
                + 3,
        );
        let title = display_clip(&issue.title, title_budget);

        let line1 = Line::segs(vec![
            seg(
                if blocked {
                    hue(thegn_core::theme::Hue::Red)
                } else {
                    status_hue(issue.status)
                },
                if blocked {
                    "⊘".to_string()
                } else {
                    issue.status.glyph().to_string()
                },
            ),
            seg(g(), " "),
            seg(d(), number),
            seg(g2(), account_tag),
            seg(g2(), linked_str.to_string()),
            seg(g(), " "),
            seg(t(), title),
        ]);

        // Line 2: priority + labels + assignee (muted)
        let mut meta: Vec<Seg> = vec![
            sp(2),
            seg(
                priority_hue(issue.priority),
                issue.priority.label().to_string(),
            ),
        ];
        if !issue.labels.is_empty() {
            meta.push(seg(g2(), "  ".to_string()));
            let labels_str = issue
                .labels
                .iter()
                .take(3)
                .map(|label| display_cell(label))
                .collect::<Vec<_>>()
                .join(" · ");
            meta.push(seg(f(), labels_str));
        }
        if let Some(assignee) = issue.assignees.first() {
            let a_str = format!("  @{}", display_clip(assignee, 16));
            meta.push(seg(g2(), a_str));
        }
        let line2 = Line::segs(meta);

        let bg = if selected {
            Some(crate::seg::Tok::SelAccent)
        } else {
            None
        };

        rows.push(PanelRow {
            line: line1,
            bg,
            hit: Some(PanelHit::Row(Section::Issues, i)),
        });
        rows.push(PanelRow {
            line: line2,
            bg: None,
            hit: None,
        });
    }
    // The full set is wider than the 75-column view: wrap by priority, the
    // essential keys first.
    rows.push(hint_row(&[
        ("↵", "details"),
        ("l", "link"),
        ("T", "team"),
        ("o", "browser"),
        ("a", "assign me"),
    ]));
    rows.push(hint_row(&[
        ("s", "start"),
        ("b", "branch"),
        ("D", "dispatch"),
        ("r", "refresh"),
    ]));
    rows
}

// ---- Full view (150 cols) ---------------------------------------------------

fn full_view(ctx: &SectionCtx) -> Vec<PanelRow> {
    let data = &ctx.model.panel;
    let cols = ctx.cols;
    let mut rows = Vec::new();
    let issues = sorted_issues(ctx);
    // Header bar
    let provider_label = if !data.issues_configured {
        "no issue tracker configured".to_string()
    } else if data.tracker_issues.is_empty() {
        match &data.tracker_load {
            DocLoad::Pending => "loading issues…".to_string(),
            DocLoad::Ready => "no open issues".to_string(),
            DocLoad::Failed(error) => format!("issue tracker unavailable: {error}"),
        }
    } else {
        // Distinct providers, in first-seen order, so an aggregated Linear+Jira
        // list reads as "⬡ ⬢ linear+jira" rather than just the first one.
        let mut providers: Vec<&str> = Vec::new();
        for i in &data.tracker_issues {
            if !providers.contains(&i.provider.as_str()) {
                providers.push(i.provider.as_str());
            }
        }
        let sigils: String = providers
            .iter()
            .map(|p| provider_sigil(p))
            .collect::<Vec<_>>()
            .join(" ");
        let names = providers.join("+");
        let open = issues.iter().filter(|i| i.status.is_active()).count();
        let total = issues.len();
        let filter_tag = ctx
            .ui
            .issues_project_filter
            .as_ref()
            .map(|(account, project)| format!(" [{account}/{project}]"))
            .unwrap_or_default();
        let filter_tag = format!("{filter_tag}{}", team_tag(&ctx.model.panel, ctx.ui));
        format!("{sigils} {names}  {open} open / {total}{filter_tag}")
    };
    let provider_label = if data.tracker_partial.is_empty() {
        provider_label
    } else {
        let accounts = data
            .tracker_partial
            .iter()
            .map(|partial| display_cell(&partial.account))
            .collect::<Vec<_>>()
            .join(", ");
        format!("{provider_label}  partial: {accounts}")
    };

    rows.push(PanelRow::plain(Line::segs(vec![
        seg(d(), "ISSUES".to_string()),
        seg(g2(), format!("  {}", display_cell(&provider_label))),
    ])));
    rows.push(rule());

    if issues.is_empty() {
        rows.extend(empty_rows(
            data.issues_configured,
            &data.tracker_load,
            !data.tracker_issues.is_empty(),
        ));
        return rows;
    }

    let cursor = ctx.ui.cursor;
    let list_w = (cols / 3).max(30);
    let detail_w = cols.saturating_sub(list_w + 2);
    let shared = thegn_core::issue::ids_shared_across_accounts(
        data.tracker_issues
            .iter()
            .map(|issue| (issue.id.as_str(), issue.account.as_deref())),
    );

    // Build left column (issue list).
    let list_rows: Vec<(Vec<Seg>, Option<usize>)> = issues
        .iter()
        .enumerate()
        .map(|(i, issue)| {
            let linked = linked_for_identity(data, issue);
            let sel_mark = if i == cursor { "▶ " } else { "  " };
            let link_mark = if linked { "◈" } else { " " };
            let number = display_clip(&issue.number, 10);
            let account_tag =
                account_tag(shared.contains(issue.id.as_str()), issue.account.as_deref());
            let account_width = UnicodeWidthStr::width(account_tag.as_str());
            let status_width =
                unicode_width::UnicodeWidthChar::width(issue.status.glyph()).unwrap_or(1);
            let fixed_width = UnicodeWidthStr::width(sel_mark)
                + status_width
                + 1 // space after status
                + UnicodeWidthStr::width(number.as_str())
                + account_width
                + 1 // space before title
                + UnicodeWidthStr::width(" ◈");
            let title_w = list_w.saturating_sub(fixed_width);
            (
                vec![
                    seg(if i == cursor { t() } else { g() }, sel_mark.to_string()),
                    status_segment(issue),
                    seg(g(), " "),
                    seg(d(), number),
                    seg(g2(), account_tag),
                    seg(g(), " "),
                    seg(
                        if i == cursor { t() } else { g2() },
                        display_clip(&issue.title, title_w),
                    ),
                    seg(g2(), format!(" {link_mark}")),
                ],
                Some(i),
            )
        })
        .collect();

    // Build right column (detail for cursor issue).
    let detail_rows: Vec<Vec<Seg>> = if let Some(issue) = issues.get(cursor) {
        issue_detail_segs(issue, linked_for_identity(data, issue), detail_w)
    } else {
        vec![vec![seg(g2(), "select an issue".to_string())]]
    };

    rows.extend(list_detail(
        Section::Issues,
        &list_rows,
        &detail_rows,
        cursor,
        list_w,
        ctx.rows.saturating_sub(rows.len() + 2),
    ));

    rows.push(rule());
    rows.push(hint_row(&[
        ("↵", "details"),
        ("l", "link"),
        ("T", "team"),
        ("o", "browser"),
        ("a", "assign me"),
        ("s", "start"),
        ("b", "branch"),
        ("D", "dispatch"),
        ("r", "refresh"),
    ]));
    rows
}

/// The full-page detail view opened by `↵`: the tracker's full issue once the
/// off-loop fetch lands (cached list fields until then), with the description
/// and comments rendered as light markdown.
fn detail_page(
    ctx: &SectionCtx,
    issue: &Issue,
    load: Option<&crate::panel::IssueDetailLoad>,
) -> Vec<PanelRow> {
    let w = ctx.cols.saturating_sub(2).max(10);
    let data = &ctx.model.panel;
    let mut rows = vec![
        PanelRow::plain(Line::segs(vec![
            seg(d(), "ISSUE".to_string()),
            seg(g2(), format!("  {}", display_cell(&issue.number))),
        ])),
        rule(),
    ];
    for segs in issue_header_segs(issue, linked_for_identity(data, issue), w) {
        rows.push(PanelRow::plain(Line::segs(segs)));
    }
    if let Some((_, _, link_ref, linked_at)) = data
        .tracker_link_metadata
        .iter()
        .find(|(path, id, _, _)| path == &data.tracker_link_worktree && id == &issue.id)
    {
        rows.push(PanelRow::plain(Line::segs(vec![
            seg(g2(), "linked account  ".to_string()),
            seg(
                f(),
                link_ref
                    .as_ref()
                    .map(|identity| display_cell(&identity.account))
                    .unwrap_or_else(|| "legacy/unscoped".into()),
            ),
        ])));
        rows.push(PanelRow::plain(Line::segs(vec![
            seg(g2(), "linked at  ".to_string()),
            seg(
                f(),
                chrono::DateTime::from_timestamp(*linked_at, 0)
                    .map(|time| time.format("%Y-%m-%d %H:%M UTC").to_string())
                    .unwrap_or_else(|| "unknown".into()),
            ),
        ])));
    }
    if !issue.project_ids.is_empty() {
        rows.push(PanelRow::plain(Line::segs(vec![
            seg(g2(), "project  ".to_string()),
            seg(
                f(),
                display_clip(&issue.project_ids.join(", "), w.saturating_sub(9)),
            ),
        ])));
    }
    if !issue.blocked_by.is_empty() {
        rows.push(PanelRow::plain(Line::segs(vec![
            seg(g2(), "blocked by  ".to_string()),
            seg(
                hue(Hue::Amber),
                display_clip(&issue.blocked_by.join(", "), w.saturating_sub(12)),
            ),
        ])));
    }
    rows.push(PanelRow::plain(Line::segs(vec![
        seg(g2(), "link  ".to_string()),
        seg(f(), display_clip(&issue.url, w.saturating_sub(6))),
    ])));
    if let Some(body) = issue.body.as_deref().filter(|b| !b.trim().is_empty()) {
        rows.push(rule());
        rows.extend(markdown_rows(body, w, 200));
    }
    rows.push(rule());
    match load.map(|l| &l.detail) {
        None => rows.push(PanelRow::plain(Line::segs(vec![seg(
            g3(),
            "loading the full issue…".to_string(),
        )]))),
        Some(Err(error)) => rows.push(PanelRow::plain(Line::segs(vec![seg(
            hue(Hue::Amber),
            display_clip(&format!("fetch failed: {error} — showing cached fields"), w),
        )]))),
        Some(Ok(detail)) => {
            rows.push(PanelRow::plain(Line::segs(vec![seg(
                d(),
                format!("COMMENTS  {}", detail.comments.len()),
            )])));
            if detail.comments.is_empty() {
                rows.push(PanelRow::plain(Line::segs(vec![seg(
                    g3(),
                    "no comments".to_string(),
                )])));
            }
            for comment in &detail.comments {
                rows.push(PanelRow::plain(Line::segs(vec![
                    seg(g2(), display_clip(&comment.author, w)).bold(),
                ])));
                rows.extend(markdown_rows(&comment.body, w, 60));
            }
            if !detail.comments_complete {
                rows.push(PanelRow::plain(Line::segs(vec![seg(
                    g3(),
                    "more comments in the browser (o)".to_string(),
                )])));
            }
        }
    }
    rows.push(rule());
    rows.push(hint_row(&[
        ("↵", "close"),
        ("s", "start"),
        ("l", "link"),
        ("o", "browser"),
        ("b", "branch"),
    ]));
    rows
}

/// Light markdown for the detail page: fenced code dimmed, `#` headings bold,
/// `-`/`*` bullets as `•`; at most `max_lines` source lines.
fn markdown_rows(body: &str, w: usize, max_lines: usize) -> Vec<PanelRow> {
    let mut rows = Vec::new();
    let mut in_code = false;
    for line in body.lines().take(max_lines) {
        let trimmed = line.trim_end();
        if trimmed.trim_start().starts_with("```") {
            in_code = !in_code;
            continue;
        }
        let segs = if in_code {
            seg(f(), display_clip(&format!("  {trimmed}"), w))
        } else if let Some(h) = trimmed.trim_start_matches('#').strip_prefix(' ')
            && trimmed.starts_with('#')
        {
            seg(t(), display_clip(h, w)).bold()
        } else if let Some(item) = trimmed
            .trim_start()
            .strip_prefix("- ")
            .or_else(|| trimmed.trim_start().strip_prefix("* "))
        {
            seg(g(), display_clip(&format!("• {item}"), w))
        } else {
            seg(g(), display_clip(trimmed, w))
        };
        rows.push(PanelRow::plain(Line::segs(vec![segs])));
    }
    let remaining = body.lines().count().saturating_sub(max_lines);
    if remaining > 0 {
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            g2(),
            format!("… +{remaining} more lines (o opens the browser)"),
        )])));
    }
    rows
}

fn issue_detail_segs(issue: &Issue, linked: bool, w: usize) -> Vec<Vec<Seg>> {
    let mut out = issue_header_segs(issue, linked, w);

    // Body (first 3 lines)
    if let Some(body) = &issue.body {
        out.push(vec![seg(g3(), "─".repeat(w.min(40)))]);
        for line in body.lines().take(3) {
            out.push(vec![seg(g(), display_clip(line, w))]);
        }
        let remaining = body.lines().count().saturating_sub(3);
        if remaining > 0 {
            out.push(vec![seg(g2(), format!("… +{remaining} more lines"))]);
        }
    }

    out
}

/// Title, state/priority, assignees, labels, branch, account and link marker —
/// the fields shared by the side detail pane and the `↵` detail page.
fn issue_header_segs(issue: &Issue, linked: bool, w: usize) -> Vec<Vec<Seg>> {
    let mut out: Vec<Vec<Seg>> = Vec::new();

    // Title (bold)
    out.push(vec![seg(t(), display_clip(&issue.title, w)).bold()]);

    // Status + priority row
    out.push(vec![
        seg(status_hue(issue.status), issue.status.glyph().to_string()),
        seg(g(), format!(" {}  ", issue.status.label())),
        seg(
            priority_hue(issue.priority),
            issue.priority.label().to_string(),
        ),
    ]);

    // Assignees
    if !issue.assignees.is_empty() {
        out.push(vec![
            seg(g2(), "by ".to_string()),
            seg(d(), display_cell(&issue.assignees.join(", "))),
        ]);
    }

    // Labels
    if !issue.labels.is_empty() {
        out.push(vec![seg(
            f(),
            issue
                .labels
                .iter()
                .take(5)
                .map(|label| display_cell(label))
                .collect::<Vec<_>>()
                .join("  "),
        )]);
    }

    // Branch hint
    if let Some(branch) = &issue.branch_hint {
        out.push(vec![
            seg(g2(), "branch  ".to_string()),
            seg(f(), display_clip(branch, w.saturating_sub(8))),
        ]);
    }

    if let Some(account) = &issue.account {
        out.push(vec![
            seg(g2(), "account  ".to_string()),
            seg(
                f(),
                display_clip(&display_cell(account), w.saturating_sub(9)),
            ),
        ]);
    }

    // Linked marker
    if linked {
        out.push(vec![seg(
            hue(Hue::Green),
            "◈ linked to this worktree".to_string(),
        )]);
    }

    out
}

fn linked_for_identity(data: &crate::panel::PanelData, issue: &Issue) -> bool {
    let identity = thegn_core::issue::IssueRef::of(issue);
    data.tracker_link_metadata
        .iter()
        .any(|(path, id, stored, _)| {
            if path != &data.tracker_link_worktree || id != &issue.id {
                return false;
            }
            match (stored, identity.as_ref()) {
                (Some(stored), Some(identity)) => stored == identity,
                (None, _) => {
                    data.tracker_issues
                        .iter()
                        .filter(|candidate| candidate.id == issue.id)
                        .count()
                        == 1
                }
                (Some(_), None) => false,
            }
        })
}

/// ` [team THE]` / ` [all teams]` when more than one team is loaded, so the
/// scope is always visible; empty when there is nothing to scope.
fn team_tag(data: &crate::panel::PanelData, ui: &crate::panel::PanelUi) -> String {
    if team_keys(data).len() < 2 {
        return String::new();
    }
    match effective_team(data, ui) {
        Some(team) => format!(" [team {}]", display_cell(&team)),
        None => " [all teams]".to_string(),
    }
}

// ---- empty state ------------------------------------------------------------

fn empty_rows(configured: bool, load: &DocLoad, has_rows: bool) -> Vec<PanelRow> {
    if configured {
        // Loaded rows but an empty view means the text query, project filter
        // or team scope hid every one of them: say so rather than claiming
        // the tracker has nothing open.
        let message = if has_rows {
            "no issues match the current filters".to_string()
        } else {
            match load {
                DocLoad::Pending => "loading issues…".to_string(),
                DocLoad::Ready => "no open issues".to_string(),
                DocLoad::Failed(error) => format!("issue tracker unavailable: {error}"),
            }
        };
        return vec![PanelRow::plain(Line::segs(vec![seg(g2(), message)]))];
    }
    // No tracker configured — say so, and point at how to enable it.
    vec![
        PanelRow::plain(Line::segs(vec![seg(
            g2(),
            "no issue tracker configured".to_string(),
        )])),
        PanelRow::plain(Line::segs(vec![
            seg(g3(), "set ".to_string()),
            seg(f(), "[issues] provider".to_string()),
            seg(g3(), " to enable".to_string()),
        ])),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::issue::{Issue, IssuePriority, IssueStatus};

    fn assert_safe_rows(rows: &[PanelRow], cols: usize) {
        fn check(segs: &[Seg], cols: usize) {
            for segment in segs {
                assert!(
                    segment.text.chars().all(|c| {
                        !c.is_control() && !thegn_core::pipeline_report::is_format_control(c)
                    }),
                    "{:?}",
                    segment.text
                );
                if segment.text.contains('…') {
                    assert!(
                        UnicodeWidthStr::width(segment.text.as_str()) <= cols,
                        "clipped segment exceeds {cols} columns: {:?}",
                        segment.text
                    );
                }
            }
        }

        for row in rows {
            match &row.line {
                Line::Segs(segs) => check(segs, cols),
                Line::Split { l, r } | Line::SplitMinLeft { l, r, .. } => {
                    check(l, cols);
                    check(r, cols);
                }
                Line::Blank | Line::Fill { .. } => {}
            }
        }
    }

    fn issue(id: &str, prio: IssuePriority, status: IssueStatus, project: &str) -> Issue {
        Issue {
            id: id.to_string(),
            number: id.to_string(),
            title: format!("title {id}"),
            priority: prio,
            status,
            project_ids: if project.is_empty() {
                vec![]
            } else {
                vec![project.to_string()]
            },
            ..Default::default()
        }
    }

    fn panel_with(issues: Vec<Issue>) -> crate::panel::PanelData {
        crate::panel::PanelData {
            tracker_issues: issues,
            ..Default::default()
        }
    }

    #[test]
    fn sorted_filtered_issues_orders_by_priority_and_floats_terminal() {
        // Insertion order deliberately scrambled vs. the intended display order.
        let data = panel_with(vec![
            issue("low", IssuePriority::Low, IssueStatus::Todo, ""),
            issue("done", IssuePriority::Urgent, IssueStatus::Done, ""),
            issue("urgent", IssuePriority::Urgent, IssueStatus::Todo, ""),
            issue("high", IssuePriority::High, IssueStatus::InProgress, ""),
        ]);
        let ordered: Vec<&str> = sorted_filtered_issues_scoped(&data, "", None, None)
            .iter()
            .map(|i| i.id.as_str())
            .collect();
        // Active by priority, then terminal (Done) last — regardless of its
        // priority. Cursor N must map to THIS order, not insertion order.
        assert_eq!(ordered, vec!["urgent", "high", "low", "done"]);
    }

    #[test]
    fn sorted_filtered_issues_applies_query_and_project_filters() {
        let data = panel_with(vec![
            Issue {
                provider: "kaneo".into(),
                account: Some("work".into()),
                ..issue("APP-1", IssuePriority::High, IssueStatus::Todo, "proj-a")
            },
            Issue {
                provider: "kaneo".into(),
                account: Some("work".into()),
                ..issue("APP-2", IssuePriority::High, IssueStatus::Todo, "proj-b")
            },
        ]);
        // Project filter narrows to a single issue.
        let by_project =
            sorted_filtered_issues_scoped(&data, "", Some(&("work".into(), "proj-b".into())), None);
        assert_eq!(by_project.len(), 1);
        assert_eq!(by_project[0].id, "APP-2");
        let same_project_other_account = Issue {
            provider: "kaneo".into(),
            account: Some("home".into()),
            ..issue("APP-3", IssuePriority::High, IssueStatus::Todo, "proj-b")
        };
        let with_other_account = panel_with(
            [
                data.tracker_issues.clone(),
                vec![same_project_other_account],
            ]
            .concat(),
        );
        let by_account_project = sorted_filtered_issues_scoped(
            &with_other_account,
            "",
            Some(&("work".into(), "proj-b".into())),
            None,
        );
        assert_eq!(by_account_project.len(), 1);
        assert_eq!(by_account_project[0].id, "APP-2");
        // Text query matches on number/title.
        let by_query = sorted_filtered_issues_scoped(&data, "app-1", None, None);
        assert_eq!(by_query.len(), 1);
        assert_eq!(by_query[0].id, "APP-1");
    }

    #[test]
    fn issue_at_cursor_uses_sorted_filtered_visible_order() {
        let data = panel_with(vec![
            issue("low", IssuePriority::Low, IssueStatus::Todo, ""),
            issue("urgent", IssuePriority::Urgent, IssueStatus::Todo, ""),
            issue("high", IssuePriority::High, IssueStatus::Todo, ""),
            issue("medium", IssuePriority::Medium, IssueStatus::Todo, ""),
        ]);
        let ui = crate::panel::PanelUi {
            open: Section::Issues,
            cursor: 2,
            ..Default::default()
        };
        assert_eq!(
            issue_at_cursor(&data, &ui).map(|issue| issue.id.as_str()),
            Some("medium")
        );

        let filtered_ui = crate::panel::PanelUi {
            open: Section::Issues,
            cursor: 0,
            issues_filter: "high".into(),
            ..Default::default()
        };
        assert_eq!(
            issue_at_cursor(&data, &filtered_ui).map(|issue| issue.id.as_str()),
            Some("high")
        );
    }

    #[test]
    fn issues_render_selection_and_full_hits_use_list_ordinals() {
        let data = panel_with(vec![
            issue("low", IssuePriority::Low, IssueStatus::Todo, ""),
            issue("urgent", IssuePriority::Urgent, IssueStatus::Todo, ""),
            issue("high", IssuePriority::High, IssueStatus::Todo, ""),
            issue("medium", IssuePriority::Medium, IssueStatus::Todo, ""),
        ]);
        let full_ui = crate::panel::PanelUi {
            open: Section::Issues,
            width: crate::layout::PanelWidth::Full,
            cursor: 1,
            ..Default::default()
        };
        let full_ctx = SectionCtx {
            pipeline_lane: None,
            model: &crate::chrome::FrameModel {
                panel: data.clone(),
                ..Default::default()
            },
            ui: &full_ui,
            cols: 150,
            rows: 40,
        };
        let full_rows = content(&full_ctx);
        let hits: Vec<_> = full_rows.iter().filter_map(|row| row.hit).collect();
        assert_eq!(
            hits,
            (0..4)
                .map(|i| PanelHit::Row(Section::Issues, i))
                .collect::<Vec<_>>()
        );

        let normal_ui = crate::panel::PanelUi {
            open: Section::Issues,
            cursor: 1,
            ..Default::default()
        };
        let normal_ctx = SectionCtx {
            pipeline_lane: None,
            model: &crate::chrome::FrameModel {
                panel: data,
                ..Default::default()
            },
            ui: &normal_ui,
            cols: 60,
            rows: 40,
        };
        let selected: Vec<_> = content(&normal_ctx)
            .into_iter()
            .filter(|row| row.bg == Some(crate::seg::Tok::SelAccent))
            .collect();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].hit, Some(PanelHit::Row(Section::Issues, 1)));
    }

    #[test]
    fn full_issues_list_marks_blocked_rows_with_a_red_glyph() {
        let mut blocked = issue("ABC-1", IssuePriority::High, IssueStatus::Todo, "");
        blocked.blocked_by = vec!["ABC-0".into()];
        let model = crate::chrome::FrameModel {
            panel: panel_with(vec![blocked]),
            ..Default::default()
        };
        let ui = crate::panel::PanelUi {
            open: Section::Issues,
            width: crate::layout::PanelWidth::Full,
            ..Default::default()
        };
        let rows = content(&SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 150,
            rows: 24,
        });
        let row = rows
            .iter()
            .find(|row| row.hit == Some(PanelHit::Row(Section::Issues, 0)))
            .expect("full list contains the issue row");
        let Line::Segs(segs) = &row.line else {
            panic!("full issue list row is a segmented line");
        };
        let status = segs.get(1).expect("list row has a status segment");
        assert_eq!(status.text, "⊘");
        assert_eq!(status.fg, crate::seg::Tok::Hue(thegn_core::theme::Hue::Red));
    }

    #[test]
    fn partial_notice_names_the_account() {
        let issue = issue("ABC-1", IssuePriority::High, IssueStatus::Todo, "");
        let partial = thegn_core::issue::IssueCachePartial {
            account: "work".into(),
            reason: "page cap".into(),
            checked_at_ms: 7,
            showing_last_good: Some(false),
        };
        let render = |tracker_partial| {
            let model = crate::chrome::FrameModel {
                panel: crate::panel::PanelData {
                    tracker_issues: vec![issue.clone()],
                    tracker_partial,
                    ..Default::default()
                },
                ..Default::default()
            };
            let ui = crate::panel::PanelUi {
                open: Section::Issues,
                ..Default::default()
            };
            let ctx = SectionCtx {
                pipeline_lane: None,
                model: &model,
                ui: &ui,
                cols: 60,
                rows: 20,
            };
            content(&ctx)
        };
        let partial_rows = render(vec![partial]);
        let text = partial_rows
            .iter()
            .flat_map(|row| match &row.line {
                Line::Segs(segs) => segs.iter().map(|seg| seg.text.as_str()).collect::<Vec<_>>(),
                Line::Blank
                | Line::Fill { .. }
                | Line::Split { .. }
                | Line::SplitMinLeft { .. } => Vec::new(),
            })
            .collect::<Vec<_>>()
            .join("");
        assert!(text.contains("partial results"));
        assert!(text.contains("work"));
        assert!(text.contains("showing the partial list"));
        assert_eq!(
            partial_rows
                .iter()
                .filter_map(|row| row.hit)
                .collect::<Vec<_>>(),
            vec![PanelHit::Row(Section::Issues, 0)]
        );

        let complete_rows = render(Vec::new());
        assert!(!complete_rows.iter().any(|row| match &row.line {
            Line::Segs(segs) => segs.iter().any(|seg| seg.text.contains("partial results")),
            _ => false,
        }));
    }

    #[test]
    fn partial_state_appears_in_issues_summary_and_full_header() {
        let model = crate::chrome::FrameModel {
            panel: crate::panel::PanelData {
                tracker_issues: vec![issue("ABC-1", IssuePriority::High, IssueStatus::Todo, "")],
                issues_configured: true,
                tracker_partial: vec![thegn_core::issue::IssueCachePartial {
                    account: "work".into(),
                    reason: "page cap".into(),
                    checked_at_ms: 7,
                    showing_last_good: Some(true),
                }],
                ..Default::default()
            },
            ..Default::default()
        };
        let summary = crate::panel::sections::summary(Section::Issues, &model)
            .iter()
            .map(|segment| segment.text.as_str())
            .collect::<Vec<_>>()
            .join("");
        assert!(summary.contains(" partial"));

        let ui = crate::panel::PanelUi {
            open: Section::Issues,
            width: crate::layout::PanelWidth::Full,
            ..Default::default()
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 150,
            rows: 20,
        };
        let header = content(&ctx)
            .iter()
            .flat_map(|row| match &row.line {
                Line::Segs(segs) => segs
                    .iter()
                    .map(|segment| segment.text.as_str())
                    .collect::<Vec<_>>(),
                Line::Blank
                | Line::Fill { .. }
                | Line::Split { .. }
                | Line::SplitMinLeft { .. } => Vec::new(),
            })
            .collect::<Vec<_>>()
            .join("");
        assert!(header.contains("partial: work"));
    }

    #[test]
    fn filtered_out_rows_are_not_reported_as_no_open_issues() {
        for (width, cols) in [
            (crate::layout::PanelWidth::Normal, 39),
            (crate::layout::PanelWidth::Half, 75),
            (crate::layout::PanelWidth::Full, 150),
        ] {
            let model = crate::chrome::FrameModel {
                panel: crate::panel::PanelData {
                    issues_configured: true,
                    tracker_load: crate::panel::gitui::DocLoad::Ready,
                    ..panel_with(vec![Issue {
                        provider: "kaneo".into(),
                        account: Some("work".into()),
                        ..issue("APP-1", IssuePriority::High, IssueStatus::Todo, "proj-a")
                    }])
                },
                ..Default::default()
            };
            let ui = crate::panel::PanelUi {
                open: Section::Issues,
                width,
                issues_project_filter: Some(("work".into(), "proj-b".into())),
                ..Default::default()
            };
            let ctx = SectionCtx {
                pipeline_lane: None,
                model: &model,
                ui: &ui,
                cols,
                rows: 20,
            };
            let text = content(&ctx)
                .iter()
                .flat_map(|row| match &row.line {
                    Line::Segs(segs) => segs.iter().map(|s| s.text.clone()).collect::<Vec<_>>(),
                    Line::Split { l, r } | Line::SplitMinLeft { l, r, .. } => {
                        l.iter().chain(r).map(|s| s.text.clone()).collect()
                    }
                    Line::Blank | Line::Fill { .. } => Vec::new(),
                })
                .collect::<String>();
            assert!(!text.contains("no open issues"), "{width:?}: {text}");
            assert!(
                text.contains("no issues match the current filters"),
                "{width:?}: {text}"
            );
        }
    }

    #[test]
    fn issues_empty_states_distinguish_pending_ready_failed() {
        use crate::panel::gitui::DocLoad;

        for (width, cols) in [
            (crate::layout::PanelWidth::Normal, 39),
            (crate::layout::PanelWidth::Half, 75),
            (crate::layout::PanelWidth::Full, 150),
        ] {
            let render = |load| {
                let model = crate::chrome::FrameModel {
                    panel: crate::panel::PanelData {
                        issues_configured: true,
                        tracker_load: load,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let ui = crate::panel::PanelUi {
                    open: Section::Issues,
                    width,
                    ..Default::default()
                };
                let ctx = SectionCtx {
                    pipeline_lane: None,
                    model: &model,
                    ui: &ui,
                    cols,
                    rows: 20,
                };
                content(&ctx)
                    .iter()
                    .flat_map(|row| match &row.line {
                        Line::Segs(segs) => {
                            segs.iter().map(|s| s.text.as_str()).collect::<Vec<_>>()
                        }
                        Line::Split { l, r } | Line::SplitMinLeft { l, r, .. } => l
                            .iter()
                            .chain(r)
                            .map(|s| s.text.as_str())
                            .collect::<Vec<_>>(),
                        Line::Blank | Line::Fill { .. } => Vec::new(),
                    })
                    .collect::<String>()
            };
            let pending = render(DocLoad::Pending);
            let ready = render(DocLoad::Ready);
            let failed = render(DocLoad::Failed("offline".into()));
            assert_ne!(pending, ready, "{width:?}");
            assert_ne!(pending, failed, "{width:?}");
            assert_ne!(ready, failed, "{width:?}");
            assert!(pending.contains("loading issues"), "{pending}");
            assert!(ready.contains("no open issues"), "{ready}");
            assert!(failed.contains("offline"), "{failed}");
        }
    }

    #[test]
    fn issues_summary_distinguishes_pending_failed_and_clear() {
        use crate::panel::gitui::DocLoad;

        let render = |tracker_load| {
            let model = crate::chrome::FrameModel {
                panel: crate::panel::PanelData {
                    issues_configured: true,
                    tracker_load,
                    ..Default::default()
                },
                ..Default::default()
            };
            crate::panel::sections::summary(Section::Issues, &model)
                .iter()
                .map(|seg| seg.text.as_str())
                .collect::<String>()
        };
        assert_eq!(render(DocLoad::Pending), "…");
        assert_eq!(render(DocLoad::Failed("offline".into())), "failed");
        assert_eq!(render(DocLoad::Ready), "clear");
    }

    #[test]
    fn hostile_issue_fields_render_without_terminal_controls() {
        let mut hostile = issue(
            "APP-\u{1b}[31m1",
            IssuePriority::High,
            IssueStatus::Todo,
            "",
        );
        hostile.title = "\u{1b}]0;pwn\u{7}日本語".repeat(12);
        hostile.labels = vec!["label\u{202e}".into()];
        hostile.assignees = vec!["user\u{200b}".into()];
        let model = crate::chrome::FrameModel {
            panel: panel_with(vec![hostile]),
            ..Default::default()
        };
        for (width, cols) in [
            (crate::layout::PanelWidth::Normal, 39),
            (crate::layout::PanelWidth::Half, 75),
            (crate::layout::PanelWidth::Full, 150),
        ] {
            let ui = crate::panel::PanelUi {
                open: Section::Issues,
                width,
                cursor: 0,
                ..Default::default()
            };
            let rows = content(&SectionCtx {
                pipeline_lane: None,
                model: &model,
                ui: &ui,
                cols,
                rows: 20,
            });
            assert_safe_rows(&rows, cols);
            let text = format!("{rows:?}");
            assert!(
                text.contains("�"),
                "hostile issue fields were not rendered: {text}"
            );
            if matches!(
                width,
                crate::layout::PanelWidth::Half | crate::layout::PanelWidth::Full
            ) {
                assert!(
                    text.contains("label�"),
                    "issue label was not rendered: {text}"
                );
                assert!(
                    text.contains("user�"),
                    "issue assignee was not rendered: {text}"
                );
            }
        }
    }

    #[test]
    fn account_tag_marks_only_ids_shared_across_accounts() {
        let mut work = issue("linear:ENG-1", IssuePriority::High, IssueStatus::Todo, "");
        work.number = "ENG-1".into();
        work.account = Some("work".into());
        let mut home = work.clone();
        home.account = Some("home".into());
        let mut solo = issue("linear:ENG-2", IssuePriority::High, IssueStatus::Todo, "");
        solo.number = "ENG-2".into();
        solo.account = Some("work".into());
        let model = crate::chrome::FrameModel {
            panel: panel_with(vec![work, home, solo]),
            ..Default::default()
        };
        for (width, cols) in [
            (crate::layout::PanelWidth::Normal, 60),
            (crate::layout::PanelWidth::Half, 75),
            (crate::layout::PanelWidth::Full, 150),
        ] {
            let ui = crate::panel::PanelUi {
                open: Section::Issues,
                width,
                ..Default::default()
            };
            let rendered = content(&SectionCtx {
                pipeline_lane: None,
                model: &model,
                ui: &ui,
                cols,
                rows: 24,
            });
            let lines = rendered
                .iter()
                .flat_map(|row| match &row.line {
                    Line::Segs(segs) => {
                        vec![segs.iter().map(|seg| seg.text.as_str()).collect::<String>()]
                    }
                    Line::Split { l, r } | Line::SplitMinLeft { l, r, .. } => vec![
                        l.iter().map(|seg| seg.text.as_str()).collect::<String>(),
                        r.iter().map(|seg| seg.text.as_str()).collect::<String>(),
                    ],
                    Line::Blank | Line::Fill { .. } => Vec::new(),
                })
                .collect::<Vec<_>>();
            let text = lines.join("\n");
            assert!(text.contains("(work)"), "{text}");
            assert!(text.contains("(home)"), "{text}");
            for line in &lines {
                assert!(UnicodeWidthStr::width(line.as_str()) <= cols, "{line:?}");
            }
            if width == crate::layout::PanelWidth::Full {
                let list_w = (cols / 3).max(30);
                for row in &rendered {
                    let left = match &row.line {
                        Line::Split { l, .. } | Line::SplitMinLeft { l, .. } => Some(l),
                        _ => None,
                    };
                    if let Some(left) = left {
                        let line = left.iter().map(|seg| seg.text.as_str()).collect::<String>();
                        assert!(
                            UnicodeWidthStr::width(line.as_str()) <= list_w,
                            "list cluster exceeds {list_w} columns: {line:?}"
                        );
                    }
                }
            }
            let solo_line = lines.iter().find(|line| line.contains("ENG-2"));
            assert!(solo_line.is_some(), "ENG-2 row was not rendered: {text}");
            assert!(
                !solo_line.is_some_and(|line| line.contains("(work)")),
                "{text}"
            );
        }
    }

    #[test]
    fn account_detail_line_shows_the_account() {
        let mut issue = issue("linear:ENG-1", IssuePriority::High, IssueStatus::Todo, "");
        issue.account = Some("work".into());
        let model = crate::chrome::FrameModel {
            panel: panel_with(vec![issue]),
            ..Default::default()
        };
        let ui = crate::panel::PanelUi {
            open: Section::Issues,
            width: crate::layout::PanelWidth::Full,
            ..Default::default()
        };
        let rendered = content(&SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 150,
            rows: 24,
        });
        let text = rendered
            .iter()
            .flat_map(|row| match &row.line {
                Line::Segs(segs) => {
                    vec![segs.iter().map(|seg| seg.text.as_str()).collect::<String>()]
                }
                Line::Split { l, r } | Line::SplitMinLeft { l, r, .. } => vec![
                    l.iter().map(|seg| seg.text.as_str()).collect::<String>(),
                    r.iter().map(|seg| seg.text.as_str()).collect::<String>(),
                ],
                Line::Blank | Line::Fill { .. } => Vec::new(),
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("account"), "{text}");
        assert!(text.contains("work"), "{text}");
    }

    #[test]
    fn team_scope_defaults_to_commonest_team_and_switches() {
        let data = panel_with(vec![
            issue("THE-1", IssuePriority::High, IssueStatus::Todo, ""),
            issue("THE-2", IssuePriority::High, IssueStatus::Todo, ""),
            issue("AGE-1", IssuePriority::High, IssueStatus::Todo, ""),
        ]);
        let mut ui = crate::panel::PanelUi {
            open: Section::Issues,
            ..Default::default()
        };
        assert_eq!(effective_team(&data, &ui).as_deref(), Some("THE"));
        assert_eq!(
            issue_at_cursor(&data, &ui).map(|i| i.id.as_str()),
            Some("THE-1")
        );
        assert_eq!(next_team_scope(&data, &ui), "AGE");
        ui.issues_team = Some("AGE".into());
        assert_eq!(next_team_scope(&data, &ui), "");
        assert_eq!(
            sorted_filtered_issues_scoped(&data, "", None, Some("AGE")).len(),
            1
        );
        ui.issues_team = Some(String::new());
        assert_eq!(effective_team(&data, &ui), None);
        assert_eq!(team_tag(&data, &ui), " [all teams]");
    }

    #[test]
    fn linked_issue_team_wins_the_default_scope() {
        let mut data = panel_with(vec![
            issue("THE-1", IssuePriority::High, IssueStatus::Todo, ""),
            issue("THE-2", IssuePriority::High, IssueStatus::Todo, ""),
            issue("AGE-1", IssuePriority::High, IssueStatus::Todo, ""),
        ]);
        data.tracker_links = vec!["linear:AGE-1".into()];
        let ui = crate::panel::PanelUi::default();
        assert_eq!(effective_team(&data, &ui).as_deref(), Some("AGE"));
        assert_eq!(team_key("42"), None);
        assert_eq!(team_key("THE-2748"), Some("THE"));
    }

    fn rendered_text(rows: &[PanelRow]) -> String {
        rows.iter()
            .flat_map(|row| match &row.line {
                Line::Segs(segs) => {
                    vec![segs.iter().map(|seg| seg.text.as_str()).collect::<String>()]
                }
                Line::Split { l, r } | Line::SplitMinLeft { l, r, .. } => vec![
                    l.iter().map(|seg| seg.text.as_str()).collect::<String>(),
                    r.iter().map(|seg| seg.text.as_str()).collect::<String>(),
                ],
                Line::Blank | Line::Fill { .. } => Vec::new(),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn detail_fixture() -> crate::chrome::FrameModel {
        let mut open = issue("linear:THE-7", IssuePriority::High, IssueStatus::Todo, "");
        open.number = "THE-7".into();
        open.body = Some("## Steps\n- first step\n```\ncode line\n```\nplain tail".into());
        open.labels = vec!["bug".into()];
        open.assignees = vec!["sam".into()];
        open.url = "https://linear.app/x/issue/THE-7".into();
        crate::chrome::FrameModel {
            panel: panel_with(vec![open]),
            ..Default::default()
        }
    }

    #[test]
    fn enter_detail_page_renders_fields_and_markdown_once() {
        let model = detail_fixture();
        let ui = crate::panel::PanelUi {
            open: Section::Issues,
            issues_detail: Some("linear:THE-7".into()),
            ..Default::default()
        };
        let rows = content(&SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 60,
            rows: 40,
        });
        let text = rendered_text(&rows);
        assert!(text.starts_with("ISSUE  THE-7"), "{text}");
        assert!(text.contains("title linear:THE-7"), "{text}");
        assert!(text.contains("by sam"), "{text}");
        assert!(text.contains("bug"), "{text}");
        assert!(
            text.contains("link  https://linear.app/x/issue/THE-7"),
            "{text}"
        );
        // Heading marker stripped, bullet drawn, fence lines dropped.
        assert!(text.lines().any(|l| l == "Steps"), "{text}");
        assert!(text.contains("• first step"), "{text}");
        assert!(text.contains("  code line"), "{text}");
        assert!(!text.contains("```"), "{text}");
        // The description renders once, not as a preview plus the full body.
        assert_eq!(text.matches("plain tail").count(), 1, "{text}");
        assert!(!text.contains("more lines"), "{text}");
        assert!(text.contains("loading the full issue…"), "{text}");
        assert!(text.contains("close"), "{text}");
    }

    #[test]
    fn detail_page_renders_link_timestamp_as_unix_seconds() {
        let mut model = detail_fixture();
        let issue = &mut model.panel.tracker_issues[0];
        issue.provider = "linear".into();
        issue.account = Some("home".into());
        model.panel.tracker_link_worktree = "/repo".into();
        model.panel.tracker_link_metadata = vec![(
            "/repo".into(),
            issue.id.clone(),
            thegn_core::issue::IssueRef::of(issue),
            1_700_000_000,
        )];
        let ui = crate::panel::PanelUi {
            open: Section::Issues,
            issues_detail: Some("linear:THE-7".into()),
            issues_detail_account: Some("home".into()),
            ..Default::default()
        };
        let text = rendered_text(&content(&SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 60,
            rows: 40,
        }));
        assert!(text.contains("linked account  home"), "{text}");
        assert!(text.contains("linked at  2023-11-14 22:13 UTC"), "{text}");
    }

    #[test]
    fn issue_detail_selection_keeps_same_id_accounts_distinct() {
        let mut home = issue("linear:AGE-67", IssuePriority::High, IssueStatus::Todo, "");
        home.provider = "linear".into();
        home.account = Some("home".into());
        home.title = "home account issue".into();
        let mut work = home.clone();
        work.account = Some("work".into());
        work.title = "work account issue".into();
        let model = crate::chrome::FrameModel {
            panel: panel_with(vec![home, work]),
            ..Default::default()
        };
        let ui = crate::panel::PanelUi {
            open: Section::Issues,
            issues_detail: Some("linear:AGE-67".into()),
            issues_detail_account: Some("work".into()),
            ..Default::default()
        };
        let text = rendered_text(&content(&SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 60,
            rows: 40,
        }));
        assert!(text.contains("work account issue"), "{text}");
        assert!(!text.contains("home account issue"), "{text}");
    }

    #[test]
    fn fetched_detail_shows_comments_and_drops_stale_loads() {
        let model = detail_fixture();
        let mut ui = crate::panel::PanelUi {
            open: Section::Issues,
            issues_detail: Some("linear:THE-7".into()),
            ..Default::default()
        };
        let mut other_account_ui = crate::panel::PanelUi {
            issues_detail: Some("linear:THE-7".into()),
            issues_detail_account: Some("work".into()),
            ..Default::default()
        };
        assert!(!crate::handlers::tracker::apply_detail(
            &mut other_account_ui,
            crate::panel::IssueDetailLoad {
                id: "linear:THE-7".into(),
                account: Some("home".into()),
                detail: Err("stale account result".into()),
            },
        ));
        assert!(other_account_ui.issues_detail_loaded.is_none());
        let mut fetched = model.panel.tracker_issues[0].clone();
        fetched.title = "fresh title".into();
        let detail = thegn_core::issue::IssueDetail {
            issue: fetched,
            comments: vec![thegn_core::issue::IssueComment {
                author: "alex".into(),
                body: "- looks right".into(),
                created_at_ms: 0,
            }],
            comments_complete: false,
            labels_complete: true,
        };
        let stale = crate::panel::IssueDetailLoad {
            id: "linear:THE-8".into(),
            account: None,
            detail: Ok(detail.clone()),
        };
        assert!(!crate::handlers::tracker::apply_detail(&mut ui, stale));
        assert!(ui.issues_detail_loaded.is_none());
        let load = crate::panel::IssueDetailLoad {
            id: "linear:THE-7".into(),
            account: None,
            detail: Ok(detail),
        };
        assert!(crate::handlers::tracker::apply_detail(&mut ui, load));
        let text = rendered_text(&content(&SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 60,
            rows: 40,
        }));
        assert!(text.contains("fresh title"), "{text}");
        assert!(text.contains("COMMENTS  1"), "{text}");
        assert!(text.contains("alex"), "{text}");
        assert!(text.contains("• looks right"), "{text}");
        assert!(text.contains("more comments in the browser (o)"), "{text}");
        assert!(!text.contains("loading"), "{text}");

        ui.issues_detail_loaded = Some(crate::panel::IssueDetailLoad {
            id: "linear:THE-7".into(),
            account: None,
            detail: Err("tracker http: 503".into()),
        });
        let text = rendered_text(&content(&SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 80,
            rows: 40,
        }));
        assert!(text.contains("fetch failed: tracker http: 503"), "{text}");
        assert!(text.contains("title linear:THE-7"), "{text}");
    }

    #[test]
    fn normal_view_shows_the_team_scope_row() {
        let model = crate::chrome::FrameModel {
            panel: panel_with(vec![
                issue("THE-1", IssuePriority::High, IssueStatus::Todo, ""),
                issue("THE-2", IssuePriority::High, IssueStatus::Todo, ""),
                issue("AGE-1", IssuePriority::High, IssueStatus::Todo, ""),
            ]),
            ..Default::default()
        };
        let ui = crate::panel::PanelUi {
            open: Section::Issues,
            ..Default::default()
        };
        let text = rendered_text(&content(&SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 39,
            rows: 24,
        }));
        assert!(text.contains("scope [team THE] · T switches"), "{text}");
        assert!(text.contains("THE-1"), "{text}");
        assert!(!text.contains("AGE-1"), "{text}");
    }

    #[test]
    fn half_and_full_link_marks_follow_the_linked_account() {
        let mut home = issue("linear:AGE-67", IssuePriority::High, IssueStatus::Todo, "");
        home.number = "AGE-67".into();
        home.provider = "linear".into();
        home.account = Some("home".into());
        let mut work = home.clone();
        work.account = Some("work".into());
        work.title = "x".repeat(32);
        let mut panel = panel_with(vec![home, work.clone()]);
        // The id-only link list names the issue; only the work account's
        // identity is actually linked to this worktree.
        panel.tracker_links = vec!["linear:AGE-67".into()];
        panel.tracker_link_worktree = "/repo".into();
        panel.tracker_link_metadata = vec![(
            "/repo".into(),
            work.id.clone(),
            thegn_core::issue::IssueRef::of(&work),
            1,
        )];
        let model = crate::chrome::FrameModel {
            panel,
            ..Default::default()
        };
        for (width, cols) in [
            (crate::layout::PanelWidth::Normal, 60),
            (crate::layout::PanelWidth::Half, 75),
            (crate::layout::PanelWidth::Full, 150),
        ] {
            let ui = crate::panel::PanelUi {
                open: Section::Issues,
                width,
                cursor: 1,
                ..Default::default()
            };
            let text = rendered_text(&content(&SectionCtx {
                pipeline_lane: None,
                model: &model,
                ui: &ui,
                cols,
                rows: 24,
            }));
            let row = |account: &str| {
                text.lines()
                    .find(|line| line.contains(account))
                    .unwrap_or_else(|| panic!("{account} row missing at {width:?}: {text}"))
                    .to_string()
            };
            let work_row = row("(work)");
            assert!(work_row.contains('◈'), "{width:?}: {text}");
            assert!(!row("(home)").contains('◈'), "{width:?}: {text}");
            if width == crate::layout::PanelWidth::Full {
                let marker = work_row.find('◈').expect("linked marker in left list row");
                assert_eq!(
                    UnicodeWidthStr::width(&work_row[..marker + '◈'.len_utf8()]),
                    50
                );
            }
        }
    }

    #[test]
    fn legacy_unscoped_link_marks_a_unique_issue_at_every_width() {
        let mut linked = issue("linear:AGE-67", IssuePriority::High, IssueStatus::Todo, "");
        linked.number = "AGE-67".into();
        linked.provider = "linear".into();
        linked.account = Some("work".into());
        let mut panel = panel_with(vec![linked.clone()]);
        panel.tracker_links = vec![linked.id.clone()];
        panel.tracker_link_worktree = "/repo".into();
        panel.tracker_link_metadata = vec![("/repo".into(), linked.id.clone(), None, 1)];
        let model = crate::chrome::FrameModel {
            panel,
            ..Default::default()
        };

        for (width, cols) in [
            (crate::layout::PanelWidth::Normal, 60),
            (crate::layout::PanelWidth::Half, 75),
            (crate::layout::PanelWidth::Full, 150),
        ] {
            let ui = crate::panel::PanelUi {
                open: Section::Issues,
                width,
                ..Default::default()
            };
            let text = rendered_text(&content(&SectionCtx {
                pipeline_lane: None,
                model: &model,
                ui: &ui,
                cols,
                rows: 24,
            }));
            let row = text
                .lines()
                .find(|line| line.contains("AGE-67"))
                .unwrap_or_else(|| panic!("AGE-67 row missing at {width:?}: {text}"));
            assert!(row.contains('◈'), "{width:?}: {row}");
        }
    }

    #[test]
    fn legacy_unscoped_link_does_not_choose_between_accounts() {
        let mut home = issue("linear:AGE-67", IssuePriority::High, IssueStatus::Todo, "");
        home.number = "AGE-67".into();
        home.provider = "linear".into();
        home.account = Some("home".into());
        let mut work = home.clone();
        work.account = Some("work".into());
        let mut panel = panel_with(vec![home, work]);
        panel.tracker_links = vec!["linear:AGE-67".into()];
        panel.tracker_link_worktree = "/repo".into();
        panel.tracker_link_metadata = vec![("/repo".into(), "linear:AGE-67".into(), None, 1)];
        let model = crate::chrome::FrameModel {
            panel,
            ..Default::default()
        };

        for (width, cols) in [
            (crate::layout::PanelWidth::Normal, 60),
            (crate::layout::PanelWidth::Half, 75),
            (crate::layout::PanelWidth::Full, 150),
        ] {
            let ui = crate::panel::PanelUi {
                open: Section::Issues,
                width,
                ..Default::default()
            };
            let text = rendered_text(&content(&SectionCtx {
                pipeline_lane: None,
                model: &model,
                ui: &ui,
                cols,
                rows: 24,
            }));
            let issue_rows: Vec<_> = text
                .lines()
                .filter(|line| line.contains("AGE-67"))
                .collect();
            assert_eq!(issue_rows.len(), 2, "{width:?}: {text}");
            assert!(
                issue_rows.iter().all(|row| !row.contains('◈')),
                "{width:?}: {text}"
            );
        }
    }

    #[test]
    fn normal_view_title_budget_counts_link_mark_columns_not_bytes() {
        let mut linked = issue("ENG-1", IssuePriority::High, IssueStatus::Todo, "");
        linked.title = "abcdefghij".into();
        let mut panel = panel_with(vec![linked.clone()]);
        panel.tracker_link_worktree = "/repo".into();
        panel.tracker_link_metadata = vec![("/repo".into(), linked.id.clone(), None, 1)];
        let model = crate::chrome::FrameModel {
            panel,
            ..Default::default()
        };
        let ui = crate::panel::PanelUi {
            open: Section::Issues,
            ..Default::default()
        };
        // glyph + space + "◈ " (2 columns) + "ENG-1" + space + 10-column title.
        let cols = 1 + 1 + 2 + 5 + 1 + 10;
        let text = rendered_text(&content(&SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols,
            rows: 24,
        }));
        let row = text
            .lines()
            .find(|line| line.contains("ENG-1"))
            .expect("issue row");
        assert!(row.contains("◈ ENG-1 abcdefghij"), "{row:?}");
        assert!(UnicodeWidthStr::width(row) <= cols, "{row:?}");
    }
}
