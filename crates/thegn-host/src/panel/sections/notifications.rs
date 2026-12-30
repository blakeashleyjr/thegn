//! Notifications section — program-wide inbox for all event kinds.
//!
//! Three view widths:
//!   Normal (39 cols): compact rows; Space expands the selected message and refs.
//!   Half   (75 cols): wrapped message, with Space adding the source and worktree refs.
//!   Full   (150 cols): left list + right detail panel side-by-side.

use thegn_core::notification::{Notification, NotificationKind};
use thegn_core::pipeline_report::{display_cell, display_clip};
use unicode_width::UnicodeWidthStr;

use crate::seg::{Line, Seg, seg, sp};

use super::{
    PanelHit, PanelRow, Section, SectionCtx, ac, d, f, g, g3, hint_row, hue, list_detail, rule, t,
    wrap_text,
};

// ---- helpers -----------------------------------------------------------------

/// The kind's marker glyph + color from the single core vocabulary
/// ([`NotificationKind::hued_glyph`]), so the panel inbox and the unified
/// overlay never diverge and both degrade to ASCII with the chrome.
fn kind_gh(k: NotificationKind) -> (&'static str, crate::seg::Tok) {
    let (glyph, h) = k.hued_glyph(crate::caps::active_glyphs());
    (glyph, hue(h))
}

fn kind_hue(k: NotificationKind) -> crate::seg::Tok {
    kind_gh(k).1
}

/// Wrap a sanitized notification message without splitting ordinary words or
/// dropping its tail. A single word wider than the panel is split by cells.
pub(crate) fn wrap_message(s: &str, width: usize) -> Vec<String> {
    let width = width.max(4);
    let mut lines = Vec::new();
    let mut line = String::new();

    for word in s.split_whitespace() {
        let candidate = if line.is_empty() {
            word.to_owned()
        } else {
            format!("{line} {word}")
        };
        if UnicodeWidthStr::width(candidate.as_str()) <= width {
            line = candidate;
            continue;
        }
        if !line.is_empty() {
            lines.push(std::mem::take(&mut line));
        }

        let mut rest = word;
        while UnicodeWidthStr::width(rest) > width {
            let chunk = crate::seg::take_cols(rest, width);
            if chunk.is_empty() {
                break;
            }
            lines.push(chunk.to_owned());
            rest = &rest[chunk.len()..];
        }
        line.push_str(rest);
    }

    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// Indices (into `panel.notifications`) visible under the current show-read
/// toggle and `/` text filter — the ONE predicate both the renderer and the
/// loop's `x`/`d` dispatch resolve the cursor against. The dispatch used to
/// re-implement this without the `worktree_path` term, so filtering by a
/// worktree name made `d` (irreversibly) delete a different notification than
/// the highlighted one.
///
/// Approval-request rows are pinned first (stable within each group), so the
/// cursor and every key act on the rendered order.
pub(crate) fn visible_indices(
    panel: &crate::panel::PanelData,
    ui: &crate::panel::PanelUi,
) -> Vec<usize> {
    let filter = ui.notifications_filter.to_lowercase();
    let mut idx: Vec<usize> = panel
        .notifications
        .iter()
        .enumerate()
        .filter(|(_, n)| {
            (ui.notifications_show_read || !n.read)
                && (filter.is_empty()
                    || shown_message(&panel.approval_descriptions, n)
                        .to_lowercase()
                        .contains(&filter)
                    || n.source_ref.to_lowercase().contains(&filter)
                    || n.worktree_path.to_lowercase().contains(&filter))
        })
        .map(|(i, _)| i)
        .collect();
    // `sort_by_key` is stable: false (approval) sorts before true.
    idx.sort_by_key(|&i| !is_approval(&panel.notifications[i]));
    idx
}

/// Resolve the selected notification through the same order the section
/// renders, including read visibility and approval pinning.
pub(crate) fn selected_notification<'a>(
    panel: &'a crate::panel::PanelData,
    ui: &crate::panel::PanelUi,
) -> Option<&'a Notification> {
    visible_indices(panel, ui)
        .get(ui.notifications_cursor)
        .and_then(|&i| panel.notifications.get(i))
}

/// True when the inbox snapshot says this request remains pending after live
/// grant and expiry checks.
pub(crate) fn is_pending_approval(panel: &crate::panel::PanelData, n: &Notification) -> bool {
    is_approval(n)
        && !n.read
        && thegn_core::approval_request::parse_source_ref(&n.source_ref).is_some_and(
            |(issue, stage, sha)| {
                panel
                    .pending_approval_refs
                    .contains(&thegn_core::approval_request::source_ref(
                        &issue, &stage, &sha,
                    ))
            },
        )
}

/// Point the view at the first pending approval in the visible approval group.
/// Drop the text filter (it could hide the row, or swallow `y`/`n` while being
/// edited), enable row mode, and preserve it through the panel-entry reset.
pub(crate) fn focus_first_pending_approval(
    panel: &crate::panel::PanelData,
    ui: &mut crate::panel::PanelUi,
) -> bool {
    ui.notifications_filter.clear();
    ui.notifications_filter_editing = false;
    let Some(cursor) = visible_indices(panel, ui).iter().position(|&i| {
        panel
            .notifications
            .get(i)
            .is_some_and(|n| is_pending_approval(panel, n))
    }) else {
        ui.row_mode = false;
        ui.keep_rows_on_enter = false;
        return false;
    };
    ui.row_mode = true;
    ui.keep_rows_on_enter = true;
    ui.cursor = cursor;
    ui.notifications_cursor = cursor;
    true
}

/// True for an approval-request row (`agent_attention` with a well-formed
/// `approval:` source ref).
pub(crate) fn is_approval(n: &Notification) -> bool {
    n.kind == NotificationKind::AgentAttention
        && n.source_ref
            .starts_with(thegn_core::approval_request::SOURCE_PREFIX)
        && thegn_core::approval_request::parse_source_ref(&n.source_ref).is_some()
}

fn approvals_header() -> PanelRow {
    PanelRow::plain(Line::segs(vec![
        seg(d(), "Approvals  "),
        seg(f(), "↵ details · y approve · n reject"),
    ]))
}

/// What `↵` does on the cursor row: an approval opens its details, every other
/// row jumps.
fn enter_label(items: &[&Notification], cursor: usize) -> &'static str {
    if items.get(cursor).is_some_and(|n| is_approval(n)) {
        "details"
    } else {
        "jump"
    }
}

/// The text a row shows: for an approval row ONLY the trusted description
/// (never the request's own message); otherwise the message.
pub(crate) fn shown_message<'a>(
    descriptions: &'a std::collections::BTreeMap<String, String>,
    n: &'a Notification,
) -> &'a str {
    if is_approval(n) {
        descriptions
            .get(&n.source_ref)
            .map(String::as_str)
            .unwrap_or("unverified request")
    } else if let Some(account) = inbox_account(n) {
        // The account shows as the row's chip; drop the `[account] ` prefix.
        n.message
            .strip_prefix(&format!("[{account}] "))
            .unwrap_or(&n.message)
    } else {
        &n.message
    }
}

/// The account of an `inbox_item` row, parsed from its `inbox:<account>:<id>`
/// source ref (b163, THE-2214).
fn inbox_account(n: &Notification) -> Option<&str> {
    if n.kind != thegn_core::notification::NotificationKind::InboxItem {
        return None;
    }
    thegn_core::inbox::parse_source_ref(&n.source_ref).map(|(account, _)| account)
}

/// The source column of a list row: an inbox row's `[account]` chip, else the
/// raw source ref. Callers clip it through `display_clip`, which also strips
/// control characters.
fn row_source(n: &Notification) -> String {
    match inbox_account(n) {
        Some(account) => format!("[{account}]"),
        None => n.source_ref.clone(),
    }
}

/// Notifications visible under the current show_read toggle and text filter.
fn visible<'a>(ctx: &'a SectionCtx) -> Vec<&'a Notification> {
    visible_indices(&ctx.model.panel, ctx.ui)
        .into_iter()
        .filter_map(|i| ctx.model.panel.notifications.get(i))
        .collect()
}

fn filter_bar(ctx: &SectionCtx) -> PanelRow {
    PanelRow::plain(Line::segs(vec![
        seg(ac(), "❯ "),
        seg(t(), ctx.ui.notifications_filter.clone()),
        crate::seg::caret(),
    ]))
}

fn committed_filter_bar(ctx: &SectionCtx) -> PanelRow {
    PanelRow::plain(Line::segs(vec![seg(
        f(),
        format!("/ {}  (/ then Esc clears)", ctx.ui.notifications_filter),
    )]))
}

fn filter_row(ctx: &SectionCtx) -> PanelRow {
    if ctx.ui.notifications_filter_editing {
        filter_bar(ctx)
    } else {
        committed_filter_bar(ctx)
    }
}

fn empty_label(ctx: &SectionCtx) -> String {
    if ctx.ui.notifications_filter.is_empty() {
        "inbox zero".into()
    } else {
        format!("no matches for /{}/", ctx.ui.notifications_filter)
    }
}

/// Account-scoped producer failures remain visible even when other accounts
/// continue to refresh successfully.
fn inbox_error_rows<'a>(ctx: &'a SectionCtx<'_>) -> impl Iterator<Item = PanelRow> + 'a {
    ctx.model.panel.inbox_errors.iter().map(|(account, error)| {
        PanelRow::plain(Line::segs(vec![
            seg(hue(thegn_core::theme::Hue::Red), "! "),
            seg(d(), format!("[{account}] inbox refresh failed: ")),
            seg(
                t(),
                display_clip(error, ctx.cols.saturating_sub(account.len() + 25)),
            ),
        ]))
    })
}

// ---- main entry point -------------------------------------------------------

pub fn content(ctx: &SectionCtx) -> Vec<PanelRow> {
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
    let items = visible(ctx);
    let cursor = ctx.ui.notifications_cursor;
    let mut rows = Vec::new();

    if ctx.ui.notifications_filter_editing || !ctx.ui.notifications_filter.is_empty() {
        rows.push(filter_row(ctx));
    }
    rows.extend(inbox_error_rows(ctx));

    if items.is_empty() {
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            f(),
            empty_label(ctx),
        )])));
        rows.push(hint_row(&[("/ ", "search"), ("A", "show read")]));
        return rows;
    }

    for (i, n) in items.iter().enumerate() {
        if i == 0 && is_approval(n) {
            rows.push(approvals_header());
        }
        let ago = thegn_core::util::age(n.created_at_ms);
        // Budget: 1 glyph + 1 sp + 12 ref + 1 sp + message + 1 sp + age
        let msg_budget = ctx
            .cols
            .saturating_sub(1 + 1 + 12 + 1 + 1 + ago.len().max(2));
        let expanded = ctx.ui.notifications_expanded == Some(n.id);
        let msg = display_clip(
            shown_message(&ctx.model.panel.approval_descriptions, n),
            msg_budget.max(4),
        );
        let src = display_clip(&row_source(n), 12);

        // Read items dim to `faint` (still legible) so they read as handled
        // without becoming the grey-on-grey that `ghost*` text would.
        let (glyph_tok, src_tok, msg_tok) = if n.read {
            (f(), f(), f())
        } else {
            (kind_hue(n.kind), d(), t())
        };

        let row = PanelRow::plain(Line::segs(vec![
            seg(glyph_tok, kind_gh(n.kind).0),
            seg(g3(), " "),
            seg(src_tok, src),
            seg(g3(), " "),
            seg(msg_tok, msg),
            seg(g3(), " "),
            seg(f(), ago),
        ]))
        .with_hit(PanelHit::Row(Section::Notifications, i));

        let row = if i == cursor {
            row.with_bg(crate::seg::Tok::SelAccent)
        } else {
            row
        };
        rows.push(row);
        if expanded {
            for part in wrap_message(
                &display_cell(shown_message(&ctx.model.panel.approval_descriptions, n)),
                ctx.cols.saturating_sub(2),
            ) {
                rows.push(PanelRow {
                    line: Line::segs(vec![sp(2), seg(t(), part)]),
                    bg: None,
                    hit: None,
                });
            }
            for (label, value) in [
                ("source  ", n.source_ref.as_str()),
                ("worktree  ", n.worktree_path.as_str()),
            ] {
                if !value.is_empty() {
                    rows.push(PanelRow {
                        line: Line::segs(vec![
                            sp(2),
                            seg(f(), label),
                            seg(g(), display_cell(value)),
                        ]),
                        bg: None,
                        hit: None,
                    });
                }
            }
        }
        // No in-section truncation: the frame's cursor-following window keeps
        // the highlighted row on screen, so every row stays reachable.
    }

    let mut hints: Vec<(&str, &str)> = vec![
        ("↵", enter_label(&items, cursor)),
        ("space", "expand"),
        ("o", "open"),
        ("/ ", "search"),
    ];
    if items.iter().any(|n| is_approval(n)) {
        hints.push(("y", "approve"));
        hints.push(("n", "reject"));
    }
    hints.extend([
        ("x", "read"),
        ("d", "delete"),
        ("a", "clear all"),
        (
            "g",
            if ctx.model.panel.scope.system_all {
                "this repo"
            } else {
                "all worktrees"
            },
        ),
    ]);
    rows.push(hint_row(&hints));
    rows
}

// ---- Half view (75 cols) ----------------------------------------------------

fn half_view(ctx: &SectionCtx) -> Vec<PanelRow> {
    let items = visible(ctx);
    let cursor = ctx.ui.notifications_cursor;
    let mut rows = Vec::new();

    if ctx.ui.notifications_filter_editing || !ctx.ui.notifications_filter.is_empty() {
        rows.push(filter_row(ctx));
    }
    rows.extend(inbox_error_rows(ctx));

    if items.is_empty() {
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            f(),
            empty_label(ctx),
        )])));
        rows.push(hint_row(&[("/ ", "search"), ("A", "show read")]));
        return rows;
    }

    for (i, n) in items.iter().enumerate() {
        if i == 0 && is_approval(n) {
            rows.push(approvals_header());
        }
        let ago = thegn_core::util::age(n.created_at_ms);
        let src = display_clip(&row_source(n), 14);
        let msg_budget = ctx
            .cols
            .saturating_sub(kind_gh(n.kind).0.len() + 1 + src.len() + 3 + ago.len() + 1);
        let msg = display_clip(
            shown_message(&ctx.model.panel.approval_descriptions, n),
            msg_budget.max(4),
        );
        let wt_base = n
            .worktree_path
            .rsplit('/')
            .next()
            .unwrap_or(&n.worktree_path);
        let wt_base = display_cell(wt_base);

        let (glyph_tok, src_tok, msg_tok) = if n.read {
            (f(), f(), f())
        } else {
            (kind_hue(n.kind), d(), t())
        };

        let line1 = Line::segs(vec![
            seg(glyph_tok, kind_gh(n.kind).0),
            seg(g3(), " "),
            seg(src_tok, src),
            seg(g(), " · "),
            seg(msg_tok, msg),
            seg(g3(), " "),
            seg(f(), ago),
        ]);

        // The cursor's secondary row wraps the complete message; other rows
        // retain the compact worktree and kind metadata.
        let expanded = ctx.ui.notifications_expanded == Some(n.id);
        let secondary = if i == cursor || expanded {
            let message = display_cell(shown_message(&ctx.model.panel.approval_descriptions, n));
            let mut lines = wrap_message(&message, ctx.cols.saturating_sub(2))
                .into_iter()
                .map(|part| Line::segs(vec![sp(2), seg(t(), part)]))
                .collect::<Vec<_>>();
            if expanded {
                if !n.source_ref.is_empty() {
                    lines.push(Line::segs(vec![
                        sp(2),
                        seg(f(), "source  "),
                        seg(g(), display_cell(&n.source_ref)),
                    ]));
                }
                if !n.worktree_path.is_empty() {
                    lines.push(Line::segs(vec![
                        sp(2),
                        seg(f(), "worktree  "),
                        seg(g(), display_cell(&n.worktree_path)),
                    ]));
                }
            }
            lines
        } else {
            vec![Line::segs(vec![
                sp(2),
                seg(f(), wt_base),
                seg(g(), "  ·  "),
                seg(f(), n.kind.label()),
            ])]
        };

        let bg = if i == cursor {
            Some(crate::seg::Tok::SelAccent)
        } else {
            None
        };

        rows.push(PanelRow {
            line: line1,
            bg,
            hit: Some(PanelHit::Row(Section::Notifications, i)),
        });
        rows.extend(secondary.into_iter().map(|line| PanelRow {
            line,
            bg: None,
            hit: None,
        }));
        // No in-section truncation — see `normal_view`.
    }

    rows.push(hint_row(&[
        ("↵", enter_label(&items, cursor)),
        ("space", "expand"),
        ("o", "open"),
        ("/ ", "search"),
        ("x", "read"),
        ("d", "delete"),
        ("a", "clear all"),
        (
            "g",
            if ctx.model.panel.scope.system_all {
                "this repo"
            } else {
                "all worktrees"
            },
        ),
    ]));
    rows
}

// ---- Full view (150 cols) ---------------------------------------------------

fn full_view(ctx: &SectionCtx) -> Vec<PanelRow> {
    let items = visible(ctx);
    let cols = ctx.cols;
    let mut rows = Vec::new();

    // Header bar
    let counts = ctx.model.panel.notification_counts();
    let mut count_parts = Vec::new();
    if counts.alert > 0 {
        count_parts.push(format!("⚑ {} alert", counts.alert));
    }
    if counts.alert + counts.notice > 0 {
        count_parts.push(format!("{} unread", counts.alert + counts.notice));
    }
    if counts.info > 0 {
        count_parts.push(format!("{} low", counts.info));
    }
    // "shown" is the rows the list actually renders: the loaded set also holds
    // up to the retained read rows, which the show-read toggle and `/` filter
    // hide.
    count_parts.push(format!("{} shown", items.len()));
    if ctx.ui.notifications_show_read && ctx.model.panel.notifications_hidden_read > 0 {
        count_parts.push(format!(
            "+{} older read",
            ctx.model.panel.notifications_hidden_read
        ));
    }
    let show_tag = if ctx.ui.notifications_show_read {
        " [all]"
    } else {
        ""
    };
    let filt_tag = if ctx.ui.notifications_filter.is_empty() {
        String::new()
    } else {
        format!(" /{}/ ", ctx.ui.notifications_filter)
    };
    let mut header = format!("  {}", count_parts.join(" · "));
    if !show_tag.is_empty() {
        header.push_str(show_tag);
    }
    if !filt_tag.is_empty() {
        header.push_str(&filt_tag);
    }
    rows.push(PanelRow::plain(Line::segs(vec![
        seg(d(), "NOTIFICATIONS"),
        seg(f(), header),
    ])));
    rows.push(rule());

    if ctx.ui.notifications_filter_editing || !ctx.ui.notifications_filter.is_empty() {
        rows.push(filter_row(ctx));
    }
    rows.extend(inbox_error_rows(ctx));

    if items.is_empty() {
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            f(),
            empty_label(ctx),
        )])));
        rows.push(hint_row(&[("/ ", "search"), ("A", "show read")]));
        return rows;
    }

    let cursor = ctx.ui.notifications_cursor;
    let list_w = 45_usize.min(cols / 2);

    // Left column: compact list
    let list_rows: Vec<(Vec<Seg>, Option<usize>)> = items
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let ago = thegn_core::util::age(n.created_at_ms);
            let sel_mark = if i == cursor { "▶ " } else { "  " };
            let src_w = list_w.saturating_sub(4 + ago.len() + 1).max(4);
            let src = display_clip(&row_source(n), src_w);
            let (glyph_tok, src_tok) = if n.read {
                (f(), f())
            } else {
                (kind_hue(n.kind), d())
            };
            (
                vec![
                    seg(if i == cursor { t() } else { g() }, sel_mark),
                    seg(glyph_tok, kind_gh(n.kind).0),
                    seg(g3(), " "),
                    seg(src_tok, src),
                    seg(g3(), " "),
                    seg(f(), ago),
                ],
                Some(i),
            )
        })
        .collect();
    let has_approvals = items.iter().any(|n| is_approval(n));

    // Right column: detail for cursor item
    let detail_rows: Vec<Vec<Seg>> = if let Some(n) = items.get(cursor) {
        notification_detail_segs(
            n,
            shown_message(&ctx.model.panel.approval_descriptions, n),
            cols.saturating_sub(list_w + 2),
        )
    } else {
        vec![vec![seg(f(), "select a notification")]]
    };

    if has_approvals {
        rows.push(approvals_header());
    }
    rows.extend(list_detail(
        Section::Notifications,
        &list_rows,
        &detail_rows,
        cursor,
        list_w,
        ctx.rows.saturating_sub(rows.len() + 2),
    ));

    rows.push(rule());
    let mut hints = Vec::new();
    if has_approvals {
        hints.extend([("y", "approve"), ("n", "reject")]);
    }
    hints.extend([
        ("↵", enter_label(&items, cursor)),
        ("space", "expand"),
        ("o", "open"),
        ("/ ", "search"),
    ]);
    hints.extend([
        ("x", "read"),
        ("d", "delete"),
        ("a", "clear all"),
        ("A", "show all"),
    ]);
    rows.push(hint_row(&hints));
    rows
}

fn notification_detail_segs(n: &Notification, shown: &str, w: usize) -> Vec<Vec<Seg>> {
    let mut out: Vec<Vec<Seg>> = Vec::new();

    // Kind glyph + source reference (title row)
    out.push(vec![
        seg(kind_hue(n.kind), kind_gh(n.kind).0),
        seg(g(), "  "),
        seg(t(), display_clip(&n.source_ref, w.saturating_sub(4))).bold(),
    ]);

    // Kind label + read state
    let read_tag = if n.read { "  read" } else { "  unread" };
    out.push(vec![seg(f(), n.kind.label()), seg(g(), read_tag)]);

    // Message
    let message = display_cell(shown);
    for chunk in wrap_text(&message, w) {
        out.push(vec![seg(t(), chunk)]);
    }

    // Worktree path
    if !n.worktree_path.is_empty() {
        out.push(vec![
            seg(f(), "worktree  "),
            seg(g(), display_clip(&n.worktree_path, w.saturating_sub(10))),
        ]);
    }

    // Age
    let ago = thegn_core::util::age(n.created_at_ms);
    out.push(vec![seg(f(), format!("{ago} ago"))]);

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered_text(rows: &[PanelRow]) -> String {
        rows.iter()
            .filter_map(|row| match &row.line {
                Line::Segs(segs) => Some(
                    segs.iter()
                        .map(|part| part.text.as_str())
                        .collect::<String>(),
                ),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn test_notification(kind: NotificationKind, read: bool, message: &str) -> Notification {
        Notification {
            id: 1,
            kind,
            source_ref: "THE-1".into(),
            message: message.into(),
            created_at_ms: 1,
            read,
            worktree_path: String::new(),
        }
    }

    fn approval_row(id: i64, sha: &str, msg: &str) -> Notification {
        Notification {
            id,
            kind: NotificationKind::AgentAttention,
            source_ref: thegn_core::approval_request::source_ref("linear:THE-1", "code", sha),
            message: msg.into(),
            created_at_ms: 1,
            read: false,
            worktree_path: String::new(),
        }
    }

    #[test]
    fn inbox_row_shows_an_account_chip_and_no_control_characters() {
        let mut model = crate::chrome::FrameModel::default();
        model.panel.notifications = vec![Notification {
            id: 7,
            kind: NotificationKind::InboxItem,
            source_ref: "inbox:work:a1".into(),
            message: "[work] Review\x1b]52;c;QQ==\x07 the PR\u{202e}".into(),
            created_at_ms: thegn_core::util::now(),
            read: false,
            worktree_path: String::new(),
        }];
        let ui = crate::panel::PanelUi {
            open: Section::Notifications,
            ..Default::default()
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 60,
            rows: 20,
        };
        let text = rendered_text(&content(&ctx));
        assert!(text.contains("[work]"), "{text}");
        assert!(!text.contains("inbox:work"), "{text}");
        assert_eq!(text.matches("[work]").count(), 1, "{text}");
        for ch in ['\x1b', '\x07', '\u{202e}'] {
            assert!(!text.contains(ch), "rendered text contains {ch:?}");
        }
    }

    #[test]
    fn inbox_provider_error_stays_visible_beside_other_accounts_items() {
        let mut model = crate::chrome::FrameModel::default();
        model.panel.inbox_errors = vec![("work".into(), "authentication failed".into())];
        model.panel.notifications = vec![Notification {
            id: 8,
            kind: NotificationKind::InboxItem,
            source_ref: "inbox:personal:a1".into(),
            message: "[personal] Review PR".into(),
            created_at_ms: thegn_core::util::now(),
            read: false,
            worktree_path: String::new(),
        }];
        let ui = crate::panel::PanelUi {
            open: Section::Notifications,
            ..Default::default()
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 70,
            rows: 20,
        };
        let text = rendered_text(&content(&ctx));
        assert!(
            text.contains("[work] inbox refresh failed: authentication failed"),
            "{text}"
        );
        assert!(text.contains("[personal]"), "{text}");
        assert!(text.contains("Review PR"), "{text}");
    }

    #[test]
    fn approval_rows_partition_first_keeping_order() {
        let mut model = crate::chrome::FrameModel::default();
        model.panel.notifications = vec![
            test_notification(NotificationKind::AgentDone, false, "done"),
            approval_row(2, "abcdef1", "forged"),
            test_notification(NotificationKind::AgentFailed, false, "failed"),
            approval_row(4, "abcdef2", "forged2"),
        ];
        let ui = crate::panel::PanelUi {
            open: Section::Notifications,
            ..Default::default()
        };
        assert_eq!(visible_indices(&model.panel, &ui), vec![1, 3, 0, 2]);
    }

    /// THE-4070: the review action lands on an approval of another repo, past
    /// a stale cursor and filter, and row mode survives entering the panel
    /// from another zone.
    #[test]
    fn focus_first_approval_lands_on_cross_repo_approval() {
        let mut model = crate::chrome::FrameModel::default();
        let mut here = test_notification(NotificationKind::AgentDone, false, "done");
        here.worktree_path = "/repo-a/wt".into();
        let mut answered = approval_row(2, "abcdef0", "answered");
        answered.read = true;
        answered.created_at_ms = 20;
        let mut elsewhere = approval_row(3, "abcdef1", "request");
        elsewhere.created_at_ms = 10;
        elsewhere.worktree_path = "/repo-b/wt".into();
        model.panel.notifications = vec![here, answered.clone(), elsewhere.clone()];
        model
            .panel
            .pending_approval_refs
            .insert(elsewhere.source_ref.clone());
        let mut ui = crate::panel::PanelUi {
            open: Section::Notifications,
            notifications_show_read: true,
            notifications_filter: "zzz".into(),
            notifications_filter_editing: true,
            notifications_cursor: 1,
            cursor: 1,
            ..Default::default()
        };

        assert!(focus_first_pending_approval(&model.panel, &mut ui));
        ui.enter();

        assert!(ui.row_mode);
        assert!(!ui.notifications_filter_editing);
        assert_eq!(ui.cursor, ui.notifications_cursor);
        assert_eq!(ui.notifications_cursor, 1);
        let row = selected_notification(&model.panel, &ui).expect("a selected row");
        assert!(is_approval(row));
        assert!(is_pending_approval(&model.panel, row));
        assert_ne!(row.source_ref, answered.source_ref);
        assert_eq!(row.worktree_path, "/repo-b/wt");

        // One-shot: an ordinary re-entry starts in section mode again.
        ui.reset_on_leave();
        ui.enter();
        assert!(!ui.row_mode);
        // Used while already in the panel, it does not leak past the leave.
        assert!(focus_first_pending_approval(&model.panel, &mut ui));
        ui.reset_on_leave();
        ui.enter();
        assert!(!ui.row_mode);
    }

    #[test]
    fn approval_row_shows_description_not_message() {
        let n = approval_row(2, "abcdef1", "FORGED MESSAGE");
        let mut descs = std::collections::BTreeMap::new();
        assert_eq!(shown_message(&descs, &n), "unverified request");
        descs.insert(n.source_ref.clone(), "land THE-1 after stage code".into());
        assert_eq!(shown_message(&descs, &n), "land THE-1 after stage code");
        let plain = test_notification(NotificationKind::AgentDone, false, "hello");
        assert_eq!(shown_message(&descs, &plain), "hello");
    }

    #[test]
    fn approval_detail_uses_the_description() {
        let n = approval_row(2, "abcdef1", "FORGED MESSAGE");
        let text = notification_detail_segs(&n, "land THE-1", 40)
            .iter()
            .flatten()
            .map(|p| p.text.as_str())
            .collect::<String>();
        assert!(text.contains("land THE-1") && !text.contains("FORGED"));
    }

    #[test]
    fn truncate_adds_ellipsis() {
        assert_eq!(display_clip("hello world", 8), "hello w…");
        assert_eq!(display_clip("short", 10), "short");
        assert_eq!(display_clip("ab", 1), "…");
        assert_eq!(
            display_clip("ok\r\nforged\u{202e}\u{200b}", 40),
            "ok��forged��"
        );
    }

    #[test]
    fn notification_detail_replaces_hostile_message_and_source_text() {
        let n = Notification {
            id: 1,
            kind: NotificationKind::AgentFailed,
            source_ref: "THE-1\n\x1b]52;c;QQ==\x07".into(),
            message: "agent finished in a\r\nTHE-9 ✓\u{202e}\u{200b}".into(),
            created_at_ms: thegn_core::util::now(),
            read: false,
            worktree_path: String::new(),
        };
        let text = notification_detail_segs(&n, &n.message, 40)
            .iter()
            .flatten()
            .map(|part| part.text.as_str())
            .collect::<String>();

        for ch in ['\r', '\n', '\x1b', '\x07', '\u{202e}', '\u{200b}'] {
            assert!(!text.contains(ch), "rendered text contains {ch:?}");
        }
        assert!(text.contains('\u{fffd}'));
    }

    #[test]
    fn notification_half_wraps_a_sanitized_cursor_message() {
        let mut model = crate::chrome::FrameModel::default();
        model.panel.notifications = vec![test_notification(
            NotificationKind::AgentFailed,
            false,
            "first\r\nsecond\u{202e}\u{200b}",
        )];
        let ui = crate::panel::PanelUi {
            open: Section::Notifications,
            width: crate::layout::PanelWidth::Half,
            notifications_cursor: 0,
            ..Default::default()
        };
        let rows = content(&SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 75,
            rows: 20,
        });

        for row in &rows {
            if let Line::Segs(segs) = &row.line {
                for part in segs {
                    for ch in ['\r', '\n', '\u{202e}', '\u{200b}'] {
                        assert!(!part.text.contains(ch), "rendered text contains {ch:?}");
                    }
                }
            }
        }
        assert!(rendered_text(&rows).contains("first��second��"));
    }

    #[test]
    fn space_expands_a_normal_row() {
        let message = (0..100)
            .map(|i| format!("word{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let mut model = crate::chrome::FrameModel::default();
        let mut notification = test_notification(NotificationKind::Mentioned, false, &message);
        notification.worktree_path = "/repo/worktrees/feature".into();
        model.panel.notifications.push(notification);
        let expanded = crate::panel::PanelUi {
            open: Section::Notifications,
            notifications_expanded: Some(1),
            ..Default::default()
        };
        let rows = content(&SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &expanded,
            cols: 39,
            rows: 30,
        });
        let text = rendered_text(&rows);
        for word in message.split_whitespace() {
            assert!(text.contains(word), "expanded row omitted {word}");
        }
        assert!(text.contains("/repo/worktrees/feature"));
        assert!(
            rows.iter()
                .skip(1)
                .take(rows.len().saturating_sub(2))
                .all(|row| row.hit.is_none())
        );

        let compact = crate::panel::PanelUi {
            open: Section::Notifications,
            ..Default::default()
        };
        let compact_rows = content(&SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &compact,
            cols: 39,
            rows: 30,
        });
        assert_eq!(
            compact_rows.iter().filter(|row| row.hit.is_some()).count(),
            1
        );
        assert!(!rendered_text(&compact_rows).contains("word39"));
    }

    #[test]
    fn committed_filter_is_visible_at_normal_and_half() {
        let model = crate::chrome::FrameModel::default();
        for width in [
            crate::layout::PanelWidth::Normal,
            crate::layout::PanelWidth::Half,
        ] {
            let ui = crate::panel::PanelUi {
                open: Section::Notifications,
                width,
                notifications_filter: "zzz".into(),
                ..Default::default()
            };
            let text = rendered_text(&content(&SectionCtx {
                pipeline_lane: None,
                model: &model,
                ui: &ui,
                cols: 75,
                rows: 20,
            }));
            assert!(text.contains("/ zzz  (/ then Esc clears)"));
        }
    }

    #[test]
    fn filtered_empty_state_says_no_matches() {
        let mut model = crate::chrome::FrameModel::default();
        model.panel.notifications = vec![test_notification(
            NotificationKind::Assigned,
            false,
            "different text",
        )];
        let ui = crate::panel::PanelUi {
            open: Section::Notifications,
            notifications_filter: "zzz".into(),
            ..Default::default()
        };
        let text = rendered_text(&content(&SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 75,
            rows: 20,
        }));
        assert!(text.contains("no matches for /zzz/"));
        assert!(!text.contains("inbox zero"));
    }

    #[test]
    fn full_header_counts_match_the_chip() {
        let mut model = crate::chrome::FrameModel::default();
        model.panel.notifications = vec![
            test_notification(NotificationKind::AgentFailed, false, "alert one"),
            Notification {
                id: 2,
                ..test_notification(NotificationKind::TestFailed, false, "alert two")
            },
            Notification {
                id: 3,
                ..test_notification(NotificationKind::Assigned, false, "notice")
            },
            Notification {
                id: 4,
                ..test_notification(NotificationKind::WorktreeCreated, false, "info")
            },
        ];
        let ui = crate::panel::PanelUi {
            open: Section::Notifications,
            width: crate::layout::PanelWidth::Full,
            ..Default::default()
        };
        let text = rendered_text(&content(&SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 150,
            rows: 20,
        }));
        assert!(text.contains("⚑ 2 alert · 3 unread · 1 low · 4 shown"));
        let chip = crate::panel::sections::summary(Section::Notifications, &model)
            .iter()
            .map(|part| part.text.as_str())
            .collect::<String>();
        assert!(chip.contains("⚑ 2"));
    }

    #[test]
    fn full_header_shown_counts_only_listed_rows() {
        let mut model = crate::chrome::FrameModel::default();
        model.panel.notifications = vec![
            test_notification(NotificationKind::AgentFailed, false, "alpha unread"),
            Notification {
                id: 2,
                ..test_notification(NotificationKind::Assigned, false, "beta unread")
            },
            Notification {
                id: 3,
                ..test_notification(NotificationKind::AgentDone, true, "alpha read")
            },
        ];
        let render = |ui: &crate::panel::PanelUi| {
            rendered_text(&content(&SectionCtx {
                pipeline_lane: None,
                model: &model,
                ui,
                cols: 150,
                rows: 20,
            }))
        };
        let base = || crate::panel::PanelUi {
            open: Section::Notifications,
            width: crate::layout::PanelWidth::Full,
            ..Default::default()
        };
        // The retained read row is hidden while show-read is off.
        let text = render(&base());
        assert!(text.contains("2 shown"), "{text}");
        // Show-read lists it.
        let text = render(&crate::panel::PanelUi {
            notifications_show_read: true,
            ..base()
        });
        assert!(text.contains("3 shown"), "{text}");
        // A committed filter narrows what is listed.
        let text = render(&crate::panel::PanelUi {
            notifications_filter: "beta".into(),
            ..base()
        });
        assert!(text.contains("1 shown"), "{text}");
    }

    #[test]
    fn full_view_labels_approval_group_and_shows_approval_hints() {
        let mut model = crate::chrome::FrameModel::default();
        model
            .panel
            .notifications
            .push(approval_row(2, "abcdef1", "untrusted message"));
        let ui = crate::panel::PanelUi {
            open: Section::Notifications,
            width: crate::layout::PanelWidth::Full,
            ..Default::default()
        };
        let rows = content(&SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 150,
            rows: 20,
        });
        let text = rendered_text(&rows);
        assert!(
            text.contains("Approvals  ↵ details · y approve · n reject"),
            "{text}"
        );
        let hint = rows.last().expect("full view hints");
        let Line::Segs(hint_segs) = &hint.line else {
            panic!("full view hint row should contain segments");
        };
        let hint_text = hint_segs
            .iter()
            .map(|seg| seg.text.as_str())
            .collect::<String>();
        assert!(hint_text.contains("y approve") && hint_text.contains("n reject"));
        assert!(hint_text.contains("↵ details"), "{hint_text}");
        assert!(rows.iter().any(|row| {
            row.hit.is_none()
                && matches!(
                    &row.line,
                    Line::Segs(segs) if segs.iter().any(|seg| seg.text == "Approvals  ")
                )
        }));
    }

    #[test]
    fn full_scrolled_approval_window_keeps_heading_and_original_hits() {
        let mut model = crate::chrome::FrameModel::default();
        model.panel.notifications = (0..30)
            .map(|i| approval_row(i, "abcdef1", "approval request"))
            .collect();
        let ui = crate::panel::PanelUi {
            open: Section::Notifications,
            width: crate::layout::PanelWidth::Full,
            notifications_cursor: 20,
            ..Default::default()
        };
        let rows = content(&SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 150,
            rows: 20,
        });

        let heading = rows
            .iter()
            .position(|row| {
                matches!(
                    &row.line,
                    Line::Segs(segs) if segs.iter().any(|seg| seg.text == "Approvals  ")
                )
            })
            .expect("approval heading remains visible");
        let selected = rows
            .iter()
            .position(|row| row.hit == Some(PanelHit::Row(Section::Notifications, 20)))
            .expect("selected approval keeps its original hit index");
        assert!(heading < selected, "heading must precede selected approval");
        assert!(rows[heading].hit.is_none(), "heading is not actionable");
        let text = rendered_text(&rows);
        assert!(text.contains("↑14 above"), "{text}");
        assert!(text.contains("+3 more"), "{text}");
    }

    #[test]
    fn full_narrow_footer_paints_approval_shortcuts_before_clipping() {
        let mut model = crate::chrome::FrameModel::default();
        model
            .panel
            .notifications
            .push(approval_row(2, "abcdef1", "approval request"));
        let ui = crate::panel::PanelUi {
            open: Section::Notifications,
            width: crate::layout::PanelWidth::Full,
            ..Default::default()
        };
        let rows = content(&SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 40,
            rows: 20,
        });
        let footer = rows.last().expect("full view footer");
        let mut surface = termwiz::surface::Surface::new(40, 1);
        crate::seg::draw_line(
            &mut surface,
            0,
            0,
            40,
            &footer.line,
            crate::seg::Tok::Slot(crate::chrome::S::Panel),
        );
        let painted = surface.screen_cells()[0]
            .iter()
            .map(|cell| cell.str())
            .collect::<String>();
        assert!(painted.contains("y approve"), "{painted}");
        assert!(painted.contains("n reject"), "{painted}");
    }
}
