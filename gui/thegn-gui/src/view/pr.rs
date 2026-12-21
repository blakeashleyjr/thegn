//! The pull request overlay: the title and the "open in browser" button, a
//! row of state chips, then the description, reviewers and comments as
//! sections of one scrolling column.

use thegn_gfx::Rect;

use super::surface::{PainterMeasure, frame};
use crate::hit::Hit;
use crate::surfaces::markdown::{self, Look};
use crate::surfaces::pr::{self, PrState, PullRequest};
use crate::surfaces::stale::{self, Stale};
use crate::surfaces::{SurfaceHit, geom::Geom};
use crate::ui::painter::{Painter, Sense};
use crate::ui::tokens::{Roles, Tone, Type, size, space};
use crate::ui::widgets::{ButtonKind, Control};

const HINT: &str = "↑/↓ scroll · Tab next link · Enter open it · B open in browser · Esc close";

/// The tone of a pull request state word.
fn state_tone(pr: &PullRequest, roles: &Roles) -> Tone {
    match pr::state_label(&pr.state, pr.draft) {
        "open" => roles.success,
        "merged" => roles.info,
        "closed" => roles.error,
        _ => roles.warn,
    }
}

/// The tone of a mergeability word.
fn merge_tone(word: &str, roles: &Roles) -> Tone {
    match word.to_ascii_lowercase().as_str() {
        "mergeable" | "clean" => roles.success,
        "conflicting" | "dirty" => roles.error,
        _ => roles.warn,
    }
}

/// The tone of a reviewer's decision word.
fn decision_tone(word: &str, roles: &Roles) -> Tone {
    match word.to_ascii_uppercase().as_str() {
        "APPROVED" => roles.success,
        "CHANGES_REQUESTED" => roles.error,
        _ => roles.info,
    }
}

/// The column being laid out: `y` runs down, and a block that is not wholly
/// inside the body (scrolled out, or past the bottom) is skipped, never
/// half-drawn over the frame.
struct Column {
    x: f32,
    w: f32,
    y: f32,
    top: f32,
    bottom: f32,
}

impl Column {
    fn shows(&self, h: f32) -> bool {
        self.y >= self.top && self.y + h <= self.bottom
    }
}

/// What the page needs from the app: how old its conversation is.
pub(super) struct PrCtx {
    /// The review topic is stale (since when, if known).
    pub stale: Option<Stale>,
    /// The wall clock the "as of" ages are read against, in ms.
    pub now_ms: u64,
}

pub(super) fn paint(p: &mut Painter<'_>, g: &Geom, s: &PrState, ctx: &PrCtx) {
    let roles = p.roles();
    frame(
        p,
        g,
        "Pull request",
        (!s.worktree.is_empty()).then_some(s.worktree.as_str()),
        HINT,
    );
    let Some(pr) = &s.pull_request else {
        let text = s.unavailable.as_deref().unwrap_or("Loading pull request…");
        let ty = p.style(Type::Body);
        p.text_fit(
            text,
            &ty,
            g.body.x,
            g.body.y,
            p.line(Type::Body),
            g.body.w,
            roles.text_3,
        );
        return;
    };
    let gap = p.sp(space::SM);
    // Air under the header rule.
    let body_top = g.body.y + gap;
    let section_gap = p.sp(space::LG);
    let title_ty = p.bold(Type::Title);
    let title_h = p.line(Type::Title).max(p.px(size::CONTROL_H));

    // The button is part of the frame, not the scrolling column.
    let mut title_w = g.body.w;
    if !pr.url.is_empty() {
        let w = p.sp(size::PR_BROWSER_BUTTON_W);
        let r = Rect::new(g.body.x + g.body.w - w, body_top, w, p.px(size::CONTROL_H));
        let c = Control::new(p.id("pr-browser"), r, Hit::Surface(SurfaceHit::Action(2)));
        p.button(c, "Open in browser", ButtonKind::Outline);
        title_w = (g.body.w - w - gap).max(0.0);
    }
    p.text_fit(
        &format!("#{} {}", pr.number, pr.title),
        &title_ty,
        g.body.x,
        body_top,
        title_h,
        title_w,
        roles.text,
    );

    let line_h = p.line(Type::Body);
    let scroll_px = s.scroll as f32 * line_h;
    let top = body_top + title_h + gap;
    let mut col = Column {
        x: g.body.x,
        w: g.body.w,
        y: top - scroll_px,
        top,
        bottom: g.body.y + g.body.h,
    };
    chips(p, &mut col, pr, s.unavailable.as_deref());
    conversation_note(p, &mut col, s, ctx);
    col.y += section_gap;
    // Everything below is a conversation fetched at some time: when it is
    // stale it is drawn dimmer, like the panel's last known state.
    if ctx.stale.is_some() {
        p.set_dim(size::STALE_DIM);
    }
    let mut links = Links {
        next: 0,
        selected: s.link,
        tops: Vec::new(),
        origin: top - scroll_px,
    };
    description(p, &mut col, pr, &mut links);
    col.y += section_gap;
    reviewers(p, &mut col, pr);
    comments(p, &mut col, pr, &mut links);
    threads(p, &mut col, pr, s.thread_filter, &mut links);
    *s.metrics.borrow_mut() = crate::surfaces::pr::PageMetrics {
        link_tops: links.tops,
        line_h,
        view_h: (col.bottom - top).max(0.0),
    };
}

/// How old the conversation is, whether the daemon cut it, and whether it is
/// stale: one caption under the state chips.
fn conversation_note(p: &mut Painter<'_>, col: &mut Column, s: &PrState, ctx: &PrCtx) {
    let roles = p.roles();
    let ty = p.style(Type::Caption);
    let line = p.line(Type::Caption);
    let Some(note) = conversation_caption(s, ctx) else {
        return;
    };
    col.y += p.sp(space::XS);
    let tone = if s.truncated || ctx.stale.is_some() {
        roles.warn.fg
    } else {
        roles.text_3
    };
    // Wrapped, never cut: in a narrow window the note is the only place the
    // user learns that some of the conversation is missing.
    for text in p.wrap(&note, &ty, col.w, 4) {
        if col.shows(line) {
            p.text_fit(&text, &ty, col.x, col.y, line, col.w, tone);
        }
        col.y += line;
    }
}

/// The caption's words (see [`conversation_note`]); `None` when there is
/// nothing to say.
pub(super) fn conversation_caption(s: &PrState, ctx: &PrCtx) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(st) = ctx.stale {
        parts.push(stale::caption(st.since_ms, ctx.now_ms));
    } else if s.conversation_fetched_at > 0 {
        let ms = u64::try_from(s.conversation_fetched_at).unwrap_or(0) * 1000;
        parts.push(format!(
            "Conversation {}",
            stale::as_of(Some(ms), ctx.now_ms)
        ));
    }
    if s.truncated {
        parts.push(
            "the daemon cut this conversation to fit its reply: some comments or threads are not shown"
                .to_owned(),
        );
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Where the page's links are numbered: each laid-out body takes the next
/// numbers, in the order [`crate::surfaces::pr::page_links`] lists them.
struct Links {
    next: usize,
    selected: Option<usize>,
    /// Each link's top in px from the scrolling column's top.
    tops: Vec<f32>,
    /// Added to a laid-out `y` to get its column-relative one.
    origin: f32,
}

/// One markdown body at the column's `y`: lines wholly inside the column are
/// drawn, and each link is a hit region numbered from `links` (a click and the
/// keyboard reach the same link).
fn body(p: &mut Painter<'_>, col: &mut Column, text: &str, links: &mut Links) {
    let roles = p.roles();
    let laid = markdown::layout(
        &markdown::parse(text),
        col.w,
        &mut PainterMeasure { p: &mut *p },
    );
    let mut tops: Vec<Option<f32>> = vec![None; laid.links.len()];
    for (li, line) in laid.lines.iter().enumerate() {
        let y = col.y + line.y;
        for run in &line.runs {
            if let Some(k) = run.link
                && let Some(slot) = tops.get_mut(k)
                && slot.is_none()
            {
                *slot = Some(y - links.origin);
            }
        }
        if y < col.top || y + line.h > col.bottom {
            continue;
        }
        // Runs of one link on a line are one span: one hit region, one box
        // when selected, one underline (a link of several words is not
        // several links).
        let mut ri = 0;
        while ri < line.runs.len() {
            let run = &line.runs[ri];
            let style = match run.look {
                Look::Strong | Look::TableHead => p.bold(Type::Body),
                Look::Code | Look::Block => p.style(Type::Mono),
                _ => p.style(Type::Body),
            };
            let Some(k) = run.link else {
                p.text_fit(
                    &run.text,
                    &style,
                    col.x + run.x,
                    y,
                    line.h,
                    run.w,
                    roles.text_2,
                );
                ri += 1;
                continue;
            };
            let mut end = ri;
            while line.runs.get(end + 1).is_some_and(|r| r.link == Some(k)) {
                end += 1;
            }
            let last = &line.runs[end];
            let number = links.next + k;
            let rect = Rect::new(col.x + run.x, y, (last.x + last.w - run.x).max(0.0), line.h);
            let id = p.id(&("pr-link", number, li, ri));
            let resp = p.interactive(
                id,
                rect,
                Hit::Surface(SurfaceHit::Link(u16::try_from(number).unwrap_or(u16::MAX))),
                Sense::AREA,
            );
            let label = laid.links.get(k).map_or("", |l| l.label.as_str());
            p.name(id, &format!("Link: {label}"));
            let selected = links.selected == Some(number);
            if selected || resp.hovered {
                p.rounded(
                    rect,
                    crate::theme::alpha(roles.accent, crate::ui::tokens::opacity::TINT),
                    crate::ui::tokens::radius::XS,
                );
            }
            if selected {
                p.outline(rect, roles.accent, crate::ui::tokens::radius::XS);
            }
            for r in &line.runs[ri..=end] {
                p.text_fit(
                    &r.text,
                    &style,
                    col.x + r.x,
                    y,
                    line.h,
                    r.w,
                    roles.accent_text,
                );
            }
            let hair = p.hair();
            p.fill(
                Rect::new(rect.x, y + line.h - p.sp(space::XXS) - hair, rect.w, hair),
                roles.accent_text,
            );
            ri = end + 1;
        }
    }
    links
        .tops
        .extend(tops.into_iter().map(|t| t.unwrap_or(0.0)));
    links.next += laid.links.len();
    col.y += laid.height;
}

/// The state, branches, mergeability and labels, wrapped to the column.
fn chips(p: &mut Painter<'_>, col: &mut Column, pr: &PullRequest, unavailable: Option<&str>) {
    let roles = p.roles();
    let chip_h = p.px(size::CHIP_H);
    let gap = p.sp(space::SM);
    let mut items: Vec<(String, Tone, bool)> = vec![(
        pr::state_label(&pr.state, pr.draft).to_owned(),
        state_tone(pr, roles),
        true,
    )];
    if let Some(m) = &pr.mergeability {
        items.push((m.clone(), merge_tone(m, roles), true));
    }
    items.extend(pr.labels.iter().map(|l| (l.clone(), roles.info, false)));
    let branch_ty = p.style(Type::MonoLabel);
    let branches = format!("{} → {}", pr.head, pr.base);
    let mut x = col.x;
    let mut row_y = col.y;
    let h = p.line(Type::MonoLabel).max(chip_h);
    if col.shows(h) {
        let w = p.text_fit(&branches, &branch_ty, x, row_y, h, col.w, roles.text_2);
        x += w + gap;
    }
    for (label, tone, dot) in items {
        let w = p.chip_width(&label, dot);
        if x + w > col.x + col.w && x > col.x {
            x = col.x;
            row_y += chip_h + p.sp(space::XS);
        }
        let rect = Rect::new(x, row_y + (h - chip_h) / 2.0, w, chip_h);
        if row_y >= col.top && row_y + h <= col.bottom {
            p.chip_box(rect, &label, tone, dot, false);
        }
        x += w + gap;
    }
    col.y = row_y + h;
    if let Some(reason) = unavailable {
        col.y += p.sp(space::XS);
        let ty = p.style(Type::Caption);
        let line = p.line(Type::Caption);
        if col.shows(line) {
            p.text_fit(reason, &ty, col.x, col.y, line, col.w, roles.text_3);
        }
        col.y += line;
    }
}

/// A section's overline heading.
fn heading(p: &mut Painter<'_>, col: &mut Column, title: &str, count: Option<usize>) {
    let roles = p.roles();
    let h = p.line(Type::Overline) + p.sp(space::XS);
    if col.shows(h) {
        let n = count.map(|n| n.to_string());
        p.section_header(title, n.as_deref(), col.x, col.y, col.w, h, roles.text_3);
        p.hline(col.x, col.y + h, col.w, roles.border_soft);
    }
    col.y += h + p.sp(space::SM);
}

fn description(p: &mut Painter<'_>, col: &mut Column, pr: &PullRequest, links: &mut Links) {
    heading(p, col, "Description", None);
    body(p, col, &pr.description, links);
}

fn reviewers(p: &mut Painter<'_>, col: &mut Column, pr: &PullRequest) {
    let roles = p.roles();
    heading(p, col, "Reviewers", Some(pr.reviewers.len()));
    let row_h = p.px(size::ROW_WORKTREE);
    let chip_h = p.px(size::CHIP_H);
    let body = p.style(Type::Body);
    if pr.reviewers.is_empty() {
        let ty = p.style(Type::Label);
        if col.shows(row_h) {
            p.text_fit(
                "No reviewers",
                &ty,
                col.x,
                col.y,
                row_h,
                col.w,
                roles.text_3,
            );
        }
        col.y += row_h;
    }
    for reviewer in &pr.reviewers {
        if col.shows(row_h) {
            let tone = decision_tone(&reviewer.state, roles);
            let label = reviewer.state.replace('_', " ").to_lowercase();
            let w = p.chip_width(&label, true);
            let chip = Rect::new(col.x + col.w - w, col.y + (row_h - chip_h) / 2.0, w, chip_h);
            p.chip_box(chip, &label, tone, true, false);
            let room = (chip.x - col.x - p.sp(space::SM)).max(0.0);
            p.text_fit(&reviewer.name, &body, col.x, col.y, row_h, room, roles.text);
        }
        col.y += row_h;
    }
    col.y += p.sp(space::LG);
}

fn comments(p: &mut Painter<'_>, col: &mut Column, pr: &PullRequest, links: &mut Links) {
    let roles = p.roles();
    heading(p, col, "Comments", Some(pr.comments.len()));
    let line = p.line(Type::Body);
    let label = p.style(Type::Label);
    let label_h = p.line(Type::Label);
    if pr.comments.is_empty() {
        if col.shows(line) {
            p.text_fit(
                "No comments",
                &label,
                col.x,
                col.y,
                line,
                col.w,
                roles.text_3,
            );
        }
        col.y += line;
    }
    for comment in &pr.comments {
        if col.shows(label_h) {
            let author = p.text(
                &comment.author,
                &p.bold(Type::Label),
                col.x,
                col.y,
                label_h,
                roles.text,
            );
            p.text_fit(
                &comment.created_at,
                &label,
                col.x + author + p.sp(space::SM),
                col.y,
                label_h,
                (col.w - author - p.sp(space::SM)).max(0.0),
                roles.text_3,
            );
        }
        col.y += label_h;
        body(p, col, &comment.body, links);
        col.y += p.sp(space::MD);
    }
}

fn threads(
    p: &mut Painter<'_>,
    col: &mut Column,
    pr: &PullRequest,
    filter: pr::ThreadFilter,
    links: &mut Links,
) {
    let roles = p.roles();
    let matching = pr
        .threads
        .iter()
        .filter(|t| filter.shows(t.resolved))
        .count();
    heading(p, col, "Review threads", Some(matching));
    let control_h = p.px(size::CONTROL_H);
    let button_style = p.style(Type::Label);
    let button_w = (p.measure(filter.label(), &button_style) + p.sp(space::MD) * 2.0).min(col.w);
    let r = Rect::new(col.x + col.w - button_w, col.y, button_w, control_h);
    let control = Control::new(
        p.id("pr-thread-filter"),
        r,
        Hit::Surface(SurfaceHit::Action(3)),
    );
    if col.shows(control_h) {
        p.button(control, filter.label(), ButtonKind::Outline);
    }
    col.y += control_h + p.sp(space::SM);
    if matching == 0 {
        let line = p.line(Type::Body);
        if col.shows(line) {
            let label = p.style(Type::Label);
            let empty = if pr.threads.is_empty() {
                "No review threads"
            } else {
                "No threads match this filter"
            };
            p.text_fit(empty, &label, col.x, col.y, line, col.w, roles.text_3);
        }
        col.y += line;
        return;
    }
    for (path, threads) in pr::threads_by_file(pr, filter) {
        let title_h = p.line(Type::Label);
        if col.shows(title_h) {
            let title = p.bold(Type::Label);
            p.text_fit(path, &title, col.x, col.y, title_h, col.w, roles.text);
        }
        col.y += title_h;
        for thread in threads {
            let status = if thread.resolved {
                "resolved"
            } else {
                "unresolved"
            };
            let line_ref = thread
                .line
                .map(|n| format!(" · line {n}"))
                .unwrap_or_default();
            let meta = format!("{status}{line_ref}");
            let meta_h = p.line(Type::Caption);
            if col.shows(meta_h) {
                let style = p.style(Type::Caption);
                let tone = if thread.resolved {
                    roles.text_3
                } else {
                    roles.warn.fg
                };
                p.text_fit(&meta, &style, col.x, col.y, meta_h, col.w, tone);
            }
            col.y += meta_h;
            for comment in &thread.comments {
                let author_h = p.line(Type::Label);
                if col.shows(author_h) {
                    let author = p.bold(Type::Label);
                    p.text_fit(
                        &comment.author,
                        &author,
                        col.x,
                        col.y,
                        author_h,
                        col.w,
                        roles.text_2,
                    );
                }
                col.y += author_h;
                body(p, col, &comment.body, links);
                col.y += p.sp(space::XS);
            }
            col.y += p.sp(space::SM);
        }
        col.y += p.sp(space::SM);
    }
}
