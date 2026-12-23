//! The sidebar: a frame with a header (and the empty / loading / error
//! states) and a virtualised list of rows that scrolls by transform.

use thegn_gfx::{ListId, Rect};

use super::{ids, ix_hash};
use crate::app::{App, Focus};
use crate::hit::Hit;
use crate::layout;
use crate::model::{Badges, RowKind, SessionState};
use crate::net::ConnState;
use crate::sidebar_state::{
    ChipKind, CiState, PrState, Tier, fit_chips, summon_digits, sync_label,
};
use crate::surfaces::stale;
use crate::ui::hash::InputHasher;
use crate::ui::list::VirtualList;
use crate::ui::painter::{Painter, Sense};
use crate::ui::tokens::{Roles, Type, border, radius, size, space, z};
use crate::ui::widgets::{Control, Icon};
use crate::ui::zone::{BuildCx, Placement, Tracked, Zone};

fn sidebar_focused(a: &App) -> bool {
    a.focus == Focus::Sidebar && a.palette.is_none()
}

fn hash_conn_kind(h: &mut InputHasher, c: &ConnState) {
    match c {
        ConnState::Connected => h.put(&0u8),
        ConnState::Demo => h.put(&1u8),
        ConnState::Connecting => h.put(&2u8),
        ConnState::Reconnecting(s) => h.put(&3u8).put(s),
        ConnState::Failed(s) => h.put(&4u8).put(s),
        ConnState::AwaitingApproval => h.put(&5u8),
    };
}

/// The sidebar's frame, header and empty states.
#[derive(Default)]
pub struct SidebarFrame;

impl Zone for SidebarFrame {
    fn list(&self) -> ListId {
        ids::SIDEBAR
    }

    fn name(&self) -> &'static str {
        "sidebar"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        cx.layout.sidebar.map(|r| Placement {
            z: z::CHROME,
            clip: Some(r),
            translate: [0.0, 0.0],
        })
    }

    /// Slides in from the left edge when just shown (a uniform, not a rebuild).
    fn motion_offset(&mut self, cx: &BuildCx<'_>) -> [f32; 2] {
        [
            cx.layout
                .sidebar
                .map_or(0.0, |r| cx.app.motion.sidebar_offset(r.w)),
            0.0,
        ]
    }

    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher) {
        let a = cx.app;
        h.opt_rect(cx.layout.sidebar)
            .put(&sidebar_focused(a))
            .put(&a.worktrees.len())
            .put(&a.rows.is_empty());
        hash_conn_kind(h, &a.conn);
        // The filter line, and the note under the rows (it follows their height).
        h.put(&a.filter_active())
            .put(&a.sb.filter_editing)
            .put(&a.sb.filter.text())
            .put(&a.sb.filter.caret())
            .put(&a.sb.filter.selection());
        h.put(
            &a.sidebar_stale()
                .map(|st| stale::as_of(st.since_ms, a.wall_now_ms())),
        );
        h.put(&a.sidebar_detail_available())
            .f32(a.sidebar_geometry.content_height() + (space::SM * cx.layout.scale).round());
        ix_hash(h, cx, |x| x == Hit::SidebarFilterClear);
    }

    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>) {
        let Some(r) = cx.layout.sidebar else { return };
        let a = cx.app;
        let roles = p.roles();
        p.fill(r, roles.panel);
        p.vline(r.x + r.w - p.hair(), r.y, r.h, roles.border);
        let hh = p.px(size::SECTION_HEADER_H);
        let pad = p.sp(space::LG);
        let title_color = if sidebar_focused(a) {
            roles.accent_text
        } else {
            roles.text_3
        };
        let id = p.id("header");
        p.area(id, Rect::new(r.x, r.y, r.w, hh), Hit::SidebarHeader);
        if a.filter_active() {
            filter_line(p, a, Rect::new(r.x, r.y, r.w, hh));
        } else {
            let mut count = a.worktrees.len().to_string();
            if let Some(st) = a.sidebar_stale() {
                // The fullest wording that leaves the title room, else less.
                let ty = p.style(Type::Overline);
                let room = (r.w - 2.0 * pad) * size::STALE_LABEL_FRAC;
                let as_of = stale::as_of(st.since_ms, a.wall_now_ms());
                let short = as_of.trim_start_matches("as of ").to_string();
                count = [
                    format!("{count} · {as_of}"),
                    as_of,
                    short,
                    "stale".to_string(),
                ]
                .into_iter()
                .find(|c| p.measure(c, &ty) <= room)
                .unwrap_or(count);
            }
            p.section_header(
                "WORKTREES",
                Some(&count),
                r.x + pad,
                r.y,
                r.w - 2.0 * pad,
                hh,
                title_color,
            );
        }
        if a.rows.is_empty() {
            let list = layout::sidebar_list(r, cx.layout.scale);
            let (title, lines, color): (&str, Vec<&str>, _) = match &a.conn {
                ConnState::Connected | ConnState::Demo => (
                    "No worktrees",
                    vec!["Create one to get started"],
                    roles.text_2,
                ),
                ConnState::Connecting => {
                    ("Connecting…", vec!["Waiting for the daemon"], roles.text_2)
                }
                ConnState::Reconnecting(_) => (
                    "Reconnecting…",
                    vec!["The connection dropped; retrying"],
                    roles.warn.fg,
                ),
                ConnState::Failed(_) => (
                    "Can't reach the daemon",
                    vec!["Retrying with backoff"],
                    roles.error.fg,
                ),
                ConnState::AwaitingApproval => (
                    "Waiting for approval",
                    vec!["An operator must approve this browser"],
                    roles.warn.fg,
                ),
            };
            p.empty_state(list, title, &lines, color);
        } else if matches!(a.conn, ConnState::Connected) && !a.sidebar_detail_available() {
            // A daemon without the sidebar topic: the rows are the roster alone.
            let list = layout::sidebar_list(r, cx.layout.scale);
            let total = a.sidebar_geometry.content_height() + (space::SM * cx.layout.scale).round();
            let note = p.style(Type::Caption);
            let lines = p.wrap(
                "Git and review badges: not available on this daemon",
                &note,
                r.w - 2.0 * pad,
                2,
            );
            let line = p.line(Type::Caption);
            let (y, h) = (list.y + total, lines.len() as f32 * line + p.sp(space::SM));
            if y + h <= list.y + list.h {
                for (i, text) in lines.iter().enumerate() {
                    p.text_fit(
                        text,
                        &note,
                        r.x + pad,
                        y + i as f32 * line,
                        line,
                        r.w - 2.0 * pad,
                        roles.text_3,
                    );
                }
            }
        }
    }
}

/// The filter line in the header: a prompt, the editor, and a clear button.
fn filter_line(p: &mut Painter<'_>, a: &App, header: Rect) {
    let roles = p.roles();
    let (pad, tight) = (p.sp(space::LG), p.sp(space::XS));
    let btn = p.px(size::ICON_BUTTON);
    let clear = Rect::new(
        header.x + header.w - pad - btn,
        header.y + ((header.h - btn) / 2.0).round(),
        btn,
        btn,
    );
    let field = Rect::new(
        header.x + pad,
        header.y + tight,
        (clear.x - tight - header.x - pad).max(0.0),
        header.h - 2.0 * tight,
    );
    let edge = if a.sb.filter_editing {
        roles.accent
    } else {
        roles.border
    };
    let hair = p.hair();
    p.rquad(field, roles.raised, edge, hair, radius::MD);
    let prompt = p.style(Type::MonoLabel);
    let inner = p.sp(space::SM);
    let sw = p.text(
        "/",
        &prompt,
        field.x + inner,
        field.y,
        field.h,
        roles.text_3,
    );
    let ix = field.x + inner + sw + tight;
    p.text_input(
        Rect::new(
            ix,
            field.y,
            (field.x + field.w - ix - inner).max(0.0),
            field.h,
        ),
        &a.sb.filter,
        "filter worktrees",
        a.sb.filter_editing,
    );
    let cid = p.id("clear");
    p.icon_button(
        Control::new(cid, clear, Hit::SidebarFilterClear),
        Icon::Close,
        roles.text_3,
    );
}

/// The sidebar's rows.
pub struct SidebarRows {
    rows: Tracked<Vec<crate::model::SidebarRow>>,
    attached: Tracked<Vec<String>>,
    ringing: Tracked<Vec<String>>,
    list: VirtualList,
    heights_for: u64,
    window: std::ops::Range<usize>,
}

impl Default for SidebarRows {
    fn default() -> Self {
        Self {
            rows: Tracked::new(),
            attached: Tracked::new(),
            ringing: Tracked::new(),
            list: VirtualList::new(),
            heights_for: u64::MAX,
            window: 0..0,
        }
    }
}

impl SidebarRows {
    /// The worktrees with a pane that rang while out of sight, sorted.
    fn ringing_worktrees(a: &App) -> Vec<String> {
        let mut v: Vec<String> = a
            .panes
            .values()
            .filter(|p| p.attention)
            .filter_map(|p| p.worktree.clone())
            .collect();
        v.sort();
        v.dedup();
        v
    }

    fn attached_sessions(a: &App) -> Vec<String> {
        let mut v: Vec<String> = a.panes.values().filter_map(|p| p.session.clone()).collect();
        v.sort();
        v
    }
}

impl Zone for SidebarRows {
    fn list(&self) -> ListId {
        ids::SIDEBAR_ROWS
    }

    fn name(&self) -> &'static str {
        "sidebar rows"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        let side = cx.layout.sidebar?;
        let list = layout::sidebar_list(side, cx.layout.scale);
        Some(Placement {
            z: z::CHROME,
            clip: Some(list),
            translate: [0.0, 0.0 - cx.app.scroll.round()],
        })
    }

    fn motion_offset(&mut self, cx: &BuildCx<'_>) -> [f32; 2] {
        [
            cx.layout
                .sidebar
                .map_or(0.0, |r| cx.app.motion.sidebar_offset(r.w)),
            0.0,
        ]
    }

    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher) {
        let (a, l) = (cx.app, cx.layout);
        let Some(side) = l.sidebar else { return };
        let rows_ver = self.rows.observe(&a.rows);
        let list = layout::sidebar_list(side, l.scale);
        // Heights only change with the rows or the scale.
        let key = {
            let mut k = InputHasher::new();
            k.put(&rows_ver).f32(l.scale);
            k.finish()
        };
        if key != self.heights_for {
            self.list.set_heights(a.sidebar_geometry.heights());
            self.heights_for = key;
        }
        // The rows to build: sticky, so a pixel scroll within the overscan
        // changes nothing here and only the transform moves.
        let scroll = a.scroll.round();
        let overscan = list.h / 2.0;
        self.window = self.list.window(scroll, list.h, overscan);
        h.put(&rows_ver)
            .opt_rect(Some(side))
            .put(&self.window.start)
            .put(&self.window.end);
        h.put(&self.attached.observe(&Self::attached_sessions(a)));
        let mut ringing: Vec<&str> = a
            .panes
            .values()
            .filter(|p| p.attention)
            .filter_map(|p| p.session.as_deref())
            .collect();
        ringing.sort_unstable();
        h.put(&ringing);
        h.put(&sidebar_focused(a)).put(&a.selected);
        h.put(&self.ringing.observe(&Self::ringing_worktrees(a)));
        h.put(&a.sidebar_stale().is_some());
        h.put(&a.drag_view().map(|d| (d.from, d.over, d.ok)));
        ix_hash(h, cx, |x| {
            matches!(
                x,
                Hit::SidebarRow(_) | Hit::SidebarPlus(_) | Hit::SidebarEmpty
            )
        });
    }

    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>) {
        let (a, l) = (cx.app, cx.layout);
        let Some(side) = l.sidebar else { return };
        let viewport = layout::sidebar_list(side, l.scale);
        // The rows scroll by list transform, so their regions live in scroll
        // space; the zone's screen-space clip is not their bound.
        p.set_bounds(None);
        let row_rect = |i| {
            Rect::new(
                side.x,
                viewport.y + a.sidebar_geometry.top(i),
                side.w,
                a.sidebar_geometry.height(i),
            )
        };
        let roles = p.roles();
        // The detail behind the badges is the last one known, not live: the
        // rows are drawn dimmer (the header says since when).
        if a.sidebar_stale().is_some() {
            p.set_dim(size::STALE_DIM);
        }
        let focused_list = sidebar_focused(a);
        let digits = focused_list.then(|| summon_digits(&a.rows));
        let (body, label, group) = (
            p.style(Type::Body),
            p.style(Type::Label),
            p.bold(Type::Label),
        );
        let eid = p.id("empty");
        p.area(eid, viewport, Hit::SidebarEmpty);
        let pad = p.sp(space::LG);
        let tab = p.sp(space::MD);
        let ringing = Self::ringing_worktrees(a);
        for i in self.window.clone() {
            let Some(row) = a.rows.get(i) else {
                continue;
            };
            let r = row_rect(i);
            let selected = a.selected.as_ref() == Some(&row.key);
            let band = Rect::new(
                r.x + p.sp(space::XS),
                r.y + p.hair(),
                r.w - 2.0 * p.sp(space::XS),
                r.h - 2.0 * p.hair(),
            );
            let rid = p.id(&row.key);
            let plus_rect = layout::row_plus(r, l.scale);
            let is_wt = matches!(row.kind, RowKind::Worktree { .. });
            let plus_hit = Hit::SidebarPlus(i);
            let hot = p.is_hover(Hit::SidebarRow(i)) || (is_wt && p.is_hover(plus_hit));
            p.list_row(
                Control::new(rid, r, Hit::SidebarRow(i)).selected(selected),
                band,
                focused_list,
                hot,
            );
            let x = r.x + pad + f32::from(row.depth) * tab;
            let right = r.x + r.w - pad;
            match &row.kind {
                RowKind::Repo {
                    name,
                    worktrees,
                    collapsed,
                } => {
                    let g = Rect::new(x - p.sp(space::XS), r.y, p.px(size::ICON_BUTTON), r.h);
                    p.icon(
                        if *collapsed {
                            Icon::ChevronRight
                        } else {
                            Icon::ChevronDown
                        },
                        g,
                        roles.text_3,
                    );
                    let c = worktrees.to_string();
                    let cw = p.text_right(&c, &label, right, r.y, r.h, roles.text_3);
                    let mut digit_w = 0.0;
                    if let Some(d) = digits
                        .as_ref()
                        .and_then(|digits| digits.get(i))
                        .copied()
                        .flatten()
                    {
                        digit_w = p.text_right(
                            &d.to_string(),
                            &label,
                            right - cw - p.sp(space::SM),
                            r.y,
                            r.h,
                            roles.text_3,
                        );
                    }
                    let tx = x + p.px(size::ICON_BUTTON);
                    let digit_gap = if digit_w > 0.0 { p.sp(space::SM) } else { 0.0 };
                    p.text_fit(
                        &name.to_uppercase(),
                        &group,
                        tx,
                        r.y,
                        r.h,
                        right - tx - cw - p.sp(space::SM) - digit_w - digit_gap,
                        roles.text_2,
                    );
                }
                RowKind::Other { count } => {
                    let c = count.to_string();
                    let cw = p.text_right(&c, &label, right, r.y, r.h, roles.text_3);
                    p.text_fit(
                        "OTHER SESSIONS",
                        &group,
                        x,
                        r.y,
                        r.h,
                        right - x - cw - p.sp(space::SM),
                        roles.text_2,
                    );
                }
                RowKind::Folder {
                    name,
                    count,
                    collapsed,
                    ..
                } => {
                    let g = Rect::new(x - p.sp(space::XS), r.y, p.px(size::ICON_BUTTON), r.h);
                    p.icon(
                        if *collapsed {
                            Icon::ChevronRight
                        } else {
                            Icon::ChevronDown
                        },
                        g,
                        roles.text_3,
                    );
                    let c = count.to_string();
                    let cw = p.text_right(&c, &label, right, r.y, r.h, roles.text_3);
                    let tx = x + p.px(size::ICON_BUTTON);
                    p.text_fit(
                        name,
                        &body,
                        tx,
                        r.y,
                        r.h,
                        right - tx - cw - p.sp(space::SM),
                        roles.text_2,
                    );
                }
                RowKind::Worktree {
                    path,
                    branch,
                    live,
                    badges,
                    ..
                } => {
                    let main = branch == "main" || branch == "master";
                    let mark = p.px(size::DOT);
                    let my = (r.y + (r.h - mark) / 2.0).round();
                    let tier = if ringing.contains(path) {
                        badges.tier.or_more_urgent(Tier::Waiting)
                    } else {
                        badges.tier
                    };
                    match tier_color(tier, roles) {
                        // Something to report: a filled dot in its colour.
                        Some(color) => p.dot(x + mark / 2.0, r.y + r.h / 2.0, mark, color),
                        // Nothing: the hollow ring, teal for home, purple for the rest.
                        None => {
                            let tone = if main { roles.teal } else { roles.purple };
                            let bw = p.px(border::STRONG).max(p.hair());
                            p.rquad(
                                Rect::new(x, my, mark, mark),
                                thegn_gfx::Rgba::TRANSPARENT,
                                tone.fill,
                                bw,
                                radius::XS,
                            );
                        }
                    }
                    let show_plus = hot || selected;
                    let mut text_right = right;
                    let pid = rid.child("plus");
                    let pr = p.interactive(
                        pid,
                        plus_rect,
                        plus_hit,
                        Sense {
                            enabled: true,
                            focusable: false,
                        },
                    );
                    if show_plus {
                        p.state_wash(&pr, radius::SM);
                        let c = p.content_color(&pr, roles.text_2);
                        p.icon(Icon::Plus, plus_rect, c);
                        text_right = plus_rect.x - p.sp(space::SM);
                    }
                    if let Some(d) = digits
                        .as_ref()
                        .and_then(|digits| digits.get(i))
                        .copied()
                        .flatten()
                    {
                        let dw = p.text_right(
                            &d.to_string(),
                            &label,
                            text_right,
                            r.y,
                            r.h,
                            roles.text_3,
                        );
                        text_right -= dw + p.sp(space::SM);
                    }
                    let color = if selected { roles.text } else { roles.text_2 };
                    let tx = x + mark + p.sp(space::SM);
                    let gap = p.sp(space::SM);
                    let star = if badges.pinned {
                        p.measure("★", &label) + p.sp(space::XS)
                    } else {
                        0.0
                    };
                    let branch_w = p.measure(branch, &body);
                    let chips = row_chips(p, *live, badges, &label, mark);
                    // The branch is kept whole while the chips can give way: they
                    // drop from the least important end before it is clipped.
                    let room = (text_right - tx - branch_w - star - gap).max(0.0);
                    let kept = fit_chips(&chips, room, gap);
                    let mut cursor = text_right;
                    for kind in kept.iter().rev() {
                        let w = chips
                            .iter()
                            .find(|(k, _)| k == kind)
                            .map_or(0.0, |(_, w)| *w);
                        paint_chip(p, *kind, cursor - w, w, r, badges, *live, &label, mark);
                        cursor -= w + gap;
                    }
                    // `cursor` is where the chips (if any) begin, less a gap.
                    let room_text = (cursor - tx - star).max(0.0);
                    let drawn = p.text_fit(branch, &body, tx, r.y, r.h, room_text, color);
                    if badges.pinned {
                        p.text(
                            "★",
                            &label,
                            tx + drawn + p.sp(space::XS),
                            r.y,
                            r.h,
                            roles.accent_text,
                        );
                    }
                }
                RowKind::Session {
                    id,
                    label: text,
                    state,
                    ..
                } => {
                    let cy = r.y + r.h / 2.0;
                    let d = p.px(size::DOT);
                    match state {
                        SessionState::Live => p.dot(x + d / 2.0, cy, d, roles.success.fill),
                        SessionState::Active => {
                            p.dot(x + d / 2.0, cy, d + p.sp(space::SM), roles.teal.bg);
                            p.dot(x + d / 2.0, cy, d, roles.teal.fill);
                        }
                        SessionState::Waiting => p.dot(x + d / 2.0, cy, d, roles.warn.fill),
                        SessionState::Done => p.dot(x + d / 2.0, cy, d, roles.text_3),
                        SessionState::Exited => p.ring(x + d / 2.0, cy, d, roles.text_off),
                    }
                    let attached = cx
                        .app
                        .panes
                        .values()
                        .any(|pn| pn.session.as_deref() == Some(id.as_str()));
                    if cx
                        .app
                        .panes
                        .values()
                        .any(|pn| pn.attention && pn.session.as_deref() == Some(id.as_str()))
                    {
                        p.ring(x + d / 2.0, cy, d + p.sp(space::XS), roles.warn.fill);
                    }
                    let mut text_right = right;
                    if attached {
                        let bar = Rect::new(
                            r.x + p.sp(space::XXS),
                            r.y + p.sp(space::XS),
                            p.px(size::ACCENT_BAR),
                            r.h - 2.0 * p.sp(space::XS),
                        );
                        p.rounded(bar, roles.accent, radius::XS);
                    }
                    if *state == SessionState::Exited {
                        let w = p.text_right("exited", &label, right, r.y, r.h, roles.text_off);
                        text_right = right - w - p.sp(space::SM);
                    }
                    let color = match (selected, state) {
                        (_, SessionState::Exited) => roles.text_off,
                        (true, _) => roles.text,
                        _ => roles.text_2,
                    };
                    let tx = x + d + p.sp(space::SM);
                    p.text_fit(text, &body, tx, r.y, r.h, text_right - tx, color);
                }
            }
        }
        if let Some(d) = a.drag_view() {
            let line = p.px(border::STRONG).max(p.hair());
            let tone = if d.ok { roles.accent } else { roles.error.fill };
            if d.from < self.list.len() {
                let from = row_rect(d.from);
                let band = Rect::new(
                    from.x + p.sp(space::XS),
                    from.y + p.hair(),
                    from.w - 2.0 * p.sp(space::XS),
                    from.h - 2.0 * p.hair(),
                );
                p.rounded(band, roles.hover, radius::MD);
            }
            if let Some(o) = d.over.filter(|o| *o < self.list.len())
                && let Some(row) = a.rows.get(o)
            {
                let over = row_rect(o);
                if matches!(row.kind, RowKind::Worktree { .. }) {
                    // The insertion rule: the dragged worktree lands above this row.
                    p.fill(
                        Rect::new(
                            over.x + p.sp(space::XS),
                            over.y - line / 2.0,
                            over.w - 2.0 * p.sp(space::XS),
                            line,
                        ),
                        tone,
                    );
                } else {
                    p.outline(
                        Rect::new(
                            over.x + p.sp(space::XS),
                            over.y + p.hair(),
                            over.w - 2.0 * p.sp(space::XS),
                            over.h - 2.0 * p.hair(),
                        ),
                        tone,
                        radius::MD,
                    );
                }
            }
        }
    }
}

/// The colour of a tier's dot, `None` for nothing to report.
fn tier_color(tier: Tier, roles: &Roles) -> Option<thegn_gfx::Rgba> {
    match tier {
        Tier::Blocked | Tier::Failure => Some(roles.error.fill),
        Tier::Waiting => Some(roles.warn.fill),
        Tier::Ready => Some(roles.success.fill),
        Tier::Working => Some(roles.text),
        Tier::Idle => None,
    }
}

/// The chips a worktree row can show and the width each needs, in display
/// order (left to right).
fn row_chips(
    p: &mut Painter<'_>,
    live: usize,
    b: &Badges,
    label: &thegn_gfx::TextStyle,
    dot: f32,
) -> Vec<(ChipKind, f32)> {
    let mut v = Vec::new();
    if live > 0 {
        let w = p.badge_width(&live.to_string(), label);
        v.push((ChipKind::Live, w));
    }
    let sync = sync_label(b.ahead, b.behind);
    if !sync.is_empty() {
        let w = p.measure(&sync, label);
        v.push((ChipKind::Sync, w));
    }
    if b.dirty > 0 {
        let w = dot + p.sp(space::XS) + p.measure(&b.dirty.to_string(), label);
        v.push((ChipKind::Dirty, w));
    }
    if let Some(pr) = b.pr {
        let w = p.measure(&format!("#{}", pr.number), label);
        v.push((ChipKind::Pr, w));
    }
    if b.ci.is_some() {
        v.push((ChipKind::Ci, dot));
    }
    v
}

/// Draw one chip in `[x, x + w)` of row `r`.
#[allow(clippy::too_many_arguments)]
fn paint_chip(
    p: &mut Painter<'_>,
    kind: ChipKind,
    x: f32,
    w: f32,
    r: Rect,
    b: &Badges,
    live: usize,
    label: &thegn_gfx::TextStyle,
    dot: f32,
) {
    let roles = p.roles();
    let cy = r.y + r.h / 2.0;
    match kind {
        ChipKind::Live => {
            p.badge(&live.to_string(), label, x, r.y, r.h, roles.success);
        }
        ChipKind::Sync => {
            let color = if b.behind > 0 {
                roles.warn.fg
            } else {
                roles.text_2
            };
            p.text(&sync_label(b.ahead, b.behind), label, x, r.y, r.h, color);
        }
        ChipKind::Dirty => {
            p.dot(x + dot / 2.0, cy, dot, roles.warn.fill);
            p.text(
                &b.dirty.to_string(),
                label,
                x + dot + p.sp(space::XS),
                r.y,
                r.h,
                roles.warn.fg,
            );
        }
        ChipKind::Pr => {
            if let Some(pr) = b.pr {
                let color = match pr.state {
                    PrState::Open => roles.success.fg,
                    PrState::Draft => roles.text_3,
                    PrState::Merged => roles.purple.fg,
                    PrState::Closed => roles.error.fg,
                };
                p.text(&format!("#{}", pr.number), label, x, r.y, r.h, color);
            }
        }
        ChipKind::Ci => {
            let color = match b.ci {
                Some(CiState::Pass) => roles.success.fill,
                Some(CiState::Fail) => roles.error.fill,
                Some(CiState::Running) => roles.warn.fill,
                Some(CiState::Pending) | None => roles.text_3,
            };
            p.dot(x + w / 2.0, cy, dot, color);
        }
    }
}

/// The sidebar's scrollbar: its own tiny list, because the thumb moves with
/// every scroll and the rows must not.
#[derive(Default)]
pub struct SidebarBar;

fn hovering_list(h: Hit) -> bool {
    matches!(
        h,
        Hit::SidebarRow(_) | Hit::SidebarPlus(_) | Hit::SidebarEmpty
    )
}

impl SidebarBar {
    fn content_height(cx: &BuildCx<'_>) -> f32 {
        cx.app.sidebar_geometry.content_height() + (space::SM * cx.layout.scale).round()
    }
}

impl Zone for SidebarBar {
    fn list(&self) -> ListId {
        ids::SIDEBAR_BAR
    }

    fn name(&self) -> &'static str {
        "sidebar scrollbar"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        let side = cx.layout.sidebar?;
        let list = layout::sidebar_list(side, cx.layout.scale);
        let visible = hovering_list(cx.ix.hover) && Self::content_height(cx) > list.h;
        visible.then_some(Placement {
            z: z::PANE_TOP,
            clip: Some(list),
            translate: [0.0, 0.0],
        })
    }

    fn motion_offset(&mut self, cx: &BuildCx<'_>) -> [f32; 2] {
        [
            cx.layout
                .sidebar
                .map_or(0.0, |r| cx.app.motion.sidebar_offset(r.w)),
            0.0,
        ]
    }

    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher) {
        let Some(side) = cx.layout.sidebar else {
            return;
        };
        h.rect(side)
            .f32(cx.app.scroll.round())
            .f32(Self::content_height(cx));
    }

    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>) {
        let Some(side) = cx.layout.sidebar else {
            return;
        };
        let list = layout::sidebar_list(side, cx.layout.scale);
        p.scrollbar(list, Self::content_height(cx), cx.app.scroll.round(), true);
    }
}
