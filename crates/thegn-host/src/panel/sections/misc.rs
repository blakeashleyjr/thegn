//! The files, tests, sandbox, debug, and db sections. Files/tests/sandbox
//! deepen per view; debug/db are placeholders (identical at every width).

use thegn_core::pipeline_report::display_cell;
use thegn_core::theme::Hue;
use thegn_core::viz;

use crate::seg::{Line, seg, sp};

use super::{
    PanelHit, PanelRow, Section, SectionCtx, bar_segs, compact_count, d, diffstat, f, g, g2,
    hint_row, hue, split_bar,
};

// ---- files ------------------------------------------------------------------

pub(super) fn files(ctx: &SectionCtx) -> Vec<PanelRow> {
    // An open file preview takes over the whole section body (full pane).
    if let Some(fp) = &ctx.ui.file_preview {
        return file_preview_rows(fp, ctx.cols, ctx.rows);
    }
    let (model, deep, full) = (ctx.model, ctx.deep(), ctx.full());
    let data = &model.panel;
    let fallback_dir_changes;
    let dir_changes = if data.dir_changes.is_empty() && !data.changes.is_empty() {
        fallback_dir_changes = crate::panel::dir_change_counts(&data.changes);
        &fallback_dir_changes
    } else {
        &data.dir_changes
    };
    let mut rows: Vec<PanelRow> = Vec::new();
    if let Some(note) = files_unavailable_note(data) {
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            hue(Hue::Amber),
            note,
        )])));
    }

    // Source: the tree hydration pre-built off-loop when available; fall back
    // to a changes-only tree (while the first hydration is still in flight).
    // Never rebuild the full-listing tree here — this runs per frame.
    let fallback_tree;
    let tree: &[crate::panel::FileEntry] = if !data.file_tree.is_empty() {
        &data.file_tree
    } else if !data.changes.is_empty() {
        let paths: Vec<String> = data.changes.iter().map(|c| c.path.clone()).collect();
        fallback_tree = crate::panel::build_file_tree(&paths);
        &fallback_tree
    } else {
        // Distinguish "listing not fetched yet" from "genuinely empty" so the
        // body never contradicts a populated header (`1.4M loc` over `no files`).
        let msg = match &data.files_load {
            crate::panel::gitui::DocLoad::Pending => "loading files…",
            _ => "no tracked files",
        };
        rows.push(PanelRow::plain(Line::segs(vec![seg(g(), msg)])));
        return rows;
    };

    // Build an index from repo-relative path → change row for status glyphs.
    let by_path: std::collections::HashMap<&str, &super::ChangeRow> =
        data.changes.iter().map(|c| (c.path.as_str(), c)).collect();

    // The `/` filter bar: visible while typing AND while a filter is active
    // (the invisible-filter rule — see the Logs section).
    if ctx.ui.files_filter_editing || !ctx.ui.files_filter.is_empty() {
        let mut segs = vec![
            seg(g2(), "/ ".to_string()),
            seg(super::t(), ctx.ui.files_filter.clone()),
        ];
        if ctx.ui.files_filter_editing {
            segs.push(seg(d(), "▌".to_string()));
        } else {
            segs.push(seg(g2(), "  (Esc clears)".to_string()));
        }
        rows.push(PanelRow::plain(Line::segs(segs)));
    }

    let visible = crate::panel::file_tree_visible_filtered(
        tree,
        &ctx.ui.files_collapsed,
        &ctx.ui.files_filter,
    );
    if visible.is_empty() {
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            g2(),
            "no matching files — Esc clears the filter",
        )])));
        return rows;
    }

    // Hit indices count every visible row (dirs AND files are actionable).
    // Dirs toggle collapse; files open in bat.
    for (fi, (_, e)) in visible.iter().enumerate() {
        // Saturated tree depths must not push the actionable label off-screen.
        // Leave room for the directory chevron and at least one label cell.
        let indent = (2 * e.depth as usize)
            .min(16)
            .min(ctx.cols.saturating_sub(4));
        let line = if e.is_dir {
            let collapsed = ctx.ui.files_collapsed.contains(&e.path);
            let chevron = if collapsed { "▸ " } else { "▾ " };
            // Count changed files under this dir for an inline badge.
            let changed_under = dir_changes.get(&e.path).map_or(0, |c| c.files);
            let dir_fg = if changed_under > 0 { d() } else { f() };
            let mut l = vec![
                sp(indent),
                seg(g2(), chevron.to_string()),
                seg(dir_fg, format!("{}/", display_cell(&e.name))),
            ];
            if changed_under > 0 && deep {
                l.push(seg(g(), format!("  {changed_under}✎")));
            }
            if full && !collapsed {
                let (a, del) = dir_changes
                    .get(&e.path)
                    .map_or((0, 0), |c| (c.added, c.deleted));
                if a > 0 || del > 0 {
                    l.push(seg(g(), "  Σ "));
                    l.push(seg(hue(Hue::Green), format!("+{a}")));
                    l.push(seg(g(), " "));
                    l.push(seg(hue(Hue::Red), format!("−{del}")));
                }
            }
            Line::segs(l)
        } else {
            let c = by_path.get(e.path.as_str()).copied();
            let (file_fg, st, st_tok) = if let Some(c) = c {
                let st = c.status.as_str();
                let tok = match st {
                    "A" => hue(Hue::Green),
                    "D" | "!U" => hue(Hue::Red),
                    "?" => g(),
                    _ => hue(Hue::Amber),
                };
                (d(), st.to_string(), tok)
            } else {
                // Unmodified tracked file
                (f(), String::new(), g())
            };
            let mut r = Vec::new();
            if deep && let Some(c) = c {
                r.extend(diffstat(c.added, c.deleted));
                r.push(sp(1));
            }
            if full && let Some(c) = c {
                r.extend(split_bar(c.added, c.deleted, 10));
                r.push(sp(1));
            }
            if !st.is_empty() {
                r.push(seg(st_tok, st));
            }
            Line::split(vec![sp(indent + 2), seg(file_fg, display_cell(&e.name))], r)
        };
        let mut row = PanelRow::plain(line);
        row = row.with_hit(PanelHit::Row(Section::Files, fi));
        rows.push(row);
    }

    if deep {
        rows.push(PanelRow::blank());
        let loc = model
            .loc
            .as_ref()
            .map(|r| compact_count(r.total_code as u64))
            .unwrap_or_else(|| "—".into());
        let count = data
            .file_count
            .map(|n| n.to_string())
            .unwrap_or_else(|| "—".into());
        rows.push(PanelRow::plain(Line::split(
            vec![seg(g(), format!("{count} files · {loc} loc"))],
            vec![seg(g2(), "/ filter · o bat · O editor · y yazi")],
        )));
    }
    rows
}

/// The note shown when the tracked-file listing failed (no hit target).
fn files_unavailable_note(data: &crate::panel::PanelData) -> Option<String> {
    match &data.files_load {
        crate::panel::gitui::DocLoad::Failed(reason) => Some(format!(
            "file list unavailable: {}; showing changed files",
            display_cell(reason)
        )),
        _ => None,
    }
}

/// Number of actionable Files rows without rendering or allocating the rows.
pub(super) fn files_len(ctx: &SectionCtx) -> usize {
    if ctx.ui.file_preview.is_some() {
        return 0;
    }
    let data = &ctx.model.panel;
    let fallback_tree;
    let tree = if !data.file_tree.is_empty() {
        &data.file_tree
    } else if !data.changes.is_empty() {
        let paths: Vec<String> = data
            .changes
            .iter()
            .map(|change| change.path.clone())
            .collect();
        fallback_tree = crate::panel::build_file_tree(&paths);
        &fallback_tree
    } else {
        return 0;
    };
    crate::panel::file_tree_visible_filtered(tree, &ctx.ui.files_collapsed, &ctx.ui.files_filter)
        .len()
}

/// Render the inline file preview (full pane): a header (path + status + close
/// hint) then line-numbered content scrolled to `fp.scroll`, each line
/// truncated to `cols`. Pure — the host owns scroll/loading state.
fn file_preview_rows(fp: &crate::panel::FilePreview, cols: usize, rows: usize) -> Vec<PanelRow> {
    let mut out: Vec<PanelRow> = Vec::new();
    let status = if fp.loading {
        "  loading…".to_string()
    } else if fp.error.is_some() {
        String::new()
    } else {
        format!("  {} lines", fp.lines.len())
    };
    out.push(PanelRow::plain(Line::segs(vec![
        sp(1),
        seg(d(), display_cell(&fp.path)).bold(),
        seg(g2(), status),
    ])));
    out.push(PanelRow::plain(Line::segs(vec![
        sp(1),
        seg(g2(), "esc/q close · j/k scroll · e width".to_string()),
    ])));

    if fp.loading {
        out.push(PanelRow::plain(Line::segs(vec![
            sp(1),
            seg(g(), "loading…".to_string()),
        ])));
        return out;
    }
    if let Some(err) = &fp.error {
        out.push(PanelRow::plain(Line::segs(vec![
            sp(1),
            seg(hue(Hue::Red), display_cell(err)),
        ])));
        return out;
    }

    // Line-numbered body window. The gutter widens to fit the largest number.
    let total = fp.lines.len();
    let gutter = total.to_string().len().max(2);
    let body = rows.saturating_sub(out.len()).max(1);
    let avail = cols.saturating_sub(gutter + 2);
    // Clamp the start so a stale scroll (e.g. after a resize shrank the
    // viewport) still shows content rather than a blank pane.
    let start = fp.scroll.min(total.saturating_sub(1));
    for (off, line) in fp.lines.iter().enumerate().skip(start).take(body) {
        let num = off + 1;
        let text: String = line.chars().take(avail).collect();
        out.push(PanelRow::plain(Line::segs(vec![
            seg(f(), format!("{num:>gutter$} ")),
            seg(d(), display_cell(&text)),
        ])));
    }
    out
}

/// `[share]` ingress shares for the active worktree: one row per exposed port
/// with its public URL (or starting/failed state). Pure — the supervisor owns
/// lifecycle; `model.shares` is the synced snapshot.
pub(super) fn share(ctx: &SectionCtx) -> Vec<PanelRow> {
    let shares = &ctx.model.shares;
    if shares.is_empty() {
        return vec![
            PanelRow::plain(Line::segs(vec![seg(
                g(),
                "no shares — Alt+Shift+S to share a port".to_string(),
            )])),
            hint_row(&[("n", "share port")]),
        ];
    }
    if ctx.full() {
        return share_full(ctx);
    }
    let mut rows: Vec<PanelRow> = shares
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let (color, status) = match &s.url {
                Some(url) => (hue(Hue::Teal), thegn_svc::lsp::sanitize_for_terminal(url)),
                // Surface the captured failure reason, not just "failed".
                None if s.failed => (
                    hue(Hue::Red),
                    match s.error.as_deref() {
                        Some(e) if !e.is_empty() => format!("failed: {e}"),
                        _ => "failed".to_string(),
                    },
                ),
                None if s.stopping => (g2(), "stopping…".to_string()),
                None => (g2(), "starting…".to_string()),
            };
            // Reach glyph (🌐 public / 👥 team / 🔗 peer) + port → endpoint.
            // Each row is a cursor target so `j/k` walk the list and
            // Enter/`o`/`x` act on the highlighted share, not always the first.
            PanelRow::plain(Line::segs(vec![
                seg(g(), format!("{} ", s.reach_glyph())),
                seg(color, format!("\u{21c5} {} ", s.port)).bold(),
                seg(g(), status),
            ]))
            .with_hit(PanelHit::Row(Section::Share, i))
        })
        .collect();
    rows.push(hint_row(&[
        ("↵", "copy url"),
        ("o", "browser"),
        ("x", "stop"),
        ("n", "share port"),
    ]));
    rows
}

/// Live frontend preview plus `[forward]` auto port forwards for the active
/// worktree. Preview rows expose source + honest lifecycle status; sandbox
/// mappings retain their existing URL/hit affordances beneath it.
pub(super) fn forward(ctx: &SectionCtx) -> Vec<PanelRow> {
    let forwards = &ctx.model.forwards;
    let preview = ctx.model.preview.as_ref();
    if forwards.is_empty() && preview.is_none() {
        return vec![
            PanelRow::plain(Line::segs(vec![seg(
                g(),
                "no preview targets — start a dev server or configure [preview]".to_string(),
            )])),
            hint_row(&[("n", "watch port"), ("a", "add")]),
        ];
    }
    if ctx.full() {
        return forward_full(ctx);
    }
    let mut rows: Vec<PanelRow> = preview
        .into_iter()
        .map(|p| {
            let tone = match p.status {
                thegn_core::preview::PreviewStatus::Up => hue(Hue::Green),
                thegn_core::preview::PreviewStatus::Seen => hue(Hue::Amber),
                thegn_core::preview::PreviewStatus::Down => hue(Hue::Red),
                thegn_core::preview::PreviewStatus::Unknown => hue(Hue::Amber),
            };
            let gl = crate::caps::active_glyphs();
            let marker = match p.status {
                thegn_core::preview::PreviewStatus::Up => gl.dot_filled,
                thegn_core::preview::PreviewStatus::Seen => gl.dot_hollow,
                thegn_core::preview::PreviewStatus::Down => gl.cross,
                thegn_core::preview::PreviewStatus::Unknown => gl.dot_hollow,
            };
            PanelRow::plain(Line::segs(vec![
                seg(
                    tone,
                    format!(
                        "{marker} {} {} ",
                        p.port,
                        thegn_core::preview::status_label(p.status, p.source)
                    ),
                )
                .bold(),
                seg(g2(), format!("{}  ", p.source)),
                seg(g(), display_cell(&p.url)),
            ]))
            .with_hit(PanelHit::Row(Section::Forward, 0))
        })
        .chain(forwards.iter().enumerate().map(|(i, f)| {
            // Show the port mapping; a remap (host ≠ container) is amber to flag
            // that the preview URL isn't on the dev server's own number. Each
            // row is a cursor target (see `share` above).
            let (color, port_label) = if f.remapped {
                (
                    hue(Hue::Amber),
                    format!("{} → {}", f.container_port, f.host_port),
                )
            } else {
                (hue(Hue::Teal), f.container_port.to_string())
            };
            PanelRow::plain(Line::segs(vec![
                seg(color, format!("\u{21c5} {port_label} ")).bold(),
                seg(g(), display_cell(&f.url)),
            ]))
            .with_hit(PanelHit::Row(
                Section::Forward,
                i + usize::from(preview.is_some()),
            ))
        }))
        .collect();
    rows.push(hint_row(&[
        ("↵", "copy url"),
        ("o", "browser"),
        ("n", "watch port"),
        ("a", "add"),
        ("x", "remove"),
    ]));
    rows
}

/// Full: share list + detail — the full URL / consumer command (untruncated),
/// provider, reach, and worktree for the cursor row.
fn share_full(ctx: &SectionCtx) -> Vec<PanelRow> {
    use super::{list_detail, rule, t, wrap_text};
    let shares = &ctx.model.shares;
    let cols = ctx.cols;
    let mut rows: Vec<PanelRow> = Vec::new();
    rows.push(PanelRow::plain(Line::segs(vec![
        seg(d(), "SHARES"),
        seg(g2(), format!(" · {} port(s) exposed", shares.len())),
    ])));
    rows.push(rule());

    let cursor = ctx.ui.cursor.min(shares.len().saturating_sub(1));
    let list_w = 45_usize.min(cols / 2);
    let list_rows: Vec<(Vec<crate::seg::Seg>, Option<usize>)> = shares
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let sel = i == cursor;
            let state = if s.url.is_some() {
                seg(hue(Hue::Teal), "●")
            } else if s.failed {
                seg(hue(Hue::Red), "✗")
            } else {
                seg(g2(), "…")
            };
            (
                vec![
                    seg(if sel { t() } else { g() }, if sel { "▶ " } else { "  " }),
                    seg(g(), format!("{} ", s.reach_glyph())),
                    state,
                    seg(
                        if sel { t() } else { d() },
                        format!(" ⇅ {} · {}", s.port, s.provider),
                    ),
                ],
                Some(i),
            )
        })
        .collect();

    let detail_w = cols.saturating_sub(list_w + 2);
    let s = &shares[cursor];
    let reach = if s.public {
        "public internet"
    } else if s.provider == "iroh" {
        "peer-to-peer"
    } else {
        "team network"
    };
    let mut detail: Vec<Vec<crate::seg::Seg>> = vec![
        vec![seg(t(), format!("port {}", s.port)).bold()],
        vec![
            seg(g2(), "provider  "),
            seg(d(), s.provider.to_string()),
            seg(g2(), "   reach  "),
            seg(
                if s.public { hue(Hue::Amber) } else { d() },
                reach.to_string(),
            ),
        ],
        vec![
            seg(g2(), "worktree  "),
            seg(
                d(),
                s.worktree
                    .rsplit('/')
                    .next()
                    .unwrap_or(&s.worktree)
                    .to_string(),
            ),
        ],
        Vec::new(),
    ];
    match &s.url {
        Some(url) => {
            detail.push(vec![seg(g2(), "public endpoint / ticket".to_string())]);
            let safe = thegn_svc::lsp::sanitize_for_terminal(url);
            for chunk in wrap_text(&safe, detail_w) {
                detail.push(vec![seg(hue(Hue::Teal), chunk)]);
            }
        }
        None if s.failed => {
            // Same fallback as the Normal row: an empty captured error must
            // still say "failed" rather than leave the detail blank.
            let err = s
                .error
                .as_deref()
                .filter(|e| !e.is_empty())
                .unwrap_or("failed");
            for chunk in wrap_text(err, detail_w) {
                detail.push(vec![seg(hue(Hue::Red), chunk)]);
            }
        }
        None if s.stopping => detail.push(vec![seg(g2(), "stopping…".to_string())]),
        None => detail.push(vec![seg(g2(), "starting…".to_string())]),
    }

    rows.extend(list_detail(
        Section::Share,
        &list_rows,
        &detail,
        cursor,
        list_w,
        ctx.rows.saturating_sub(rows.len() + 1),
    ));
    rows.push(hint_row(&[
        ("↵", "copy endpoint"),
        ("o", "browser"),
        ("x", "stop"),
        ("n", "share port"),
    ]));
    rows
}

/// Full: forward list + detail — the container→host mapping, remap note, and
/// full preview URL for the cursor row.
fn forward_full(ctx: &SectionCtx) -> Vec<PanelRow> {
    use super::{list_detail, rule, t, wrap_text};
    let forwards = &ctx.model.forwards;
    let preview = ctx.model.preview.as_ref();
    let cols = ctx.cols;
    let mut rows: Vec<PanelRow> = Vec::new();
    let total = forwards.len() + usize::from(preview.is_some());
    rows.push(PanelRow::plain(Line::segs(vec![
        seg(d(), "PREVIEW & FORWARDS"),
        seg(g2(), format!(" · {total} target(s)")),
    ])));
    rows.push(rule());

    let cursor = ctx.ui.cursor.min(total.saturating_sub(1));
    let list_w = 45_usize.min(cols / 2);
    let mut list_rows: Vec<(Vec<crate::seg::Seg>, Option<usize>)> = Vec::new();
    if let Some(p) = preview {
        let gl = crate::caps::active_glyphs();
        let tone = match p.status {
            thegn_core::preview::PreviewStatus::Up => hue(Hue::Green),
            thegn_core::preview::PreviewStatus::Seen => hue(Hue::Amber),
            thegn_core::preview::PreviewStatus::Down => hue(Hue::Red),
            thegn_core::preview::PreviewStatus::Unknown => hue(Hue::Amber),
        };
        list_rows.push((
            vec![
                seg(
                    if cursor == 0 { t() } else { g() },
                    if cursor == 0 {
                        format!("{} ", gl.chevron)
                    } else {
                        "  ".to_string()
                    },
                ),
                seg(
                    tone,
                    format!(
                        "{} :{}",
                        thegn_core::preview::status_label(p.status, p.source),
                        p.port
                    ),
                ),
                seg(
                    if cursor == 0 { t() } else { d() },
                    format!(" · {}", p.source),
                ),
            ],
            Some(0),
        ));
    }
    list_rows.extend(forwards.iter().enumerate().map(|(i, fw)| {
        let row_index = i + usize::from(preview.is_some());
        let sel = row_index == cursor;
        let tone = if fw.remapped {
            hue(Hue::Amber)
        } else {
            hue(Hue::Teal)
        };
        (
            vec![
                seg(if sel { t() } else { g() }, if sel { "▶ " } else { "  " }),
                seg(tone, format!("⇅ {}", fw.container_port)),
                seg(
                    if sel { t() } else { d() },
                    format!(" → localhost:{}", fw.host_port),
                ),
            ],
            Some(row_index),
        )
    }));

    let detail_w = cols.saturating_sub(list_w + 2);
    let mut detail: Vec<Vec<crate::seg::Seg>> = Vec::new();
    if cursor == 0
        && let Some(p) = preview
    {
        let tone = match p.status {
            thegn_core::preview::PreviewStatus::Up => hue(Hue::Green),
            thegn_core::preview::PreviewStatus::Seen => hue(Hue::Amber),
            thegn_core::preview::PreviewStatus::Down => hue(Hue::Red),
            thegn_core::preview::PreviewStatus::Unknown => hue(Hue::Amber),
        };
        detail.push(vec![seg(t(), format!("preview port {}", p.port)).bold()]);
        detail.push(vec![
            seg(g2(), "status  "),
            seg(tone, thegn_core::preview::status_label(p.status, p.source)),
            seg(g2(), "   source  "),
            seg(d(), p.source.to_string()),
        ]);
        detail.push(vec![
            seg(g2(), "worktree  "),
            seg(
                d(),
                p.worktree
                    .rsplit('/')
                    .next()
                    .unwrap_or(&p.worktree)
                    .to_string(),
            ),
        ]);
        detail.push(Vec::new());
        detail.push(vec![seg(g2(), "preview url".to_string())]);
        for chunk in wrap_text(&p.url, detail_w) {
            detail.push(vec![seg(hue(Hue::Teal), chunk)]);
        }
    } else {
        let forward_index = cursor.saturating_sub(usize::from(preview.is_some()));
        let fw = &forwards[forward_index];
        detail.extend([
            vec![
                seg(t(), format!("container port {}", fw.container_port)).bold(),
                seg(g2(), "  →  "),
                seg(t(), format!("host port {}", fw.host_port)).bold(),
            ],
            vec![
                seg(g2(), "worktree  "),
                seg(
                    d(),
                    fw.worktree
                        .rsplit('/')
                        .next()
                        .unwrap_or(&fw.worktree)
                        .to_string(),
                ),
            ],
        ]);
        if fw.remapped {
            detail.push(vec![seg(
                hue(Hue::Amber),
                format!(
                    "remapped — {} was taken on the host, so the preview URL is on :{}",
                    fw.container_port, fw.host_port
                ),
            )]);
        }
        detail.push(Vec::new());
        detail.push(vec![seg(g2(), "preview url".to_string())]);
        for chunk in wrap_text(&fw.url, detail_w) {
            detail.push(vec![seg(hue(Hue::Teal), chunk)]);
        }
    }

    rows.extend(list_detail(
        Section::Forward,
        &list_rows,
        &detail,
        cursor,
        list_w,
        ctx.rows.saturating_sub(rows.len() + 1),
    ));
    rows.push(hint_row(&[
        ("↵", "copy url"),
        ("o", "browser"),
        ("n", "watch port"),
        ("a", "add"),
        ("x", "remove"),
    ]));
    rows
}

// ---- tests ------------------------------------------------------------------

pub(super) fn tests(ctx: &SectionCtx) -> Vec<PanelRow> {
    let (data, deep, full) = (&ctx.model.panel, ctx.deep(), ctx.full());
    let mut rows: Vec<PanelRow> = Vec::new();

    // Full-width mode: render the live per-test node tree from TestPanelState.
    if full {
        return tests_full_tree(ctx);
    }

    match &data.tests {
        Some(t) if t.passed + t.failed + t.skipped > 0 => {
            let dur = t
                .history
                .first()
                .map(|h| format!("{:.1}s", h.duration_ms as f64 / 1000.0));
            rows.push(PanelRow::plain(Line::split(
                vec![
                    seg(hue(Hue::Green), format!("✓ {}", t.passed)).bold(),
                    seg(hue(Hue::Red), format!("  ✗ {}", t.failed)).bold(),
                    seg(g(), format!("  ○ {} skip", t.skipped)),
                ],
                dur.map(|d_| vec![seg(g(), d_)]).unwrap_or_default(),
            )));
            let total = (t.passed + t.failed + t.skipped).max(1);
            let frac = t.passed as f32 / total as f32;
            let pct = (frac * 100.0).round() as u32;
            let mut bar = bar_segs(frac, ctx.cols.clamp(12, 28), hue(Hue::Green));
            if t.failed > 0 {
                bar.insert(1, seg(hue(Hue::Red), "█"));
            }
            bar.push(seg(g(), format!(" {pct}%")));
            rows.push(PanelRow::plain(Line::segs(bar)));
            if !t.failures.is_empty() {
                rows.push(PanelRow::blank());
                for (i, (name, _, display)) in t.failures.iter().enumerate() {
                    rows.push(
                        PanelRow::plain(Line::split(
                            vec![seg(hue(Hue::Red), "✗ "), seg(d(), name.clone())],
                            vec![seg(g(), display.clone())],
                        ))
                        .with_hit(PanelHit::Row(Section::Tests, i)),
                    );
                }
            }
            if let Some(err) = &t.error {
                rows.push(PanelRow::plain(Line::segs(vec![
                    sp(2),
                    seg(hue(Hue::Amber), format!("! {err}")),
                ])));
            }
            if deep && t.history.len() > 1 {
                rows.push(PanelRow::blank());
                let durations: Vec<f32> = {
                    // Oldest → newest so "now" reads at the right edge.
                    let mut v: Vec<f32> = t.history.iter().map(|h| h.duration_ms as f32).collect();
                    v.reverse();
                    let max = v.iter().copied().fold(1.0_f32, f32::max);
                    v.into_iter().map(|d| d / max).collect()
                };
                let mut head = vec![seg(g2(), "HISTORY").bold(), sp(2)];
                if full {
                    // Full: a 2-row braille curve of run durations.
                    rows.push(PanelRow::plain(Line::Segs(head)));
                    let w = durations.len().div_ceil(2).max(1);
                    for line in viz::braille_line(&durations, w, 2) {
                        rows.push(PanelRow::plain(Line::segs(vec![sp(1), seg(g(), line)])));
                    }
                } else {
                    // Half: an inline duration sparkline next to the header.
                    head.push(seg(g(), viz::sparkline(&durations)));
                    rows.push(PanelRow::plain(Line::Segs(head)));
                }
                let cap = if full { usize::MAX } else { 4 };
                for h in t.history.iter().take(cap) {
                    let mark = if h.failed > 0 {
                        seg(hue(Hue::Red), format!(" ✗{}", h.failed))
                    } else {
                        seg(hue(Hue::Green), " ✓ ")
                    };
                    rows.push(PanelRow::plain(Line::split(
                        vec![
                            mark,
                            seg(
                                g(),
                                format!("  {}✓ · {:.1}s", h.passed, h.duration_ms as f64 / 1000.0),
                            ),
                        ],
                        vec![seg(g(), h.branch.clone())],
                    )));
                }
            }
        }
        _ => rows.push(PanelRow::plain(Line::segs(vec![seg(
            g(),
            "no test runs yet",
        )]))),
    }
    let filter = &ctx.ui.tests.filter;
    if !filter.is_empty() || ctx.ui.tests.filter_editing {
        let mut chip = vec![seg(g2(), format!("/ {filter}"))];
        if ctx.ui.tests.filter_editing {
            chip.push(seg(hue(Hue::Amber), "|"));
        }
        chip.push(seg(
            g2(),
            if ctx.ui.tests.filter_editing {
                "  (Esc clears)"
            } else {
                "  (/ then Esc clears)"
            },
        ));
        rows.push(PanelRow::plain(Line::segs(chip)));
    }
    rows.push(PanelRow::blank());
    rows.push(hint_row(&[
        ("r", "run"),
        ("R", "all"),
        ("f", "failed"),
        ("O", "output"),
    ]));
    rows
}

// ---- tests full tree ---------------------------------------------------------

fn tests_full_tree(ctx: &SectionCtx) -> Vec<PanelRow> {
    use crate::seg::Tok;
    use crate::testkit::model::{TestNodeKind, TestState};

    let ts = &ctx.ui.tests;
    let mut rows: Vec<PanelRow> = Vec::new();

    // Header: summary counts + running indicator.
    let s = &ts.summary;
    let mut header: Vec<crate::seg::Seg> = Vec::new();
    if s.running {
        header.push(seg(hue(Hue::Amber), "… running  "));
    }
    if s.passed > 0 {
        header.push(seg(hue(Hue::Green), format!("✓ {}  ", s.passed)));
    }
    if s.failed > 0 {
        header.push(seg(hue(Hue::Red), format!("✗ {}  ", s.failed)));
    }
    if s.skipped > 0 {
        header.push(seg(g2(), format!("○ {} skip", s.skipped)));
    }
    if header.is_empty() {
        header.push(seg(g2(), "no tests discovered"));
    }
    if s.stale {
        header.push(seg(hue(Hue::Amber), "  stale"));
    }
    rows.push(PanelRow::plain(Line::segs(header)));
    if !ts.filter.is_empty() || ts.filter_editing {
        let mut filter = vec![seg(g2(), format!("/ {}", ts.filter))];
        if ts.filter_editing {
            filter.push(seg(hue(Hue::Amber), "|"));
        }
        filter.push(seg(
            g2(),
            if ts.filter_editing {
                "  (Esc clears)"
            } else {
                "  (/ then Esc clears)"
            },
        ));
        rows.push(PanelRow::plain(Line::segs(filter)));
    }

    if ts.nodes.is_empty() {
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            g2(),
            "run tests to populate the tree",
        )])));
        rows.push(super::hint_row(&[
            ("r", "run"),
            ("f", "failed"),
            ("O", "output"),
            ("R", "all"),
            ("/", "filter"),
        ]));
        rows.push(super::hint_row(&[
            ("F", "file"),
            ("p", "pkg"),
            ("d", "debug"),
            ("o", "editor"),
            ("b", "peek"),
            ("↵", "open"),
            ("u", "rediscover"),
        ]));
        return rows;
    }

    let visible = ts.visible_indices();

    // Two-column layout: left=tree list, right=detail for selected node.
    let list_w = (ctx.cols / 2).clamp(24, 50);
    let detail_w = ctx.cols.saturating_sub(list_w + 2);
    // Build left column rows.
    let list_rows: Vec<Vec<crate::seg::Seg>> = visible
        .iter()
        .enumerate()
        .map(|(vis_pos, &node_idx)| {
            let node = &ts.nodes[node_idx];
            let selected = vis_pos == ts.cursor;
            match node.kind {
                TestNodeKind::Group => {
                    let arrow = if selected { "▶ " } else { "  " };
                    vec![
                        seg(if selected { super::t() } else { g2() }, arrow),
                        seg(
                            if selected { super::t() } else { super::d() },
                            display_cell(&node.label),
                        )
                        .bold(),
                    ]
                }
                TestNodeKind::Test | TestNodeKind::Failure => {
                    let (glyph, glyph_col) = match node.state {
                        TestState::Pass => ("✓", hue(Hue::Green)),
                        TestState::Fail => ("✗", hue(Hue::Red)),
                        TestState::Running => ("…", hue(Hue::Amber)),
                        TestState::Skip => ("○", g2()),
                        TestState::Unknown => ("·", g2()),
                    };
                    let indent = if node.depth > 0 { 2 } else { 0 };
                    // Measure the glyph in terminal cells, not UTF-8 bytes:
                    // `✓` is 3 bytes but 1 cell, so a byte count clipped every
                    // label two columns early.
                    let glyph_w = thegn_core::ui_text::text_cells(glyph);
                    let name_w = list_w.saturating_sub(indent + glyph_w + 1);
                    let label = display_cell(&node.label);
                    let label = crate::seg::clip_end(&label, name_w);
                    let mut segs = Vec::new();
                    if indent > 0 {
                        segs.push(sp(indent));
                    }
                    segs.push(seg(glyph_col, glyph));
                    segs.push(seg(g2(), " "));
                    segs.push(seg(if selected { super::t() } else { super::d() }, label));
                    segs
                }
            }
        })
        .collect();

    // Build right column: detail for the cursor's node.
    let selected_idx = visible.get(ts.cursor).copied();
    let detail_rows: Vec<Vec<crate::seg::Seg>> = if let Some(node_idx) = selected_idx
        && let Some(node) = ts.nodes.get(node_idx)
    {
        let mut d_rows: Vec<Vec<crate::seg::Seg>> = Vec::new();
        match node.kind {
            TestNodeKind::Group => {
                let group_tests = group_members(&ts.nodes, node_idx);
                let p = group_tests
                    .iter()
                    .filter(|n| n.state == TestState::Pass)
                    .count();
                let f = group_tests
                    .iter()
                    .filter(|n| n.state == TestState::Fail)
                    .count();
                d_rows.push(vec![
                    seg(hue(Hue::Green), format!("✓ {p}  ")),
                    seg(hue(Hue::Red), format!("✗ {f}")),
                ]);
            }
            TestNodeKind::Test | TestNodeKind::Failure => {
                let (glyph, glyph_col) = match node.state {
                    TestState::Pass => ("✓ PASS", hue(Hue::Green)),
                    TestState::Fail => ("✗ FAIL", hue(Hue::Red)),
                    TestState::Running => ("… running", hue(Hue::Amber)),
                    TestState::Skip => ("○ skip", g2()),
                    TestState::Unknown => ("· unknown", g2()),
                };
                d_rows.push(vec![seg(glyph_col, glyph)]);
                d_rows.push(vec![seg(super::t(), node.id.clone())]);
                if let Some(loc) = &node.location {
                    let loc_str = format!("{}:{}", loc.path, loc.line);
                    let loc_str: String = loc_str.chars().take(detail_w).collect();
                    d_rows.push(vec![seg(g2(), "at  "), seg(super::d(), loc_str)]);
                }
                if let Some(msg) = &node.message {
                    d_rows.push(vec![]);
                    for chunk in msg.chars().collect::<Vec<_>>().chunks(detail_w.max(1)) {
                        let s: String = chunk.iter().collect();
                        d_rows.push(vec![seg(hue(Hue::Red), s)]);
                    }
                }
            }
        }
        d_rows
    } else {
        vec![vec![seg(g2(), "select a test")]]
    };

    // Merge list + detail while keeping detail pinned beside the cursor.
    let list_entries: Vec<(Vec<crate::seg::Seg>, Option<usize>)> = list_rows
        .into_iter()
        .enumerate()
        .map(|(i, row)| (row, (i < visible.len()).then_some(i)))
        .collect();
    rows.extend(
        super::list_detail(
            Section::Tests,
            &list_entries,
            &detail_rows,
            ts.cursor,
            list_w,
            ctx.rows.saturating_sub(rows.len() + 2),
        )
        .into_iter()
        .map(|row| {
            if matches!(row.hit, Some(PanelHit::Row(Section::Tests, i)) if i == ts.cursor) {
                row.with_bg(Tok::SelAccent)
            } else {
                row
            }
        }),
    );

    rows.push(super::hint_row(&[
        ("r", "run"),
        ("f", "failed"),
        ("R", "all"),
        ("O", "output"),
        ("/", "filter"),
        ("u", "rediscover"),
    ]));
    rows.push(super::hint_row(&[
        ("F", "file"),
        ("p", "pkg"),
        ("d", "debug"),
        ("o", "editor"),
        ("b", "peek"),
        ("↵", "open"),
    ]));
    rows
}

/// The tests listed under the group header at `group_idx`: every following
/// non-group node up to the next group header. This is exactly the set the
/// tree shows beneath the header, so the group's `✓`/`✗` counts can never
/// include another group's tests (the old id-prefix/name predicate matched
/// nearly every test in the suite, and `foo` also matched `foobar::*`).
fn group_members(
    nodes: &[crate::testkit::model::TestNode],
    group_idx: usize,
) -> Vec<&crate::testkit::model::TestNode> {
    use crate::testkit::model::TestNodeKind;
    nodes
        .iter()
        .skip(group_idx.saturating_add(1))
        .take_while(|n| n.kind != TestNodeKind::Group)
        .collect()
}

// ---- sandbox ----------------------------------------------------------------

/// Render the unified activity timeline (sandbox audit + LLM-proxy spend) for the
/// active worktree, newest first. Shared by the OCI and non-OCI branches of the
/// sandbox section. Empty input ⇒ no rows (no header).
fn timeline_section(events: &[thegn_core::models::TimelineEvent]) -> Vec<PanelRow> {
    use thegn_core::models::TimelineSource;
    let mut rows: Vec<PanelRow> = Vec::new();
    if events.is_empty() {
        return rows;
    }
    rows.push(PanelRow::blank());
    rows.push(PanelRow::plain(Line::segs(vec![
        seg(g2(), "TIMELINE").bold(),
    ])));
    for ev in events {
        let kind_col = match ev.kind.as_str() {
            "network" => hue(Hue::Amber),
            "die" | "error" => hue(Hue::Red),
            "request" => hue(Hue::Green),
            _ => g(),
        };
        let src = match ev.source {
            TimelineSource::Sandbox => "sbx",
        };
        let detail = if ev.detail.is_empty() {
            "—".to_string()
        } else {
            ev.detail.clone()
        };
        // Right-align the event's age — a timeline without time reads as a
        // meaningless list of words.
        let ago = timeline_age(ev.ts_ms);
        rows.push(PanelRow::plain(Line::split(
            vec![
                sp(2),
                seg(g2(), format!("{src} ")),
                seg(kind_col, format!("{:<8}", ev.kind)),
                seg(d(), detail),
            ],
            vec![seg(g2(), ago)],
        )));
    }
    rows
}

/// The right-aligned age of a timeline event. `TimelineEvent::ts_ms` is epoch
/// milliseconds; `util::age` takes epoch seconds, so passing `ts_ms` directly
/// clamped every row to `0s`.
fn timeline_age(ts_ms: i64) -> String {
    thegn_core::util::age(ts_ms.div_euclid(1000))
}

pub(super) fn sandbox(ctx: &SectionCtx) -> Vec<PanelRow> {
    let show_all = crate::panel::scope::system_all();
    sandbox_with(ctx, show_all)
}

fn sandbox_with(ctx: &SectionCtx, show_all: bool) -> Vec<PanelRow> {
    if ctx.full() && !ctx.model.containers.is_empty() {
        return sandbox_full_with(ctx, show_all);
    }
    let (model, deep) = (ctx.model, ctx.deep());
    let mut rows: Vec<PanelRow> = Vec::new();
    rows.extend(sandbox_state_rows(model));
    // Full remote-placement detail (ssh:host, k8s:ns/pod, sprite:<id>); the
    // tab bar carries only the terse kind chip. Local worktrees show nothing.
    if let Some(placement) = &model.active_placement_label {
        rows.push(PanelRow::plain(Line::segs(vec![
            seg(g(), "host "),
            seg(f(), placement.clone()),
        ])));
    }
    let active = model
        .containers
        .iter()
        .find(|c| c.ours && c.name == model.active_container_name);
    match active {
        Some(c) => {
            let (bullet, bullet_label) = match &model.container_health {
                crate::chrome::ContainerHealth::Degraded(reason) => {
                    (seg(hue(Hue::Amber), "⚠ degraded"), Some(reason.clone()))
                }
                _ => (seg(hue(Hue::Green), "● running"), None),
            };
            rows.push(PanelRow::plain(Line::split(
                vec![
                    bullet,
                    seg(g(), format!(" · {} · ", c.backend)),
                    seg(d(), c.name.clone()),
                ],
                vec![seg(g(), c.status.clone())],
            )));
            if let Some(reason) = bullet_label {
                rows.push(PanelRow::plain(Line::segs(vec![
                    sp(2),
                    seg(hue(Hue::Amber), reason),
                ])));
            }
            if !c.cpu.is_empty() || !c.mem.is_empty() {
                rows.push(PanelRow::plain(Line::segs(vec![
                    seg(g(), "cpu "),
                    seg(d(), c.cpu.clone()),
                    seg(g(), "  mem "),
                    seg(d(), c.mem.clone()),
                    seg(g(), "  net "),
                    seg(d(), c.net.clone()),
                ])));
            }
            // (The old `policy` row printed a hardcoded constant and the
            // MOUNTS block read a field nothing populates — both removed
            // rather than rendering fiction as inspection data.)
            if deep {
                rows.extend(timeline_section(&model.timeline));
            }
        }
        None => {
            // Non-OCI sandboxes (bwrap/systemd on Linux, apple/wsl images
            // aside, the Windows backends) don't create podman/docker
            // containers but ARE active — resolve the label through the ONE
            // backend vocabulary instead of a hand-rolled string match that
            // covered only bwrap/systemd and reported everything else (apple,
            // wsl, appcontainer, jobobject, a remote `oci_host` daemon) as
            // "not sandboxed". Wrong-direction failure for a security readout.
            let backend = model.active_sandbox_backend.as_str();
            let parsed = thegn_core::sandbox::Backend::parse(backend);
            match parsed {
                Some(b) if b.is_host_toolchain() => {
                    rows.push(PanelRow::plain(Line::segs(vec![
                        seg(hue(Hue::Green), "● active"),
                        seg(g(), format!("  {backend}")),
                    ])));
                }
                // A recorded OCI backend whose container isn't in the local
                // probe (remote `oci_host` daemon, or the probe raced) — say
                // what's configured rather than denying the sandbox exists.
                Some(b) if b.is_oci() => {
                    rows.push(PanelRow::plain(Line::segs(vec![
                        seg(hue(Hue::Amber), "◌ sandboxed"),
                        seg(g(), format!("  {backend} · container not visible here")),
                    ])));
                }
                _ => {
                    rows.push(PanelRow::plain(Line::segs(vec![seg(
                        g2(),
                        "○ not sandboxed",
                    )])));
                    rows.push(PanelRow::plain(Line::segs(vec![
                        sp(2),
                        seg(g2(), "sandbox off — set [sandbox] backend (see F1)"),
                    ])));
                }
            }
            if !model.containers.is_empty() {
                rows.push(PanelRow::plain(Line::segs(vec![seg(
                    g(),
                    format!("{} other container(s) running", model.containers.len()),
                )])));
            }
            // Non-OCI backends create no container, but proxy spend (and any
            // host-synthesized pane events) still belong to this worktree.
            if deep {
                rows.extend(timeline_section(&model.timeline));
            }
        }
    }
    // Deep views: every container on the machine — but only under the
    // System-tab "all" toggle (`g`). By default the Sandbox section is scoped
    // to this worktree's own sandbox (the health block above), so a sibling
    // worktree's / another host's containers don't clutter the view. A hint
    // advertises the toggle; at the resting width the hint row below carries
    // it, so pressing `g` is never invisible.
    if deep && !show_all && !model.containers.is_empty() {
        rows.push(PanelRow::blank());
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            g2(),
            format!("g: show all {} containers", model.containers.len()),
        )])));
    }
    if deep && show_all && !model.containers.is_empty() {
        let visible = crate::handlers::sandbox_panel::visible_containers(
            &model.containers,
            &model.active_container_name,
            show_all,
        );
        let cursor = ctx.ui.cursor.min(visible.len().saturating_sub(1));
        rows.push(PanelRow::blank());
        rows.push(PanelRow::plain(Line::segs(vec![
            seg(g2(), "ALL CONTAINERS").bold(),
            seg(g(), format!("  {}", visible.len())),
        ])));
        for (i, c) in visible.iter().enumerate() {
            let selected = i == cursor;
            let mark = if c.ours {
                seg(hue(Hue::Green), "● ")
            } else {
                seg(g2(), "○ ")
            };
            let row = PanelRow::plain(Line::split(
                vec![
                    seg(super::t(), if selected { "▶ " } else { "  " }),
                    mark,
                    seg(if selected { super::t() } else { d() }, c.name.clone()),
                    seg(g(), format!(" · {}", c.backend)),
                ],
                vec![seg(
                    g(),
                    format!("cpu {} · mem {} · net {}", c.cpu, c.mem, c.net),
                )],
            ))
            .with_hit(PanelHit::Row(Section::Sandbox, i));
            rows.push(if selected {
                row.with_bg(crate::seg::Tok::SelAccent)
            } else {
                row
            });
        }
    }
    if let Some(row) = sandbox_hint(ctx, show_all) {
        rows.push(row);
    }
    rows
}

/// Full: the containers table beside the activity timeline (both datasets are
/// already on the model — the narrow widths just can't seat them side by side).
/// Container rows are cursor targets so the container action keys act on the
/// highlighted row.
fn sandbox_full_with(ctx: &SectionCtx, show_all: bool) -> Vec<PanelRow> {
    use super::{list_detail, rule, t};
    let model = ctx.model;
    let cols = ctx.cols;
    let mut rows: Vec<PanelRow> = Vec::new();

    let active = model
        .containers
        .iter()
        .find(|c| c.ours && c.name == model.active_container_name);
    let degraded = active.is_some()
        && matches!(
            &model.container_health,
            crate::chrome::ContainerHealth::Degraded(_)
        );
    // Keep enough body space for the selected container and timeline, plus
    // the trailing action hint, before fitting optional orphan names.
    let reserved_rows = 2
        + 1 // trailing action hint
        + 1 // rule above the list/detail body
        + if model.active_placement_label.is_some() {
            1
        } else {
            0
        }
        + if active.is_some() { 1 } else { 0 }
        + if degraded { 1 } else { 0 };
    rows.extend(sandbox_state_rows_with_budget(
        model,
        ctx.rows.saturating_sub(reserved_rows),
    ));

    if let Some(placement) = &model.active_placement_label {
        rows.push(PanelRow::plain(Line::segs(vec![
            seg(g(), "host "),
            seg(f(), placement.clone()),
        ])));
    }
    if let Some(c) = active {
        let (bullet, degraded) = match &model.container_health {
            crate::chrome::ContainerHealth::Degraded(reason) => {
                (seg(hue(Hue::Amber), "⚠ degraded"), Some(reason.clone()))
            }
            _ => (seg(hue(Hue::Green), "● running"), None),
        };
        rows.push(PanelRow::plain(Line::split(
            vec![
                bullet,
                seg(g(), format!(" · {} · ", c.backend)),
                seg(d(), c.name.clone()),
            ],
            vec![seg(g(), c.status.clone())],
        )));
        if let Some(reason) = degraded {
            rows.push(PanelRow::plain(Line::segs(vec![
                sp(2),
                seg(hue(Hue::Amber), reason),
            ])));
        }
    }
    rows.push(rule());

    let visible = crate::handlers::sandbox_panel::visible_containers(
        &model.containers,
        &model.active_container_name,
        show_all,
    );
    let cursor = ctx.ui.cursor.min(visible.len().saturating_sub(1));
    let list_w = (cols / 2).clamp(30, 60);
    let mut list_rows: Vec<Vec<crate::seg::Seg>> = vec![vec![
        seg(g2(), "CONTAINERS").bold(),
        seg(g(), format!("  {}", visible.len())),
    ]];
    for (i, c) in visible.iter().enumerate() {
        let sel = i == cursor;
        let mark = if c.ours {
            seg(hue(Hue::Green), "● ")
        } else {
            seg(g2(), "○ ")
        };
        list_rows.push(vec![
            seg(if sel { t() } else { g() }, if sel { "▶ " } else { "  " }),
            mark,
            seg(if sel { t() } else { d() }, c.name.clone()),
            seg(g(), format!(" · {} · {}", c.backend, c.status)),
        ]);
    }
    if let Some(c) = visible.get(cursor) {
        list_rows.push(Vec::new());
        list_rows.push(vec![
            seg(g(), "cpu "),
            seg(d(), c.cpu.clone()),
            seg(g(), "  mem "),
            seg(d(), c.mem.clone()),
            seg(g(), "  net "),
            seg(d(), c.net.clone()),
        ]);
        if !c.image.is_empty() {
            list_rows.push(vec![seg(g(), "image "), seg(d(), c.image.clone())]);
        }
        if !c.mounts.is_empty() {
            list_rows.push(vec![seg(g(), "mounts "), seg(d(), c.mounts.clone())]);
        }
    }

    let mut detail: Vec<Vec<crate::seg::Seg>> = vec![vec![seg(g2(), "TIMELINE").bold()]];
    if model.timeline.is_empty() {
        detail.push(vec![seg(g2(), "no recorded activity".to_string())]);
    }
    for ev in &model.timeline {
        use thegn_core::models::TimelineSource;
        let kind_col = match ev.kind.as_str() {
            "network" => hue(Hue::Amber),
            "die" | "error" => hue(Hue::Red),
            "request" => hue(Hue::Green),
            _ => g(),
        };
        let src = match ev.source {
            TimelineSource::Sandbox => "sbx",
        };
        let detail_txt = if ev.detail.is_empty() {
            "—".to_string()
        } else {
            ev.detail.clone()
        };
        detail.push(vec![
            seg(g2(), format!("{src} ")),
            seg(kind_col, format!("{:<8}", ev.kind)),
            seg(d(), detail_txt),
            seg(g2(), format!("  {}", timeline_age(ev.ts_ms))),
        ]);
    }

    let list_entries: Vec<(Vec<crate::seg::Seg>, Option<usize>)> = list_rows
        .into_iter()
        .enumerate()
        .map(|(row_i, row)| {
            let hit = (row_i >= 1 && row_i <= visible.len()).then_some(row_i.saturating_sub(1));
            (row, hit)
        })
        .collect();
    rows.extend(
        list_detail(
            Section::Sandbox,
            &list_entries,
            &detail,
            cursor,
            list_w,
            ctx.rows.saturating_sub(rows.len() + 1),
        )
        .into_iter()
        .map(|row| {
            if matches!(row.hit, Some(PanelHit::Row(Section::Sandbox, i)) if i == cursor) {
                row.with_bg(crate::seg::Tok::SelAccent)
            } else {
                row
            }
        }),
    );
    if let Some(row) = sandbox_hint(ctx, show_all) {
        rows.push(row);
    }
    rows
}

/// Sandbox state that must remain visible at every panel width.
fn sandbox_state_rows(model: &crate::chrome::FrameModel) -> Vec<PanelRow> {
    sandbox_state_rows_with_budget(model, usize::MAX)
}

fn sandbox_state_rows_with_budget(
    model: &crate::chrome::FrameModel,
    max_rows: usize,
) -> Vec<PanelRow> {
    let mut rows = Vec::new();
    if let Some(profile) = model.active_sandbox_profile_pin.as_deref() {
        rows.push(PanelRow::plain(Line::segs(vec![
            seg(g(), "isolation  "),
            seg(f(), format!("{profile} (pinned for this worktree)")),
        ])));
    }
    // Startup orphan cleanup state is hydrated from the startup removal record.
    if !model.startup_orphans_removed.is_empty() {
        let optional_rows = max_rows.saturating_sub(rows.len() + 1);
        let names = model.startup_orphans_removed.len().min(optional_rows);
        if optional_rows > names {
            rows.push(PanelRow::blank());
        }
        rows.push(PanelRow::plain(Line::segs(vec![
            seg(hue(Hue::Amber), "⚠"),
            seg(
                g(),
                format!(
                    " removed {} orphan container(s) at startup",
                    model.startup_orphans_removed.len()
                ),
            ),
        ])));
        for name in model.startup_orphans_removed.iter().take(names) {
            rows.push(PanelRow::plain(Line::segs(vec![
                sp(2),
                seg(d(), name.clone()),
            ])));
        }
    }
    rows
}

fn sandbox_hint(ctx: &SectionCtx, show_all: bool) -> Option<PanelRow> {
    let model = ctx.model;
    let target = crate::handlers::sandbox_panel::target(
        &model.containers,
        &model.active_container_name,
        show_all,
        ctx.ui.width,
        ctx.ui.cursor,
    );
    let mut hints = Vec::new();
    if let Some(container) = target {
        if container.ours {
            hints.extend([("s", "stop"), ("r", "restart"), ("l", "logs")]);
        } else {
            hints.extend([("l", "logs"), ("", "(read-only)")]);
        }
    }
    if !model.containers.is_empty() {
        hints.push((
            "g",
            if show_all {
                "this worktree"
            } else {
                "all containers"
            },
        ));
    }
    if hints.is_empty() {
        None
    } else {
        Some(hint_row(&hints))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chrome::FrameModel;
    use crate::layout::PanelWidth;
    use crate::panel::PanelUi;
    use thegn_core::sandbox::ContainerInfo;

    fn container(name: &str, ours: bool) -> ContainerInfo {
        ContainerInfo {
            name: name.into(),
            image: "image".into(),
            status: "running".into(),
            ours,
            backend: "podman".into(),
            cpu: String::new(),
            mem: String::new(),
            net: String::new(),
            containment: "worktree+caches".into(),
            mounts: String::new(),
        }
    }

    fn model_with_containers() -> FrameModel {
        FrameModel {
            containers: vec![
                container("thegn-repo-home", true),
                container("postgres-dev", false),
            ],
            active_container_name: "thegn-repo-home".into(),
            ..FrameModel::default()
        }
    }

    fn text(rows: &[PanelRow]) -> String {
        rows.iter()
            .flat_map(|row| match &row.line {
                Line::Segs(segs) => segs.iter().map(|seg| seg.text.as_str()).collect::<Vec<_>>(),
                Line::Split { l, r } => l.iter().chain(r).map(|seg| seg.text.as_str()).collect(),
                Line::SplitMinLeft { l, r, .. } => {
                    l.iter().chain(r).map(|seg| seg.text.as_str()).collect()
                }
                Line::Blank | Line::Fill { .. } => Vec::new(),
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn timeline_event(age_secs: i64) -> thegn_core::models::TimelineEvent {
        thegn_core::models::TimelineEvent {
            ts_ms: thegn_core::util::now_ms() - age_secs * 1000,
            source: thegn_core::models::TimelineSource::Sandbox,
            kind: "exec".into(),
            detail: "3f8a1c".into(),
        }
    }

    #[test]
    fn timeline_age_converts_milliseconds_to_the_seconds_formatter() {
        assert_eq!(timeline_age(thegn_core::util::now_ms() - 7_200_000), "2h");
        assert_eq!(timeline_age(thegn_core::util::now_ms() - 120_000), "2m");
        assert_eq!(
            timeline_age(thegn_core::util::now_ms() - 3 * 86_400_000),
            "3d"
        );
    }

    #[test]
    fn timeline_age_shows_in_the_panel_timeline_block() {
        let rows = timeline_section(&[timeline_event(7_200)]);
        let rendered = text(&rows);
        assert!(rendered.contains("2h"), "timeline age: {rendered}");
        assert!(!rendered.contains("0s"), "timeline age: {rendered}");
    }

    #[test]
    fn timeline_age_shows_in_the_full_view_detail_pane() {
        let model = FrameModel {
            timeline: vec![timeline_event(7_200)],
            ..model_with_containers()
        };
        let ui = PanelUi {
            open: Section::Sandbox,
            width: PanelWidth::Full,
            ..PanelUi::default()
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 200,
            rows: 40,
        };
        let rendered = text(&sandbox_full_with(&ctx, false));
        assert!(rendered.contains("2h"), "full timeline age: {rendered}");
    }

    #[test]
    fn full_respects_worktree_scope() {
        let model = model_with_containers();
        let ui = PanelUi {
            open: Section::Sandbox,
            width: PanelWidth::Full,
            ..PanelUi::default()
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 100,
            rows: 30,
        };
        assert!(!text(&sandbox_full_with(&ctx, false)).contains("postgres-dev"));
    }

    #[test]
    fn full_view_keeps_pinned_profile_and_startup_orphan_notice() {
        let model = FrameModel {
            active_sandbox_profile_pin: Some("sealed".into()),
            startup_orphans_removed: vec!["thegn-stale".into()],
            ..model_with_containers()
        };
        let ui = PanelUi {
            open: Section::Sandbox,
            width: PanelWidth::Full,
            ..PanelUi::default()
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 100,
            rows: 30,
        };

        let rendered = text(&sandbox_full_with(&ctx, false));

        assert!(
            rendered.contains("sealed (pinned for this worktree)"),
            "full sandbox view omitted profile pin: {rendered}"
        );
        assert!(
            rendered.contains("removed 1 orphan container(s) at startup"),
            "full sandbox view omitted orphan notice: {rendered}"
        );
        assert!(rendered.contains("thegn-stale"), "orphan name: {rendered}");
    }

    #[test]
    fn short_full_view_keeps_state_selected_container_and_timeline() {
        let model = FrameModel {
            active_sandbox_profile_pin: Some("sealed".into()),
            startup_orphans_removed: vec!["thegn-stale".into()],
            timeline: vec![timeline_event(7_200)],
            containers: vec![container("thegn-repo-home", true)],
            ..model_with_containers()
        };
        let ui = PanelUi {
            open: Section::Sandbox,
            width: PanelWidth::Full,
            ..PanelUi::default()
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 100,
            rows: 7,
        };

        let rows = sandbox_with(&ctx, false);
        let rendered = text(&rows);
        assert!(rendered.contains("sealed (pinned for this worktree)"));
        assert!(rendered.contains("removed 1 orphan container(s) at startup"));
        assert!(!rendered.contains("thegn-stale"));
        assert!(rendered.contains("3f8a1c"), "timeline missing: {rendered}");
        assert!(
            rows.iter()
                .any(|row| matches!(row.hit, Some(PanelHit::Row(Section::Sandbox, 0)))),
            "selected container hit missing: {rendered}"
        );
    }

    #[test]
    fn half_all_container_rows_have_contiguous_hits() {
        let model = model_with_containers();
        let ui = PanelUi {
            open: Section::Sandbox,
            width: PanelWidth::Half,
            cursor: 1,
            ..PanelUi::default()
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 60,
            rows: 30,
        };
        let rows = sandbox_with(&ctx, true);
        let hits: Vec<usize> = rows
            .iter()
            .filter_map(|row| match row.hit {
                Some(PanelHit::Row(Section::Sandbox, index)) => Some(index),
                _ => None,
            })
            .collect();
        assert_eq!(hits, vec![0, 1]);
    }

    #[test]
    fn off_state_has_setup_banner_without_dead_actions() {
        let model = FrameModel::default();
        let ui = PanelUi {
            open: Section::Sandbox,
            width: PanelWidth::Normal,
            ..PanelUi::default()
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 40,
            rows: 12,
        };
        let rows = sandbox_with(&ctx, false);
        let rendered = text(&rows);
        assert!(rendered.contains("sandbox off — set [sandbox] backend (see F1)"));
        assert!(!rendered.contains("s stop"));
        assert!(!rendered.contains("r restart"));
        assert!(!rendered.contains("l logs"));
    }

    #[test]
    fn off_state_with_no_containers_has_no_empty_hint_row() {
        let model = FrameModel::default();
        let ui = PanelUi {
            open: Section::Sandbox,
            width: PanelWidth::Normal,
            ..PanelUi::default()
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 40,
            rows: 12,
        };
        assert!(sandbox_hint(&ctx, false).is_none());
    }

    fn render_share(width: PanelWidth, view: crate::share::ShareView) -> String {
        let model = FrameModel {
            shares: vec![view],
            ..FrameModel::default()
        };
        let ui = PanelUi {
            open: Section::Share,
            width,
            ..PanelUi::default()
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 100,
            rows: 30,
        };
        text(&share(&ctx))
    }

    fn share_view(endpoint: thegn_svc::share::PublicEndpoint) -> crate::share::ShareView {
        crate::share::ShareView {
            worktree: "/wt".into(),
            port: 3000,
            url: Some(endpoint.canonical()),
            endpoint: Some(endpoint),
            failed: false,
            stopping: false,
            error: None,
            provider: "bore",
            public: true,
        }
    }

    // Positive control: URL rows are rendered in the normal panel and sanitized at the segment boundary.
    #[test]
    fn share_normal_row_shows_sanitized_url_endpoint() {
        let view = crate::share::ShareView {
            url: Some("https://safe.example\u{1b}[31m".into()),
            ..share_view(
                thegn_svc::share::PublicEndpoint::parse_url("https://safe.example")
                    .expect("valid URL endpoint"),
            )
        };
        let rendered = render_share(PanelWidth::Normal, view);
        assert!(rendered.contains("https://safe.example"));
        assert!(!rendered.chars().any(char::is_control));
    }

    // Positive control: opaque ticket rows remain display data in the normal panel.
    #[test]
    fn share_ticket_row_is_data_not_a_shell_command() {
        let rendered = render_share(
            PanelWidth::Normal,
            share_view(
                thegn_svc::share::PublicEndpoint::parse_ticket("opaque-ticket_7")
                    .expect("valid opaque ticket"),
            ),
        );
        assert!(rendered.contains("opaque-ticket_7"));
        assert!(!rendered.contains("dumbpipe"));
        assert!(!rendered.contains("connect-tcp"));
    }

    // Positive control: socket endpoints stay host:port authorities in the normal panel.
    #[test]
    fn share_socket_row_renders_host_port() {
        let rendered = render_share(
            PanelWidth::Normal,
            share_view(
                thegn_svc::share::UrlRule::Fixed("bore.pub:4123".into())
                    .fixed()
                    .expect("valid socket endpoint"),
            ),
        );
        assert!(rendered.contains("bore.pub:4123"));
        assert!(!rendered.contains("https://bore.pub:4123"));
        assert!(!rendered.contains("http://bore.pub:4123"));
    }

    // Positive control: failed share errors are sanitized before they reach normal rows.
    #[test]
    fn share_failed_row_has_no_control_characters() {
        let rendered = render_share(
            PanelWidth::Normal,
            crate::share::ShareView {
                port: 3000,
                failed: true,
                error: Some("boom\u{1b}[31m".into()),
                ..Default::default()
            },
        );
        assert!(rendered.contains("boom"));
        assert!(!rendered.chars().any(char::is_control));
    }

    // Positive control: URL rows are rendered in the full panel and sanitized at the segment boundary.
    #[test]
    fn share_full_row_shows_sanitized_url_endpoint() {
        let view = crate::share::ShareView {
            url: Some("https://safe.example\u{1b}[31m".into()),
            ..share_view(
                thegn_svc::share::PublicEndpoint::parse_url("https://safe.example")
                    .expect("valid URL endpoint"),
            )
        };
        let rendered = render_share(PanelWidth::Full, view);
        assert!(rendered.contains("https://safe.example"));
        assert!(!rendered.chars().any(char::is_control));
    }

    // Positive control: opaque ticket rows remain display data in the full panel.
    #[test]
    fn share_full_ticket_row_is_data_not_a_shell_command() {
        let rendered = render_share(
            PanelWidth::Full,
            share_view(
                thegn_svc::share::PublicEndpoint::parse_ticket("opaque-ticket_7")
                    .expect("valid opaque ticket"),
            ),
        );
        assert!(rendered.contains("opaque-ticket_7"));
        assert!(!rendered.contains("dumbpipe"));
        assert!(!rendered.contains("connect-tcp"));
    }

    // Positive control: socket endpoints stay host:port authorities in the full panel.
    #[test]
    fn share_full_socket_row_renders_host_port() {
        let rendered = render_share(
            PanelWidth::Full,
            share_view(
                thegn_svc::share::UrlRule::Fixed("bore.pub:4123".into())
                    .fixed()
                    .expect("valid socket endpoint"),
            ),
        );
        assert!(rendered.contains("bore.pub:4123"));
        assert!(!rendered.contains("https://bore.pub:4123"));
        assert!(!rendered.contains("http://bore.pub:4123"));
    }

    // Positive control: failed share errors are sanitized before they reach full rows.
    #[test]
    fn share_full_failed_row_has_no_control_characters() {
        let rendered = render_share(
            PanelWidth::Full,
            crate::share::ShareView {
                port: 3000,
                failed: true,
                error: Some("boom\u{1b}[31m".into()),
                ..Default::default()
            },
        );
        assert!(rendered.contains("boom"));
        assert!(!rendered.chars().any(char::is_control));
    }

    #[test]
    fn share_full_failed_with_empty_error_still_says_failed() {
        let rendered = render_share(
            PanelWidth::Full,
            crate::share::ShareView {
                port: 3000,
                failed: true,
                error: Some(String::new()),
                ..Default::default()
            },
        );
        assert!(rendered.contains("failed"), "{rendered}");
    }

    fn test_node(
        id: &str,
        kind: crate::testkit::model::TestNodeKind,
        state: crate::testkit::model::TestState,
    ) -> crate::testkit::model::TestNode {
        crate::testkit::model::TestNode {
            id: id.into(),
            label: id.into(),
            depth: usize::from(kind != crate::testkit::model::TestNodeKind::Group),
            kind,
            state,
            location: None,
            message: None,
            placeholder: false,
        }
    }

    fn render_tests_full(ui: &PanelUi, cols: usize) -> String {
        let model = FrameModel::default();
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui,
            cols,
            rows: 40,
        };
        text(&tests_full_tree(&ctx))
    }

    #[test]
    fn tests_full_group_detail_counts_only_its_own_members() {
        use crate::testkit::model::{TestNodeKind as K, TestState as S};
        let mut ui = PanelUi {
            open: Section::Tests,
            width: PanelWidth::Full,
            ..PanelUi::default()
        };
        ui.tests.nodes = vec![
            test_node("foo", K::Group, S::Unknown),
            test_node("foo::a", K::Test, S::Pass),
            test_node("foobar", K::Group, S::Unknown),
            test_node("foobar::b", K::Test, S::Fail),
            test_node("foobar::c", K::Test, S::Fail),
            test_node("zeta", K::Group, S::Unknown),
            test_node("zeta::d", K::Test, S::Pass),
            test_node("zeta::e", K::Test, S::Pass),
        ];
        ui.tests.cursor = 0;
        let rendered = render_tests_full(&ui, 120);
        assert!(rendered.contains("✓ 1"), "{rendered}");
        assert!(rendered.contains("✗ 0"), "{rendered}");

        ui.tests.cursor = 2;
        let rendered = render_tests_full(&ui, 120);
        assert!(rendered.contains("✓ 0"), "{rendered}");
        assert!(rendered.contains("✗ 2"), "{rendered}");
    }

    #[test]
    fn tests_full_label_clip_measures_the_glyph_in_cells() {
        use crate::testkit::model::{TestNodeKind as K, TestState as S};
        let mut ui = PanelUi {
            open: Section::Tests,
            width: PanelWidth::Full,
            ..PanelUi::default()
        };
        // cols 48 ⇒ list column 24; depth-1 indent 2 + `✓` 1 cell + space 1
        // leaves exactly 20 cells for the label.
        let label = "abcdefghijklmnopqrst";
        assert_eq!(label.len(), 20);
        ui.tests.nodes = vec![
            test_node("g", K::Group, S::Unknown),
            test_node(label, K::Test, S::Pass),
        ];
        let rendered = render_tests_full(&ui, 48);
        assert!(rendered.contains(label), "{rendered}");
    }

    fn files_model(load: crate::panel::gitui::DocLoad) -> FrameModel {
        let mut model = FrameModel::default();
        model.panel.files_load = load;
        model.panel.changes = vec![crate::panel::ChangeRow {
            status: "M".into(),
            dir: "src/".into(),
            name: "a.rs".into(),
            path: "src/a.rs".into(),
            ..Default::default()
        }];
        model
    }

    #[test]
    fn failed_file_list_shows_note_and_keeps_fallback_rows() {
        let ui = PanelUi {
            open: Section::Files,
            ..PanelUi::default()
        };
        let ready = files_model(crate::panel::gitui::DocLoad::Ready);
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &ready,
            ui: &ui,
            cols: 100,
            rows: 30,
        };
        let ready_len = files_len(&ctx);
        assert!(!text(&files(&ctx)).contains("file list unavailable"));

        let failed = files_model(crate::panel::gitui::DocLoad::Failed(
            "git ls-files exited 128".into(),
        ));
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &failed,
            ui: &ui,
            cols: 100,
            rows: 30,
        };
        let rows = files(&ctx);
        let rendered = text(&rows);
        assert!(
            rendered
                .contains("file list unavailable: git ls-files exited 128; showing changed files"),
            "{rendered}"
        );
        assert!(rendered.contains("a.rs"));
        assert!(rows[0].hit.is_none(), "note row has no hit");
        assert_eq!(files_len(&ctx), ready_len);
    }

    #[test]
    fn deeply_nested_file_keeps_its_label_visible_in_files_render() {
        let mut model = files_model(crate::panel::gitui::DocLoad::Ready);
        model.panel.file_tree = vec![crate::panel::FileEntry {
            path: format!("{}/leaf.rs", vec!["d"; 256].join("/")),
            name: "leaf.rs".into(),
            depth: u8::MAX,
            is_dir: false,
        }];
        let ui = PanelUi {
            open: Section::Files,
            ..PanelUi::default()
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 80,
            rows: 20,
        };

        let rendered = text(&files(&ctx));
        assert!(
            rendered.contains("leaf.rs"),
            "deep file label was clipped: {rendered}"
        );
    }

    #[test]
    fn failed_file_list_without_changes_still_shows_note() {
        let mut model = files_model(crate::panel::gitui::DocLoad::Failed("boom".into()));
        model.panel.changes.clear();
        let ui = PanelUi::default();
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 100,
            rows: 30,
        };
        assert!(text(&files(&ctx)).contains("file list unavailable: boom"));
        assert_eq!(files_len(&ctx), 0);
    }
}
