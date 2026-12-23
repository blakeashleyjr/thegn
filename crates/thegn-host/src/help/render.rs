//! Help-page rendering: the markdown AST flowed into styled [`Line`]s at a
//! target width, with a table of link positions (for the overlay's link
//! cursor) and heading positions (for search jump-to-section).
//!
//! Owns its own word-flow instead of `seg::wrap` because links must stay
//! addressable after wrapping: every link becomes a single unbreakable atom
//! (spaces in its label swap to NBSP), so one link maps to one seg on one
//! known line.

use unicode_width::UnicodeWidthStr;

use crate::chrome::S;
use crate::seg::{Line, Seg, Tok, Under, seg, sp};
use thegn_core::help::{Block, Inline, LinkTarget, markdown};

/// One rendered link: the physical line its seg starts on, in link order.
#[derive(Debug, Clone)]
pub struct LinkSpan {
    pub line: usize,
    pub target: LinkTarget,
    /// Kept for future status-line display; exercised by tests today.
    #[allow(dead_code)]
    pub label: String,
}

/// A page flowed at one width.
#[derive(Debug, Clone, Default)]
pub struct RenderedPage {
    pub lines: Vec<Line>,
    pub links: Vec<LinkSpan>,
    /// `(line, plain heading text)`, for search's jump-to-section.
    pub headings: Vec<(usize, String)>,
}

/// One unbreakable flow unit.
struct Atom {
    seg: Seg,
    link: Option<usize>,
    space: bool,
}

/// A seg with `base`'s style and new `text`. Copies the style fields one by
/// one instead of cloning `base`, which would also copy `base.text`: the
/// hard-split calls this once per row with the whole oversized token as
/// `base`, so that clone made the split quadratic.
fn seg_like(base: &Seg, text: &str) -> Seg {
    Seg {
        text: text.to_string(),
        fg: base.fg,
        bg: base.bg,
        bold: base.bold,
        italic: base.italic,
        strike: base.strike,
        under: base.under,
        caret: base.caret,
    }
}

/// `seg::take_cols` for the start of a row: never empty for non-empty
/// text. A grapheme wider than the whole row is taken alone; this is the only
/// case where the returned row may exceed `width`, and `draw_line` truncates it.
/// Taking it instead of yielding nothing keeps every wrapping loop progressing.
fn take_row_cols(text: &str, width: usize) -> &str {
    let chunk = crate::seg::take_cols(text, width);
    if chunk.is_empty() {
        finl_unicode::grapheme_clusters::Graphemes::new(text)
            .next()
            .unwrap_or(text)
    } else {
        chunk
    }
}

/// Split text into display-width-bounded rows without dropping any characters.
fn wrap_cols(text: &str, width: usize) -> Vec<&str> {
    if text.is_empty() {
        return vec![""];
    }
    let mut rows = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let row = take_row_cols(rest, width);
        rows.push(row);
        rest = &rest[row.len()..];
    }
    rows
}

/// Split plain text into alternating space / word atoms with `base`'s style.
fn split_runs(text: &str, base: &Seg, out: &mut Vec<Atom>) {
    let mut rest = text;
    while !rest.is_empty() {
        let is_space = rest.starts_with(' ');
        let end = rest
            .find(|c: char| (c == ' ') != is_space)
            .unwrap_or(rest.len());
        let (tok, r) = rest.split_at(end);
        out.push(Atom {
            seg: seg_like(base, tok),
            link: None,
            space: is_space,
        });
        rest = r;
    }
}

/// Convert a span run to atoms. `muted` restyles body text for quotes;
/// `next_link` numbers links page-globally; `selected` inverts that link.
fn atoms(
    spans: &[Inline],
    muted: bool,
    next_link: &mut usize,
    selected: Option<usize>,
    links: &mut Vec<(usize, LinkTarget, String)>,
    out: &mut Vec<Atom>,
) {
    let body_tok = if muted {
        Tok::Slot(S::Dim)
    } else {
        Tok::Slot(S::Text)
    };
    for span in spans {
        match span {
            Inline::Text(t) => {
                let base = if muted {
                    seg(body_tok, "").italic()
                } else {
                    seg(body_tok, "")
                };
                split_runs(t, &base, out);
            }
            Inline::Bold(t) => split_runs(t, &seg(body_tok, "").bold(), out),
            Inline::Italic(t) => split_runs(t, &seg(body_tok, "").italic(), out),
            // Inline code stays one atom so its raised chip never wraps
            // mid-token; spaces become NBSP (width 1, renders as a space).
            Inline::Code(t) => out.push(Atom {
                seg: seg(Tok::Slot(S::Text), t.replace(' ', "\u{a0}")).bg(Tok::Slot(S::Raise)),
                link: None,
                space: false,
            }),
            Inline::Link { target, label } => {
                let idx = *next_link;
                *next_link += 1;
                let styled = if selected == Some(idx) {
                    seg(Tok::Slot(S::Accent), label.replace(' ', "\u{a0}"))
                        .bg(Tok::SelAccent)
                        .bold()
                } else {
                    seg(Tok::Slot(S::Accent), label.replace(' ', "\u{a0}")).under(Under::Single)
                };
                links.push((idx, target.clone(), label.clone()));
                out.push(Atom {
                    seg: styled,
                    link: Some(idx),
                    space: false,
                });
            }
        }
    }
}

/// The recorded metadata for page-global link `idx`.
///
/// `atoms` numbers links from 0 and pushes each one's metadata as it numbers
/// it, so slot `idx` holds link `idx`: an O(1) lookup instead of a scan of
/// every link on the page for each link flowed. The scan stays as a fallback
/// should that invariant ever break.
fn link_meta_for(
    meta: &[(usize, LinkTarget, String)],
    idx: usize,
) -> Option<&(usize, LinkTarget, String)> {
    meta.get(idx)
        .filter(|(i, _, _)| link_meta_candidate_matches(*i, idx))
        .or_else(|| {
            meta.iter()
                .find(|(i, _, _)| link_meta_candidate_matches(*i, idx))
        })
}

/// Whether a metadata slot's recorded index is the one being looked up,
/// counting the candidate inspected in test builds so the dense lookup's
/// linear cost can be asserted.
fn link_meta_candidate_matches(recorded: usize, idx: usize) -> bool {
    #[cfg(test)]
    LINK_META_CANDIDATES.with(|count| count.set(count.get() + 1));
    recorded == idx
}

#[cfg(test)]
thread_local! {
    static LINK_META_CANDIDATES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_link_meta_candidates() {
    LINK_META_CANDIDATES.with(|count| count.set(0));
}

#[cfg(test)]
fn link_meta_candidates_examined() -> usize {
    LINK_META_CANDIDATES.with(|count| count.get())
}

struct Flow {
    width: usize,
    lines: Vec<Line>,
    links: Vec<LinkSpan>,
    headings: Vec<(usize, String)>,
}

impl Flow {
    fn blank(&mut self) {
        if !self.lines.is_empty() && !matches!(self.lines.last(), Some(Line::Blank)) {
            self.lines.push(Line::Blank);
        }
    }

    /// Flow `atoms` into lines. `gutter` repeats on every physical line
    /// (quote bar); `lead` appears on the first line only, continuations get
    /// equal-width spaces (list bullet hang).
    fn flow(
        &mut self,
        atoms: Vec<Atom>,
        gutter: &[Seg],
        lead: &[Seg],
        link_meta: &[(usize, LinkTarget, String)],
    ) {
        let gutter_w: usize = gutter.iter().map(|s| s.text.width()).sum();
        let lead_w: usize = lead.iter().map(|s| s.text.width()).sum();
        let avail = self.width.saturating_sub(gutter_w + lead_w).max(1);

        let mut head: Vec<Seg> = gutter.iter().chain(lead.iter()).cloned().collect();
        let mut cur: Vec<Seg> = Vec::new();
        let mut cur_w = 0usize;
        let mut emitted_any = false;

        macro_rules! break_line {
            () => {{
                let mut segs = std::mem::take(&mut head);
                segs.append(&mut cur);
                self.lines.push(Line::segs(segs));
                emitted_any = true;
                head = gutter.to_vec();
                if lead_w > 0 {
                    head.push(sp(lead_w));
                }
                cur_w = 0;
            }};
        }

        let mut atom_idx = 0;
        while atom_idx < atoms.len() {
            if !atoms[atom_idx].space {
                let mut group_end = atom_idx + 1;
                while group_end < atoms.len() && !atoms[group_end].space {
                    group_end += 1;
                }
                let group_width: usize = atoms[atom_idx..group_end]
                    .iter()
                    .map(|atom| atom.seg.text.width())
                    .sum();
                if group_width <= avail && group_width > avail.saturating_sub(cur_w) && cur_w > 0 {
                    break_line!();
                }
            }
            let atom = &atoms[atom_idx];
            if atom.space {
                if cur_w == 0 {
                    atom_idx += 1;
                    continue; // no leading spaces on any line
                }
                let room = avail.saturating_sub(cur_w);
                let take = atom.seg.text.len().min(room);
                if take > 0 {
                    cur.push(seg_like(&atom.seg, &atom.seg.text[..take]));
                    cur_w += take;
                }
                atom_idx += 1;
                continue;
            }
            let w = atom.seg.text.width();
            let note_link = |flow: &mut Flow, link: Option<usize>| {
                if let Some(idx) = link
                    && flow.links.len() == idx
                {
                    let (_, target, label) =
                        link_meta_for(link_meta, idx).expect("link meta recorded at atom build");
                    flow.links.push(LinkSpan {
                        line: flow.lines.len(),
                        target: target.clone(),
                        label: label.clone(),
                    });
                }
            };
            if w <= avail.saturating_sub(cur_w) {
                note_link(self, atom.link);
                cur.push(atom.seg.clone());
                cur_w += w;
                atom_idx += 1;
                continue;
            }
            if w <= avail && cur_w > 0 {
                break_line!();
                note_link(self, atom.link);
                cur.push(atom.seg.clone());
                cur_w += w;
                atom_idx += 1;
                continue;
            }
            // Wider than a whole line: hard-split on display cells. `rest`
            // borrows the atom's text, so each row is a slice advance rather
            // than a copy of the whole remaining tail.
            let mut rest = atom.seg.text.as_str();
            while !rest.is_empty() {
                let room = avail.saturating_sub(cur_w);
                let chunk = if cur_w == 0 {
                    take_row_cols(rest, room)
                } else {
                    crate::seg::take_cols(rest, room)
                };
                if chunk.is_empty() {
                    break_line!();
                    continue;
                }
                note_link(self, atom.link);
                let chunk_len = chunk.len();
                cur.push(seg_like(&atom.seg, chunk));
                cur_w += cur.last().map(|s| s.text.width()).unwrap_or(0);
                rest = &rest[chunk_len..];
                if !rest.is_empty() {
                    break_line!();
                }
            }
            atom_idx += 1;
        }
        if !cur.is_empty() || !emitted_any {
            let mut segs = head;
            segs.append(&mut cur);
            self.lines.push(Line::segs(segs));
        }
    }

    /// Register a cell's links against the row's line, in index order.
    ///
    /// Link indices are page-global and `flow` only accepts them strictly in
    /// order (`links.len() == idx`), so a table must register every link it
    /// contains — even one clipped out of view — or every later link on the
    /// page would be skipped too. A clipped link stays cycle-able and scrolls
    /// to the right row, which is the useful behaviour anyway.
    fn note_cell_links(&mut self, atoms: &[Atom], meta: &[(usize, LinkTarget, String)]) {
        for a in atoms {
            let Some(idx) = a.link else { continue };
            if self.links.len() != idx {
                continue;
            }
            if let Some((_, target, label)) = link_meta_for(meta, idx) {
                self.links.push(LinkSpan {
                    line: self.lines.len(),
                    target: target.clone(),
                    label: label.clone(),
                });
            }
        }
    }
}

/// Clip a seg run to `cols` display cells, then pad to exactly `cols`.
fn clip_and_pad(segs: Vec<Seg>, cols: usize) -> Vec<Seg> {
    let total: usize = segs.iter().map(|s| s.text.width()).sum();
    let clipped = total > cols;
    let target = if clipped {
        cols.saturating_sub(1)
    } else {
        cols
    };
    let mut out: Vec<Seg> = Vec::new();
    let mut ellipsis_style: Option<Seg> = None;
    let mut used = 0usize;
    for s in segs {
        if used >= target {
            ellipsis_style = Some(s);
            break;
        }
        let w = s.text.width();
        if used + w <= target {
            used += w;
            ellipsis_style = Some(s.clone());
            out.push(s);
        } else {
            let chunk = crate::seg::take_cols(&s.text, target - used);
            if !chunk.is_empty() {
                used += chunk.width();
                out.push(seg_like(&s, chunk));
            }
            ellipsis_style = Some(s);
            break;
        }
    }
    if clipped && cols > 0 {
        let ellipsis = ellipsis_style
            .map(|s| seg_like(&s, "…"))
            .unwrap_or_else(|| seg(Tok::Slot(S::Text), "…"));
        if used < target {
            out.push(sp(target - used));
            used = target;
        }
        out.push(ellipsis);
        used += 1;
    }
    if used < cols {
        out.push(sp(cols - used));
    }
    out
}

/// Column widths for a table: each column's natural width, shrunk widest-first
/// until the row fits `avail`. Columns floor at 1 cell; if even that doesn't
/// fit, the row overflows and `draw_line` truncates it (never a panic).
///
/// Same result as taking one cell at a time from the widest column (the last
/// one on a tie), but computed by water level so the cost scales with the
/// column count, not with how many cells the table overflows by.
fn column_widths(natural: &[usize], avail: usize) -> Vec<usize> {
    let total: usize = natural.iter().sum();
    if total <= avail {
        return natural.to_vec();
    }
    let capped = |level: usize| -> usize { natural.iter().map(|&n| n.min(level)).sum() };
    if capped(1) > avail {
        return natural.iter().map(|&n| n.min(1)).collect();
    }
    // Highest level whose capped total fits: the shrink lowers the widest
    // columns level by level and stops at the first total that fits.
    // `capped` grows with the level, `capped(1)` fits and
    // `capped(max) == total` does not, so the level lies in `[1, max)`.
    let (mut lo, mut hi) = (1usize, natural.iter().copied().max().unwrap_or(1));
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if capped(mid) <= avail {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let level = lo;
    // Cells left over at that level go one each to the capped columns,
    // leftmost first: the one-at-a-time shrink takes the last widest column.
    let mut spare = avail - capped(level);
    natural
        .iter()
        .map(|&n| {
            if n > level && spare > 0 {
                spare -= 1;
                level + 1
            } else {
                n.min(level)
            }
        })
        .collect()
}

/// A page's blocks plus a "Referenced by" footer listing the pages that link
/// to it — the reverse edges the registry builds while validating the forward
/// ones.
///
/// Appending real [`Block`]s (rather than teaching `render_page` about
/// backlinks) means the footer's entries are ordinary links: `n`/`p` cycle
/// them and `↵` follows them, with no new machinery.
pub fn page_blocks(reg: &thegn_core::help::HelpRegistry, id: &str) -> Vec<Block> {
    let Some(page) = reg.page(id) else {
        return Vec::new();
    };
    let mut blocks = page.blocks.clone();
    let relabel = |spans: &mut [Inline]| {
        for span in spans {
            if let Inline::Link {
                target: LinkTarget::Page(target),
                label,
            } = span
                && label.as_str() == target.as_str()
                && let Some(target_page) = reg.page(target.as_str())
            {
                *label = target_page.meta.title.clone();
            }
        }
    };
    for block in &mut blocks {
        match block {
            Block::Heading { spans, .. } | Block::Para(spans) | Block::Quote(spans) => {
                relabel(spans)
            }
            Block::List(items) => {
                for item in items {
                    relabel(&mut item.spans);
                }
            }
            Block::Table { header, rows } => {
                for cell in header.iter_mut().chain(rows.iter_mut().flatten()) {
                    relabel(cell);
                }
            }
            Block::Code { .. } | Block::Rule => {}
        }
    }
    let back = reg.backlinks(id);
    if back.is_empty() {
        return blocks;
    }
    let mut spans = vec![
        Inline::Italic(crate::i18n_surface::help(
            crate::i18n_surface::HelpText::BacklinksLabel,
        )),
        Inline::Text(" ".to_string()),
    ];
    for (i, from) in back.iter().enumerate() {
        if i > 0 {
            spans.push(Inline::Text(" · ".to_string()));
        }
        spans.push(Inline::Link {
            target: LinkTarget::Page(from.clone()),
            label: reg
                .page(from)
                .map(|p| p.meta.title.clone())
                .unwrap_or_else(|| from.clone()),
        });
    }
    blocks.push(Block::Rule);
    blocks.push(Block::Para(spans));
    blocks
}

/// Flow a page's blocks at `width`. `selected_link` renders that link (by
/// page-global index) inverted for the overlay's link cursor.
pub fn render_page(blocks: &[Block], width: usize, selected_link: Option<usize>) -> RenderedPage {
    let width = width.max(8);
    let g = crate::caps::active_glyphs();
    let mut f = Flow {
        width,
        lines: Vec::new(),
        links: Vec::new(),
        headings: Vec::new(),
    };
    let mut next_link = 0usize;
    let mut meta: Vec<(usize, LinkTarget, String)> = Vec::new();

    for block in blocks {
        match block {
            Block::Heading { level, spans } => {
                f.blank();
                let text = markdown::plain(spans);
                f.headings.push((f.lines.len(), text.clone()));
                for row in wrap_cols(&text, width) {
                    let styled = match level {
                        1 => seg(Tok::Slot(S::Text), row).bold(),
                        2 => seg(Tok::Slot(S::Accent), row).bold(),
                        _ => seg(Tok::Slot(S::Ghost2), row).bold(),
                    };
                    f.lines.push(Line::segs(vec![styled]));
                }
                if *level == 1 {
                    f.lines.push(Line::Fill {
                        ch: g.box_h.chars().next().unwrap_or('-'),
                        fg: Tok::Slot(S::Ghost3),
                    });
                }
            }
            Block::Para(spans) => {
                f.blank();
                let mut a = Vec::new();
                atoms(
                    spans,
                    false,
                    &mut next_link,
                    selected_link,
                    &mut meta,
                    &mut a,
                );
                f.flow(a, &[], &[], &meta);
            }
            Block::Code { text, .. } => {
                f.blank();
                let lines: Vec<&str> = if text.is_empty() {
                    vec![""]
                } else {
                    text.lines().collect()
                };
                for line in lines {
                    let code_width = width.saturating_sub(2);
                    for row in wrap_cols(line, code_width) {
                        let pad = width.saturating_sub(row.width() + 1);
                        f.lines.push(Line::segs(vec![
                            seg(Tok::Slot(S::Dim), format!(" {row}{}", " ".repeat(pad)))
                                .bg(Tok::Slot(S::Raise)),
                        ]));
                    }
                }
            }
            Block::List(items) => {
                f.blank();
                let mut counters = [0usize; 2];
                for item in items {
                    let depth = usize::from(item.depth.min(1));
                    if depth == 0 {
                        counters[1] = 0;
                    }
                    let marker = if item.ordered {
                        counters[depth] += 1;
                        format!("{}. ", counters[depth])
                    } else {
                        format!("{} ", g.middot)
                    };
                    let mut lead = Vec::new();
                    if depth > 0 {
                        lead.push(sp(2));
                    }
                    lead.push(seg(Tok::Slot(S::Ghost2), marker));
                    let mut a = Vec::new();
                    atoms(
                        &item.spans,
                        false,
                        &mut next_link,
                        selected_link,
                        &mut meta,
                        &mut a,
                    );
                    f.flow(a, &[], &lead, &meta);
                }
            }
            Block::Quote(spans) => {
                f.blank();
                let gutter = vec![seg(Tok::Slot(S::Ghost2), format!("{} ", g.box_v))];
                let mut a = Vec::new();
                atoms(
                    spans,
                    true,
                    &mut next_link,
                    selected_link,
                    &mut meta,
                    &mut a,
                );
                f.flow(a, &gutter, &[], &meta);
            }
            Block::Table { header, rows } => {
                f.blank();
                let cols = header.len();
                if cols == 0 {
                    continue;
                }
                // Natural widths from the plain text of every cell.
                let mut cells = vec![Vec::new(); cols];
                for row in std::iter::once(header).chain(rows.iter()) {
                    for (i, cell) in row.iter().take(cols).enumerate() {
                        cells[i].push(markdown::plain(cell).width());
                    }
                }
                let mut natural: Vec<usize> = cells
                    .iter()
                    .map(|widths| widths.iter().copied().max().unwrap_or(1).max(1))
                    .collect();
                let sep = format!(" {} ", g.box_v);
                let sep_w = sep.width() * cols.saturating_sub(1);
                if cols == 2 && natural.iter().sum::<usize>() + sep_w > width {
                    for row in rows {
                        let mut a = Vec::new();
                        if let Some(key) = row.first() {
                            let key_start = a.len();
                            atoms(key, false, &mut next_link, selected_link, &mut meta, &mut a);
                            for atom in &mut a[key_start..] {
                                atom.seg = atom.seg.clone().bold();
                            }
                        }
                        a.push(Atom {
                            seg: seg(Tok::Slot(S::Text), " "),
                            link: None,
                            space: true,
                        });
                        if let Some(description) = row.get(1) {
                            atoms(
                                description,
                                false,
                                &mut next_link,
                                selected_link,
                                &mut meta,
                                &mut a,
                            );
                        }
                        f.flow(a, &[], &[sp(2)], &meta);
                    }
                    continue;
                }
                if natural.iter().sum::<usize>() + sep_w > width {
                    for (n, values) in natural.iter_mut().zip(cells.iter_mut()) {
                        values.sort_unstable();
                        *n = values
                            .get(
                                (values.len().saturating_mul(90).saturating_add(99) / 100)
                                    .saturating_sub(1),
                            )
                            .copied()
                            .unwrap_or(*n)
                            .max(1);
                    }
                }
                let widths = column_widths(&natural, width.saturating_sub(sep_w));
                let table_w: usize = widths.iter().sum::<usize>() + sep_w;

                // Header, then a rule the width of the table, then the rows.
                for (row_idx, row) in std::iter::once(header).chain(rows.iter()).enumerate() {
                    let is_header = row_idx == 0;
                    let mut line: Vec<Seg> = Vec::new();
                    for (i, cell) in row.iter().take(cols).enumerate() {
                        if i > 0 {
                            line.push(seg(Tok::Slot(S::Ghost3), sep.clone()));
                        }
                        let mut a = Vec::new();
                        atoms(
                            cell,
                            false,
                            &mut next_link,
                            selected_link,
                            &mut meta,
                            &mut a,
                        );
                        f.note_cell_links(&a, &meta);
                        let mut segs: Vec<Seg> = a
                            .into_iter()
                            .map(|at| if is_header { at.seg.bold() } else { at.seg })
                            .collect();
                        segs = clip_and_pad(segs, widths[i]);
                        line.extend(segs);
                    }
                    f.lines.push(Line::segs(line));
                    if is_header {
                        f.lines.push(Line::segs(vec![seg(
                            Tok::Slot(S::Ghost3),
                            g.box_h.repeat(table_w.min(width)),
                        )]));
                    }
                }
            }
            Block::Rule => {
                f.blank();
                f.lines.push(Line::Fill {
                    ch: g.box_h.chars().next().unwrap_or('-'),
                    fg: Tok::Slot(S::Ghost3),
                });
            }
        }
    }
    while matches!(f.lines.last(), Some(Line::Blank)) {
        f.lines.pop();
    }
    RenderedPage {
        lines: f.lines,
        links: f.links,
        headings: f.headings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(src: &str) -> Vec<Block> {
        markdown::parse(src)
    }

    fn line_text(l: &Line) -> String {
        match l {
            Line::Blank => String::new(),
            Line::Segs(segs) => segs.iter().map(|s| s.text.as_str()).collect(),
            Line::Split { l, r } | Line::SplitMinLeft { l, r, .. } => {
                let mut t: String = l.iter().map(|s| s.text.as_str()).collect();
                t.push_str(&r.iter().map(|s| s.text.as_str()).collect::<String>());
                t
            }
            Line::Fill { ch, .. } => ch.to_string(),
        }
    }

    fn line_width(l: &Line, width: usize) -> usize {
        match l {
            Line::Blank => 0,
            Line::Segs(segs) => crate::seg::seg_width(segs),
            Line::Split { l, r } | Line::SplitMinLeft { l, r, .. } => {
                crate::seg::seg_width(l) + crate::seg::seg_width(r)
            }
            Line::Fill { ch, .. } => {
                let fill_width = crate::seg::fill_char_width(*ch);
                match width.checked_div(fill_width) {
                    None => width,
                    Some(count) => count * fill_width + width % fill_width,
                }
            }
        }
    }

    fn is_code_line(line: &Line) -> bool {
        matches!(line, Line::Segs(segs) if segs.iter().any(|seg| seg.bg == Some(Tok::Slot(S::Raise)) && seg.fg == Tok::Slot(S::Dim)))
    }

    fn rendered_code_blocks(lines: &[Line]) -> Vec<Vec<String>> {
        let mut blocks = Vec::new();
        let mut current = Vec::new();
        for line in lines {
            if is_code_line(line) {
                let text = line_text(line);
                current.push(text.strip_prefix(' ').unwrap_or(&text).to_string());
            } else if !current.is_empty() {
                blocks.push(std::mem::take(&mut current));
            }
        }
        if !current.is_empty() {
            blocks.push(current);
        }
        blocks
    }

    fn expected_code_blocks(blocks: &[Block], width: usize) -> Vec<Vec<String>> {
        blocks
            .iter()
            .filter_map(|block| match block {
                Block::Code { text, .. } => {
                    let source_lines: Vec<&str> = if text.is_empty() {
                        vec![""]
                    } else {
                        text.lines().collect()
                    };
                    Some(
                        source_lines
                            .into_iter()
                            .flat_map(|line| wrap_cols(line, width.saturating_sub(2)))
                            .map(str::to_string)
                            .collect(),
                    )
                }
                _ => None,
            })
            .collect()
    }

    fn code_blocks_match(actual: &[Vec<String>], expected: &[Vec<String>]) -> bool {
        actual.len() == expected.len()
            && actual
                .iter()
                .zip(expected)
                .all(|(actual_block, expected_block)| {
                    actual_block.len() == expected_block.len()
                        && actual_block.iter().zip(expected_block).all(
                            |(actual_row, expected_row)| {
                                actual_row
                                    .strip_prefix(expected_row)
                                    .is_some_and(|padding| padding.chars().all(|ch| ch == ' '))
                            },
                        )
                })
    }

    #[test]
    fn width_uses_segment_runs_and_repeated_fill_glyphs() {
        let styled = Line::segs(vec![
            seg(Tok::Slot(S::Text), "👩‍"),
            seg(Tok::Slot(S::Text), "💻"),
        ]);
        assert_eq!(line_text(&styled).width(), 2, "joined emoji sequence");
        assert_eq!(line_width(&styled, 10), 4, "separate styled segments");

        let fill = Line::Fill {
            ch: '界',
            fg: Tok::Slot(S::Text),
        };
        assert_eq!(line_width(&fill, 3), 3, "one wide glyph and one pad cell");
    }

    #[test]
    fn paragraph_wraps_at_width() {
        let page = render_page(&parse("alpha beta gamma delta epsilon\n"), 12, None);
        for l in &page.lines {
            assert!(
                line_text(l).width() <= 12,
                "line too wide: {:?}",
                line_text(l)
            );
        }
        assert!(page.lines.len() >= 3, "{:#?}", page.lines);
    }

    #[test]
    fn styled_punctuation_stays_with_the_word() {
        let blocks = parse("a **b**, c\n");
        let [Block::Para(spans)] = blocks.as_slice() else {
            panic!("paragraph fixture parsed");
        };
        let mut next_link = 0;
        let mut link_meta = Vec::new();
        let mut flow_atoms = Vec::new();
        atoms(
            spans,
            false,
            &mut next_link,
            None,
            &mut link_meta,
            &mut flow_atoms,
        );
        let mut flow = Flow {
            width: 3,
            lines: Vec::new(),
            links: Vec::new(),
            headings: Vec::new(),
        };
        flow.flow(flow_atoms, &[], &[], &link_meta);
        let texts: Vec<String> = flow.lines.iter().map(line_text).collect();
        assert!(texts.iter().any(|line| line.contains("b,")), "{texts:?}");
        assert!(!texts.iter().any(|line| line.starts_with(',')), "{texts:?}");
    }

    #[test]
    fn heading_is_recorded_and_h1_gets_a_rule() {
        let page = render_page(&parse("# Title\n\nbody\n"), 40, None);
        assert_eq!(page.headings, vec![(0, "Title".to_string())]);
        assert!(matches!(page.lines[1], Line::Fill { .. }));
    }

    #[test]
    fn links_map_to_lines_in_order() {
        let src = "intro [[alpha]] middle words that push the second link down \
                   further and further [[beta|the beta page]] end\n";
        let page = render_page(&parse(src), 20, None);
        assert_eq!(page.links.len(), 2);
        assert_eq!(page.links[0].label, "alpha");
        assert!(matches!(&page.links[0].target, LinkTarget::Page(p) if p == "alpha"));
        assert_eq!(page.links[1].label, "the beta page");
        assert!(
            page.links[1].line > page.links[0].line,
            "second link wrapped to a later line: {:?}",
            page.links
        );
        // The multi-word label is one seg on that line (NBSP-joined).
        let l = &page.lines[page.links[1].line];
        assert!(line_text(l).contains("the\u{a0}beta\u{a0}page"));
    }

    #[test]
    fn selected_link_is_inverted() {
        let page = render_page(&parse("see [[alpha]]\n"), 40, Some(0));
        let Line::Segs(segs) = &page.lines[page.links[0].line] else {
            panic!()
        };
        let link_seg = segs.iter().find(|s| s.text == "alpha").unwrap();
        assert!(link_seg.bold);
        assert_eq!(link_seg.bg, Some(Tok::SelAccent));
        // Unselected renders underlined instead.
        let page = render_page(&parse("see [[alpha]]\n"), 40, None);
        let Line::Segs(segs) = &page.lines[page.links[0].line] else {
            panic!()
        };
        let link_seg = segs.iter().find(|s| s.text == "alpha").unwrap();
        assert_eq!(link_seg.under, Under::Single);
    }

    #[test]
    fn code_block_lines_fill_the_width() {
        let page = render_page(&parse("```sh\nls -la\n```\n"), 20, None);
        let code: Vec<&Line> = page
            .lines
            .iter()
            .filter(|l| matches!(l, Line::Segs(s) if s.iter().any(|x| x.bg == Some(Tok::Slot(S::Raise)))))
            .collect();
        assert_eq!(code.len(), 1);
        assert_eq!(line_text(code[0]).width(), 20, "padded to full width");
        assert!(line_text(code[0]).contains("ls -la"));
    }

    #[test]
    fn long_code_line_wraps_without_loss() {
        let page = render_page(&parse("```\n012345678901234567890123\n```\n"), 12, None);
        let code: Vec<&Line> = page
            .lines
            .iter()
            .filter(|line| is_code_line(line))
            .collect();
        let contents: String = code
            .iter()
            .map(|line| {
                line_text(line)
                    .strip_prefix(' ')
                    .unwrap_or("")
                    .trim_end()
                    .to_string()
            })
            .collect();
        assert!(code.len() > 1, "long source line wraps into rows");
        assert_eq!(contents, "012345678901234567890123");
        assert!(code.iter().all(|line| line_width(line, 12) <= 12));
    }

    #[test]
    fn lists_number_and_hang_indent() {
        let src = "1. first\n1. second item that definitely wraps around\n- plain\n  - nested\n";
        let page = render_page(&parse(src), 18, None);
        let texts: Vec<String> = page.lines.iter().map(line_text).collect();
        assert!(texts.iter().any(|t| t.starts_with("1. first")), "{texts:?}");
        assert!(
            texts.iter().any(|t| t.starts_with("2. second")),
            "renumbered: {texts:?}"
        );
        // Wrapped continuation hangs under the text, not the marker.
        let cont = texts
            .iter()
            .find(|t| t.trim_start().starts_with("wraps") || t.trim_start().starts_with("around"))
            .unwrap();
        assert!(cont.starts_with("   "), "hanging indent: {cont:?}");
        assert!(
            texts.iter().any(|t| t.starts_with("  ")),
            "nested item indented"
        );
    }

    #[test]
    fn quote_gutter_repeats_on_wrapped_lines() {
        let src = "> a quoted tip that is long enough to wrap at this width\n";
        let page = render_page(&parse(src), 16, None);
        let quoted: Vec<String> = page
            .lines
            .iter()
            .map(line_text)
            .filter(|t| !t.is_empty())
            .collect();
        assert!(quoted.len() >= 2);
        for l in &quoted {
            assert!(l.starts_with('│') || l.starts_with('|'), "{l:?}");
        }
    }

    const TABLE: &str = "| Key | Action |\n| --- | --- |\n\
                         | `Alt-n` | Split pane down |\n| `Alt-N` | Split pane right |\n";

    #[test]
    fn table_renders_aligned_columns_with_a_header_rule() {
        let page = render_page(&parse(TABLE), 40, None);
        let texts: Vec<String> = page.lines.iter().map(line_text).collect();
        let head = texts.iter().position(|t| t.contains("Key")).unwrap();
        // Header, then a rule, then one line per row.
        assert!(
            texts[head + 1].chars().all(|c| c == '─' || c == '-'),
            "rule under the header: {:?}",
            texts[head + 1]
        );
        assert!(texts[head + 2].contains("Split pane down"));
        assert!(texts[head + 3].contains("Split pane right"));
        // Columns align: the separator lands in the same cell on every row.
        let sep_at = |t: &str| t.find('│').or_else(|| t.find('|'));
        let cols: Vec<Option<usize>> = [head, head + 2, head + 3]
            .iter()
            .map(|i| sep_at(&texts[*i]))
            .collect();
        assert!(
            cols[0].is_some() && cols.iter().all(|c| *c == cols[0]),
            "{cols:?}"
        );
    }

    /// Cells clip instead of wrapping — a wrapped cell would desynchronise the
    /// columns, since the flow engine is line-based.
    #[test]
    fn table_cells_clip_and_never_exceed_the_width() {
        for w in [12usize, 20, 40, 80] {
            let page = render_page(&parse(TABLE), w, None);
            for l in &page.lines {
                assert!(line_text(l).width() <= w, "width {w}: {:?}", line_text(l));
            }
        }
    }

    #[test]
    fn clipped_table_cell_ends_with_ellipsis_at_exact_width() {
        let page = render_page(
            &parse(
                "| flag | key | label |
| --- | --- | --- |
| yes | extraordinarily-long-key | surviving label |
",
            ),
            18,
            None,
        );
        let text = page
            .lines
            .iter()
            .map(line_text)
            .find(|line| line.contains('│') && line.contains('…'))
            .unwrap();
        assert!(text.ends_with('…'), "{text:?}");
        assert_eq!(text.width(), 18);
    }

    #[test]
    fn clipped_cell_ellipsis_keeps_the_style_of_the_cut_segment() {
        let clipped = clip_and_pad(
            vec![
                seg(Tok::Slot(S::Dim), "codewords").bg(Tok::Slot(S::Raise)),
                seg(Tok::Slot(S::Text), " trailing").bg(Tok::SelAccent),
            ],
            7,
        );
        let ellipsis = clipped.last().unwrap();
        assert_eq!(ellipsis.text, "…");
        assert_eq!(ellipsis.bg, Some(Tok::Slot(S::Raise)));
        assert_eq!(clipped.iter().map(|seg| seg.text.width()).sum::<usize>(), 7);
    }

    #[test]
    fn table_p90_cap_preserves_the_label_column() {
        let mut source = String::from(
            "| key | label | flag |\n| --- | --- | --- |\n| extraordinarily-long-key-for-one-row | exceptionally-long-label-that-is-also-over-40-chars | yes |\n",
        );
        for _ in 0..10 {
            source.push_str("| aaa | label-kept-readable | yes |\n");
        }
        let page = render_page(&parse(&source), 40, None);
        assert!(
            page.lines
                .iter()
                .any(|line| line_text(line).contains("label-kept-readable"))
        );
    }

    #[test]
    fn page_blocks_relabels_bare_page_links_with_titles() {
        let (reg, errors) =
            crate::help::pages::build_registry(&thegn_core::config::Config::default());
        assert!(errors.is_empty(), "{errors:?}");
        let title = reg.page("sidebar").unwrap().meta.title.clone();
        let page = render_page(&page_blocks(&reg, "index"), 80, None);
        assert!(page.links.iter().any(|link| {
            matches!(&link.target, LinkTarget::Page(id) if id == "sidebar") && link.label == title
        }));
    }

    /// Link indices are page-global and register strictly in order, so a table
    /// must claim its links — otherwise every later link on the page is
    /// skipped too.
    #[test]
    fn table_links_register_in_order_with_later_links() {
        let src = "| a | b |\n| - | - |\n| [[sidebar]] | x |\n\nAfter [[panel]].\n";
        let page = render_page(&parse(src), 40, None);
        let targets: Vec<String> = page
            .links
            .iter()
            .map(|l| match &l.target {
                LinkTarget::Page(p) => p.clone(),
                LinkTarget::Url(u) => u.clone(),
            })
            .collect();
        assert_eq!(targets, vec!["sidebar".to_string(), "panel".to_string()]);
    }

    #[test]
    fn two_column_table_stacks_and_wraps_at_narrow_width() {
        let page = render_page(&parse(TABLE), 20, None);
        let texts: Vec<String> = page.lines.iter().map(line_text).collect();
        let output = texts
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(output.contains("Split pane right"), "{output:?}");
        for line in &texts {
            assert!(!line.contains('…'), "unexpected clipping: {line:?}");
            assert!(!line.contains('│'), "grid separator remains: {line:?}");
            assert!(line.width() <= 20, "line too wide: {line:?}");
        }
    }

    #[test]
    fn stacked_table_registers_links_in_order() {
        let src = "| a | b |\n| - | - |\n| [[sidebar]] | x |\n\nAfter [[panel]].\n";
        for width in 6..=10 {
            let page = render_page(&parse(src), width, None);
            let targets: Vec<String> = page
                .links
                .iter()
                .map(|link| match &link.target {
                    LinkTarget::Page(page) => page.clone(),
                    LinkTarget::Url(url) => url.clone(),
                })
                .collect();
            assert_eq!(targets, vec!["sidebar".to_string(), "panel".to_string()]);
        }
    }

    /// The "Referenced by" footer is appended as real blocks, so its entries
    /// are ordinary links — cycle-able and followable with no extra machinery.
    #[test]
    fn backlink_footer_renders_as_followable_links() {
        let (reg, errors) =
            crate::help::pages::build_registry(&thegn_core::config::Config::default());
        assert!(errors.is_empty(), "{errors:?}");
        // `index` links to `sidebar`, so sidebar has at least that backlink.
        let blocks = page_blocks(&reg, "sidebar");
        let page = render_page(&blocks, 72, None);
        let text: String = page
            .lines
            .iter()
            .map(line_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Referenced by"), "footer drawn:\n{text}");
        assert!(
            page.links
                .iter()
                .any(|l| matches!(&l.target, LinkTarget::Page(p) if p == "index")),
            "the backlink is a real, followable link"
        );
        // A page nothing links to gets no footer.
        let orphan = page_blocks(&reg, "index");
        let rendered = render_page(&orphan, 72, None);
        let t: String = rendered
            .lines
            .iter()
            .map(line_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!t.contains("Referenced by"), "index has no backlinks:\n{t}");
    }

    #[test]
    fn column_widths_shrink_widest_first_and_floor_at_one() {
        assert_eq!(column_widths(&[3, 3], 10), vec![3, 3], "fits: untouched");
        assert_eq!(column_widths(&[10, 2], 6), vec![4, 2], "widest shrinks");
        // Narrower than the column count: everything floors, no panic/hang.
        assert_eq!(column_widths(&[5, 5, 5], 1), vec![1, 1, 1]);
    }

    /// The one-cell-at-a-time shrink `column_widths` replaced; the water-level
    /// version must agree with it on every input.
    fn column_widths_reference(natural: &[usize], avail: usize) -> Vec<usize> {
        let mut w = natural.to_vec();
        let mut total: usize = w.iter().sum();
        while total > avail {
            let Some((i, _)) = w.iter().enumerate().max_by_key(|(_, x)| **x) else {
                break;
            };
            if w[i] <= 1 {
                break;
            }
            w[i] -= 1;
            total -= 1;
        }
        w
    }

    #[test]
    fn column_widths_match_the_one_cell_at_a_time_shrink() {
        let mut cases = vec![Vec::new()];
        for a in 0..=7 {
            cases.push(vec![a]);
            for b in 0..=7 {
                cases.push(vec![a, b]);
                for c in 0..=7 {
                    cases.push(vec![a, b, c]);
                    for d in [0, 1, 4, 7] {
                        cases.push(vec![a, b, c, d]);
                    }
                }
            }
        }
        for natural in &cases {
            for avail in 0..=30 {
                assert_eq!(
                    column_widths(natural, avail),
                    column_widths_reference(natural, avail),
                    "natural {natural:?} avail {avail}"
                );
            }
        }
    }

    /// The shrink used to take one cell per pass, so its cost grew with how
    /// far the table overflowed: this case needed ~4.6e18 passes and never
    /// returned. Now it costs a binary search over the widest column.
    #[test]
    fn column_widths_cost_does_not_scale_with_the_overflow() {
        assert_eq!(column_widths(&[usize::MAX / 4, 3], 80), vec![77, 3]);
        assert_eq!(
            column_widths(&[usize::MAX / 4, usize::MAX / 4, 3], 81),
            vec![39, 39, 3]
        );
    }

    /// The hard-split loop used to re-copy the whole remaining tail of an
    /// oversized token for every row it emitted, and `seg_like` cloned the
    /// whole token for every row: O(len² / width) bytes, about 250 GB for a
    /// 2 MB token at width 8. A linear flow's allocation volume stays
    /// proportional to the token length instead.
    #[test]
    fn huge_unbroken_token_hard_splits_in_linear_time() {
        let token = "abcdefghij".repeat(3_200);
        let mut flow = Flow {
            width: 8,
            lines: Vec::new(),
            links: Vec::new(),
            headings: Vec::new(),
        };
        let mut atoms = Vec::new();
        split_runs(&token, &seg(Tok::Slot(S::Text), ""), &mut atoms);
        let (_, counts) = crate::proc_workload_alloc::measure(|| {
            flow.flow(atoms, &[], &[], &[]);
        });
        let budget = 256 * token.len() as u64;
        assert!(
            counts.requested_bytes <= budget,
            "hard split allocated {} bytes for a {}-byte token; linear budget {budget}",
            counts.requested_bytes,
            token.len()
        );
        assert_eq!(flow.lines.len(), token.len().div_ceil(8));
        let mut joined = String::with_capacity(token.len());
        for line in &flow.lines {
            let text = line_text(line);
            assert!(text.width() <= 8, "row wider than the flow: {text:?}");
            joined.push_str(&text);
        }
        assert!(joined == token, "hard split lost or reordered characters");
    }

    /// Every flowed link used to scan the page's whole link table for its
    /// metadata, O(links²) per render: ~5e9 comparisons for this page. Slot
    /// `idx` now holds link `idx`, so the lookup is direct and examines one
    /// metadata candidate per link.
    #[test]
    fn link_heavy_paragraph_registers_every_link_in_order() {
        const LINKS: usize = 100_000;
        let mut spans = Vec::with_capacity(LINKS * 2);
        for i in 0..LINKS {
            spans.push(Inline::Link {
                target: LinkTarget::Page(format!("p{i}")),
                label: format!("l{i}"),
            });
            spans.push(Inline::Text(" ".to_string()));
        }
        let mut next_link = 0;
        let mut meta = Vec::new();
        let mut atom_list = Vec::new();
        atoms(
            &spans,
            false,
            &mut next_link,
            None,
            &mut meta,
            &mut atom_list,
        );
        let mut flow = Flow {
            width: 80,
            lines: Vec::new(),
            links: Vec::new(),
            headings: Vec::new(),
        };
        reset_link_meta_candidates();
        flow.flow(atom_list, &[], &[], &meta);
        let candidates = link_meta_candidates_examined();
        assert!(
            (LINKS..=LINKS * 2).contains(&candidates),
            "dense lookup examined {candidates} metadata candidates for {LINKS} links"
        );
        assert_eq!(flow.links.len(), LINKS);
        for (i, link) in flow.links.iter().enumerate() {
            assert_eq!(link.label, format!("l{i}"));
            assert!(
                matches!(&link.target, LinkTarget::Page(p) if *p == format!("p{i}")),
                "link {i} has the wrong target: {:?}",
                link.target
            );
        }
        assert!(
            flow.links.windows(2).all(|w| w[0].line <= w[1].line),
            "links must be registered on non-decreasing lines"
        );
        assert_eq!(
            flow.links.last().map(|l| l.line),
            Some(flow.lines.len() - 1)
        );
    }

    #[test]
    fn link_meta_lookup_falls_back_when_slots_are_not_dense() {
        let meta = vec![
            (3, LinkTarget::Page("c".into()), "c".to_string()),
            (7, LinkTarget::Page("g".into()), "g".to_string()),
        ];
        assert_eq!(link_meta_for(&meta, 7).map(|m| m.2.as_str()), Some("g"));
        assert_eq!(link_meta_for(&meta, 3).map(|m| m.2.as_str()), Some("c"));
        assert!(link_meta_for(&meta, 1).is_none());
        // An in-bounds slot holding another link's index is rejected by the
        // direct-slot check and still found by the fallback scan.
        let swapped = vec![
            (1, LinkTarget::Page("b".into()), "b".to_string()),
            (0, LinkTarget::Page("a".into()), "a".to_string()),
        ];
        assert_eq!(link_meta_for(&swapped, 0).map(|m| m.2.as_str()), Some("a"));
    }

    #[test]
    fn oversized_token_hard_splits() {
        let src = "path/that/is/way/too/long/to/fit/on/one/line/of/this/width\n";
        let page = render_page(&parse(src), 10, None);
        assert!(page.lines.len() >= 2);
        for l in &page.lines {
            assert!(line_text(l).width() <= 10);
        }
    }

    /// Check the progress primitive with a hard iteration bound before testing
    /// callers that would otherwise loop forever if it returned an empty row.
    fn assert_bounded_progress(text: &str, width: usize) {
        let mut rest = text;
        for _ in 0..text.len() {
            if rest.is_empty() {
                return;
            }
            let row = take_row_cols(rest, width);
            assert!(!row.is_empty(), "wrapping made no progress at {rest:?}");
            rest = &rest[row.len()..];
        }
        assert!(rest.is_empty(), "wrapping exceeded its byte-length bound");
    }

    /// A grapheme wider than the row used to make `take_cols` return "" at
    /// the start of a row, and the hard-split / heading loops spun forever on
    /// the render path.
    #[test]
    fn grapheme_wider_than_the_row_does_not_hang() {
        assert_bounded_progress("你好", 1);
        assert_eq!(wrap_cols("你好", 1), vec!["你", "好"]);

        assert_bounded_progress("你好 x", 1);
        let mut flow = Flow {
            width: 1,
            lines: Vec::new(),
            links: Vec::new(),
            headings: Vec::new(),
        };
        let mut atoms = Vec::new();
        split_runs("你好 x", &seg(Tok::Slot(S::Text), ""), &mut atoms);
        flow.flow(atoms, &[], &[], &[]);
        let texts: Vec<String> = flow.lines.iter().map(line_text).collect();
        assert_eq!(texts.concat(), "你好x", "no characters lost: {texts:?}");

        // Through the public entry point: a nested ordered item numbered 100+
        // leaves one cell at the minimum width of 8.
        let mut src = String::from("1. top\n");
        for _ in 0..100 {
            src.push_str("   1. 你\n");
        }
        assert_bounded_progress("你", 1);
        let page = render_page(&parse(&src), 8, None);
        assert!(
            page.lines.iter().any(|l| line_text(l).contains("100. 你")),
            "{:?}",
            page.lines.iter().map(line_text).collect::<Vec<_>>()
        );
    }

    #[test]
    fn tiny_width_never_panics() {
        let src = "# H\n\ntext [[index]] `code` **bold**\n\n```\nx\n```\n";
        for w in 0..=9 {
            let _ = render_page(&parse(src), w, Some(0)); // best-effort: test: render must not panic at any width; the return value is unused
        }
    }

    #[test]
    fn full_shipped_pages_render_at_common_widths() {
        for src in crate::help::pages::SOURCES {
            let (_, body) = thegn_core::help::frontmatter::parse(src).unwrap();
            let blocks = markdown::parse(body);
            for w in [20, 40, 80, 120] {
                let page = render_page(&blocks, w, None);
                for l in &page.lines {
                    assert!(line_width(l, w) <= w, "overflow at width {w}");
                }
            }
        }
    }

    #[test]
    fn all_help_pages_render_within_width_60_and_100() {
        let (reg, errors) =
            crate::help::pages::build_registry(&thegn_core::config::Config::default());
        assert!(errors.is_empty(), "help registry errors: {errors:?}");

        for registered in reg.pages() {
            let blocks = page_blocks(&reg, &registered.meta.id);
            let expected_headings: Vec<String> = blocks
                .iter()
                .filter_map(|block| match block {
                    Block::Heading { spans, .. } => Some(markdown::plain(spans)),
                    _ => None,
                })
                .collect();
            let expected_links = markdown::links(&blocks);
            for width in [60usize, 100] {
                let rendered = render_page(&blocks, width, None);
                assert_eq!(
                    rendered
                        .headings
                        .iter()
                        .map(|(_, text)| text.as_str())
                        .collect::<Vec<_>>(),
                    expected_headings
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>(),
                    "headings changed on `{}` at width {width}",
                    registered.meta.id
                );
                for (line, heading) in &rendered.headings {
                    assert_eq!(
                        rendered.lines[*line..*line + wrap_cols(heading, width).len()]
                            .iter()
                            .map(line_text)
                            .collect::<String>(),
                        heading.as_str(),
                        "heading is missing from `{}` at width {width}",
                        registered.meta.id
                    );
                }
                for (line_no, line) in rendered.lines.iter().enumerate() {
                    let text = line_text(line);
                    assert!(
                        line_width(line, width) <= width,
                        "page `{}` line {line_no} exceeds width {width}: {text:?}",
                        registered.meta.id
                    );
                }
                let actual_code = rendered_code_blocks(&rendered.lines);
                let expected_code = expected_code_blocks(&blocks, width);
                assert!(
                    code_blocks_match(&actual_code, &expected_code),
                    "code block contents or order changed on `{}` at width {width}",
                    registered.meta.id
                );
                assert_eq!(
                    rendered
                        .links
                        .iter()
                        .map(|link| &link.target)
                        .collect::<Vec<_>>(),
                    expected_links,
                    "links lost while rendering `{}` at width {width}",
                    registered.meta.id
                );
                for link in &rendered.links {
                    if let LinkTarget::Page(id) = &link.target {
                        assert!(
                            reg.page(id).is_some(),
                            "page `{}` rendered an unresolved link to `{id}`",
                            registered.meta.id
                        );
                    }
                }
            }
        }
    }

    fn assert_page_golden(id: &str, expected_headings: &[&str], expected_rows: &[&str]) {
        let (reg, errors) =
            crate::help::pages::build_registry(&thegn_core::config::Config::default());
        assert!(errors.is_empty(), "help registry errors: {errors:?}");
        let rendered = render_page(&page_blocks(&reg, id), 100, None);
        let headings: Vec<&str> = rendered
            .headings
            .iter()
            .map(|(_, heading)| heading.as_str())
            .collect();
        assert_eq!(headings, expected_headings, "heading golden for `{id}`");
        let rows: Vec<String> = rendered
            .lines
            .iter()
            .map(|line| {
                line_text(line)
                    .replace('\u{a0}', " ")
                    .trim_end()
                    .to_string()
            })
            .collect();
        let list_marker = format!("{} ", crate::caps::active_glyphs().middot);
        assert!(
            rows.windows(expected_rows.len()).any(|window| {
                window
                    .iter()
                    .map(|row| row.strip_prefix(&list_marker).unwrap_or(row))
                    .eq(expected_rows.iter().copied())
            }),
            "rendered body rows {expected_rows:?} missing or out of order in `{id}`"
        );
        for (line, heading) in &rendered.headings {
            let rows = wrap_cols(heading, 100);
            assert_eq!(
                rendered.lines[*line..*line + rows.len()]
                    .iter()
                    .map(line_text)
                    .collect::<String>(),
                heading.as_str(),
                "rendered heading golden for `{id}`"
            );
        }
    }

    fn assert_code_context_golden(id: &str, code: &str, context: &str) {
        let (reg, errors) =
            crate::help::pages::build_registry(&thegn_core::config::Config::default());
        assert!(errors.is_empty(), "help registry errors: {errors:?}");
        let rendered = render_page(&page_blocks(&reg, id), 100, None);
        let code_line = rendered
            .lines
            .iter()
            .position(|line| {
                is_code_line(line)
                    && line_text(line).strip_prefix(' ').unwrap_or("").trim_end() == code
            })
            .unwrap_or_else(|| panic!("code golden {code:?} missing from `{id}`"));
        assert!(code_line >= 2, "code sample has its preceding paragraph");
        assert!(matches!(rendered.lines[code_line - 1], Line::Blank));
        assert!(
            line_text(&rendered.lines[code_line - 2]).contains(context),
            "code sample context {context:?} changed in `{id}`"
        );
    }

    #[test]
    fn help_golden_index() {
        assert_page_golden(
            "index",
            &[
                "thegn",
                "Start here",
                "The screen, by region",
                "Doing things",
                "Beyond one machine",
                "Everything else",
            ],
            &[
                "Getting started — the mental model in two minutes",
                "Projects & worktrees — the core objects and their lifecycle",
                "Keybindings — every key, with your rebinds applied",
            ],
        );
    }

    #[test]
    fn help_golden_environments() {
        assert_page_golden(
            "environments",
            &[
                "Environments",
                "Environments",
                "Worktree toolchains",
                "Nix daemon access in local NixOS panes",
                "Lifecycle hooks and pane setup",
                "Sprites",
                "Interactive output quirk (THE-2450)",
                "Live script",
                "Warm claim, agent preflight and progress",
                "Retry, inspect, drain and provision",
                "Adopt, the daily loop and release",
                "Removing and releasing provider sandboxes",
                "Build and test jobs on a Sprite or SSH builder",
                "Interactive remote panes",
                "Terminal identity",
                "Close versus quit",
                "Connection liveness",
                "Local echo",
                "Size, input batching and pastes",
                "Background setup (prompt first)",
                "Agent login sync",
                "Agent install log",
                "Parity script",
                "Sandbox safety on delete, down, deprovision, rm, set, restore, land and reap",
                "Exec streaming",
                "Parity run summary",
                "Unverified",
                "Remote worktrees",
            ],
            &["Not confirmed against a live provider:"],
        );
    }

    #[test]
    fn help_golden_troubleshooting() {
        assert_page_golden(
            "troubleshooting",
            &[
                "Troubleshooting",
                "thegn will not start, says “command not found,” or shows a loader error",
                "The screen shows boxes, wrong glyphs, or wrong colours",
                "Alt/Option chords type symbols on macOS",
                "Ctrl-1..9 or Ctrl-Alt-1..9 do nothing",
                "A key does nothing or a chord does something unexpected",
                "Panes or sessions were lost after quitting or a crash",
                "A “database schema vNN was written by a newer thegn” message or DB REFUSED banner appears",
                "A sandboxed pane or agent launch is refused",
                "On WSL2, a sandboxed launch is refused or the daemon will not reattach",
                "A remote session appears stuck after network loss",
                "A remote agent session reports a lost exec stream",
                "Remote SSH cleanup or provider SSH reports a host-key error",
                "A worktree or repository operation is refused by the merge queue",
                "thegn is slow or the fans spin",
                "Reporting a problem",
            ],
            &[" xattr -dr com.apple.quarantine ./thegn"],
        );
        assert_code_context_golden(
            "troubleshooting",
            "xattr -dr com.apple.quarantine ./thegn",
            "clear quarantine from a browser-downloaded archive with:",
        );
    }
}
