//! Symbols section — a document-symbol outline for the selected file.
//!
//! Populated from the language server when one is available, falling back to the
//! tree-sitter entity parser otherwise (see `run.rs`'s outline fetch). Selecting
//! a row navigates to the symbol's definition via the `open-file:` primitive.
//!
//! Widths:
//!   Normal (39): kind glyph + name (indented by nesting depth)
//!   Half   (75): + file:line on the right
//!   Full  (150): breadcrumb header + the same list

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use thegn_core::pipeline_report::{display_cell, display_clip};
use thegn_svc::lsp::CancelToken;

use crate::seg::{Line, seg};

use super::{PanelHit, PanelRow, Section, SectionCtx, d, g2, g3, hint_row, rule, t};

pub fn content(ctx: &SectionCtx) -> Vec<PanelRow> {
    let data = &ctx.model.panel;
    if ctx.ui.symbols_show_map {
        return map_view(ctx);
    }
    if picker_open(ctx.ui, data) {
        return picker_view(ctx);
    }
    if ctx.ui.symbols_show_refs && data.symbols.is_empty() && !data.symbols_note.is_empty() {
        return vec![
            PanelRow::plain(Line::segs(vec![seg(
                g2(),
                display_cell(&data.symbols_note),
            )])),
            hint_row(&[("o", "outline"), ("f", "pick file"), ("j/k", "select")]),
        ];
    }
    if data.symbols.is_empty() {
        return empty_view(ctx);
    }
    if ctx.full() {
        full_view(ctx)
    } else {
        list_view(ctx, ctx.deep())
    }
}

pub(crate) fn map_rows(
    map: &thegn_core::repo_map::RepoMap,
    budget: usize,
    file: Option<&str>,
) -> Vec<thegn_core::repo_map::MapRow> {
    file.map_or_else(|| map.rows(budget), |file| map.for_file(file).rows(budget))
}

pub(crate) fn selected_map_row(
    map: &thegn_core::repo_map::RepoMap,
    budget: usize,
    file: Option<&str>,
    cursor: usize,
) -> Option<thegn_core::repo_map::MapRow> {
    map_rows(map, budget, file).into_iter().nth(cursor)
}

pub(crate) fn map_json(
    worktree: &str,
    has_indexable_files: bool,
    map: &thegn_core::repo_map::RepoMap,
    budget: usize,
    file: Option<&str>,
) -> serde_json::Value {
    let scoped = file.map(|file| map.for_file(file));
    let selected = scoped.as_ref().unwrap_or(map);
    let rows = selected.rows(budget);
    serde_json::json!({
        "worktree": worktree,
        "has_indexable_files": has_indexable_files,
        "partial": selected.partial(),
        "total": selected.total(),
        "shown": rows.len(),
        "rows": rows,
    })
}

fn map_view(ctx: &SectionCtx) -> Vec<PanelRow> {
    let data = &ctx.model.panel;
    let mut rows = vec![PanelRow::plain(Line::segs(vec![seg(d(), "REPO MAP")]))];
    if !data.repo_map_worktree.is_empty() {
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            g3(),
            display_cell(&data.repo_map_worktree),
        )])));
    }
    let Some(map) = data.repo_map.as_ref() else {
        let note = if data.symbols_note.is_empty() {
            "loading worktree map…".to_string()
        } else {
            display_cell(&data.symbols_note)
        };
        rows.push(PanelRow::plain(Line::segs(vec![seg(g2(), note)])));
        rows.push(hint_row(&[("Esc", "outline")]));
        return rows;
    };
    let scope = ctx.ui.symbols_map_file.as_deref();
    let scoped_map = scope.map(|file| map.for_file(file));
    let shown_map = scoped_map.as_ref().unwrap_or(map);
    let budget = data.repo_map_budget.max(1);
    rows.push(PanelRow::plain(Line::segs(vec![seg(
        g3(),
        format!(
            "{} lines · {} entities{}{}",
            budget,
            shown_map.total(),
            if shown_map.partial() {
                " · partial index"
            } else {
                ""
            },
            scope
                .map(|file| format!(" · {}", display_cell(file)))
                .unwrap_or_default()
        ),
    )])));
    if !data.repo_map_has_indexable_files {
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            g2(),
            "no indexable files",
        )])));
    } else {
        let shown = map_rows(map, budget, scope);
        if shown.is_empty() {
            rows.push(PanelRow::plain(Line::segs(vec![seg(
                g2(),
                if scope.is_some() {
                    "no entities in this file"
                } else {
                    "no named entities indexed"
                },
            )])));
        }
        for (index, entity) in shown.iter().enumerate() {
            let selected = index == ctx.ui.symbols_cursor;
            let line = Line::segs(vec![
                seg(
                    g3(),
                    format!("{}:{} ", display_cell(&entity.file), entity.line),
                ),
                seg(
                    if selected { t() } else { d() },
                    display_cell(&format!("{} {}", entity.kind, entity.name)),
                ),
            ]);
            let row = PanelRow::plain(line).with_hit(PanelHit::Row(Section::Symbols, index));
            rows.push(if selected {
                row.with_bg(crate::seg::Tok::SelAccent)
            } else {
                row
            });
        }
    }
    rows.push(hint_row(&[
        ("f", "scope file"),
        ("o", "all files"),
        ("y", "copy JSON"),
        ("Esc", "outline"),
        ("j/k", "select"),
    ]));
    rows
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct OutlineKey {
    pub root: PathBuf,
    pub file: String,
    pub stamp: Option<(String, u32, u32)>,
}

pub(crate) fn outline_key(
    root: PathBuf,
    file: &str,
    changes: &[super::super::ChangeRow],
) -> OutlineKey {
    let stamp = changes
        .iter()
        .find(|change| change.path == file)
        .map(|change| (change.status.clone(), change.added, change.deleted));
    OutlineKey {
        root,
        file: file.to_string(),
        stamp,
    }
}

pub(crate) fn symbols_target(pick: Option<&str>, editor: Option<&str>) -> Option<String> {
    pick.or(editor).map(str::to_string)
}

pub(crate) struct OutlineDemand<'a> {
    pub visible: bool,
    pub show_refs: bool,
    pub target: Option<&'a OutlineKey>,
    pub cached: Option<&'a OutlineKey>,
    pub inflight: Option<&'a OutlineKey>,
    pub busy: bool,
}

pub(crate) fn outline_fetch_needed(demand: &OutlineDemand<'_>) -> bool {
    if demand.visible
        && !demand.show_refs
        && let Some(target) = demand.target
    {
        demand.cached != Some(target) && (demand.inflight != Some(target) || !demand.busy)
    } else {
        false
    }
}

pub(crate) fn accept_outline(current_root: &std::path::Path, key: &OutlineKey) -> bool {
    key.root == current_root
}

pub(crate) fn accept_refs(current_root: &std::path::Path, root: &std::path::Path) -> bool {
    root == current_root
}

pub(crate) fn leave_refs(ui: &mut super::super::PanelUi) -> bool {
    if !ui.symbols_show_refs {
        return false;
    }
    ui.symbols_show_refs = false;
    ui.symbols_cursor = 0;
    ui.cursor = 0;
    true
}

pub(crate) struct LspFetchSlot {
    cancel: crate::search_everywhere::CancelOnDrop,
    busy: Arc<AtomicBool>,
}

impl Default for LspFetchSlot {
    fn default() -> Self {
        Self {
            cancel: crate::search_everywhere::CancelOnDrop(CancelToken::new()),
            busy: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl LspFetchSlot {
    pub(crate) fn begin(&mut self) -> (CancelToken, Arc<AtomicBool>) {
        let token = self.cancel.replace();
        self.busy = Arc::new(AtomicBool::new(true));
        (token, self.busy.clone())
    }

    pub(crate) fn busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }

    pub(crate) fn reset(&mut self) {
        self.cancel.replace();
        self.busy = Arc::new(AtomicBool::new(false));
    }
}

pub(crate) fn lsp_busy_note(what: &str) -> String {
    format!("{what}: language server busy (too many queued requests for this worktree); try again")
}

pub(crate) fn picker_open(ui: &super::super::PanelUi, panel: &super::super::PanelData) -> bool {
    ui.symbols_picker || panel.symbols_file.is_empty()
}

pub(crate) fn refs_note(
    label: &str,
    file: &str,
    server: bool,
    n: usize,
    overloaded: bool,
) -> String {
    if overloaded {
        lsp_busy_note("References")
    } else if n > 0 {
        format!("{n} references to {label}")
    } else if server {
        format!("no references to {label}")
    } else {
        let ext = std::path::Path::new(file)
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .map(|ext| format!(".{ext}"))
            .unwrap_or_else(|| "this file".to_string());
        format!("no references (no language server for {ext})")
    }
}

pub(crate) fn sync_refs_note(panel: &mut super::super::PanelData, note: &str) -> bool {
    if panel.symbols_note == note {
        return false;
    }
    panel.symbols_note = note.to_string();
    true
}

pub(crate) fn cached_outline_matches_target(
    cached: Option<&OutlineKey>,
    target: Option<&OutlineKey>,
) -> bool {
    cached.is_some_and(|cached| {
        target.is_some_and(|target| cached.root == target.root && cached.file == target.file)
    })
}

fn picker_view(ctx: &SectionCtx) -> Vec<PanelRow> {
    let changes = &ctx.model.panel.changes;
    let mut rows = if changes.is_empty() {
        vec![PanelRow::plain(Line::segs(vec![seg(
            g2(),
            "no changed files — open a file in an editor",
        )]))]
    } else {
        changes
            .iter()
            .enumerate()
            .map(|(index, change)| {
                PanelRow::plain(Line::segs(vec![seg(g2(), display_cell(&change.path))]))
                    .with_hit(PanelHit::Row(Section::Symbols, index))
            })
            .collect()
    };
    rows.push(hint_row(&[
        ("↵", "pick file"),
        ("f", "pick file"),
        ("j/k", "select"),
    ]));
    rows
}

fn empty_view(ctx: &SectionCtx) -> Vec<PanelRow> {
    let file = &ctx.model.panel.symbols_file;
    let msg = if file.is_empty() {
        "select a file to outline"
    } else {
        "no symbols in this file"
    };
    let mut rows = vec![PanelRow::plain(Line::segs(vec![seg(g2(), msg)]))];
    if ctx.full() && !file.is_empty() {
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            g3(),
            display_cell(file),
        )])));
    }
    rows.push(hint_row(&[
        ("↵", "go to def"),
        ("r", "refs"),
        ("o", "outline"),
        ("f", "pick file"),
        ("j/k", "select"),
    ]));
    rows
}

fn list_view(ctx: &SectionCtx, half: bool) -> Vec<PanelRow> {
    let data = &ctx.model.panel;
    let cursor = ctx.ui.symbols_cursor;
    let mut rows = Vec::new();

    for (i, s) in data.symbols.iter().enumerate() {
        let selected = i == cursor;
        let indent = "  ".repeat(s.depth as usize);
        let name_col = if selected { t() } else { d() };
        let location = format!(
            "{}:{}",
            s.file.rsplit('/').next().unwrap_or(&s.file),
            s.line
        );

        let left = vec![
            seg(g3(), indent.clone()),
            seg(g2(), format!("{} ", display_cell(&s.kind))),
            seg(
                name_col,
                display_clip(&s.name, ctx.cols.saturating_sub(indent.len() + 12)),
            ),
        ];
        let line = if half {
            Line::split(left, vec![seg(g2(), display_cell(&location))])
        } else {
            Line::segs(left)
        };

        let row = PanelRow::plain(line).with_hit(PanelHit::Row(Section::Symbols, i));
        let row = if selected {
            row.with_bg(crate::seg::Tok::SelAccent)
        } else {
            row
        };
        rows.push(row);
    }

    rows.push(hint_row(&[
        ("↵", "go to def"),
        ("r", "refs"),
        ("o", "outline"),
        ("f", "pick file"),
        ("j/k", "select"),
    ]));
    rows
}

fn full_view(ctx: &SectionCtx) -> Vec<PanelRow> {
    let file = &ctx.model.panel.symbols_file;
    let mut rows = vec![
        PanelRow::plain(Line::segs(vec![seg(d(), "OUTLINE")])),
        PanelRow::plain(Line::segs(vec![seg(g3(), display_cell(file))])),
        rule(),
    ];
    rows.extend(list_view(ctx, true));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chrome::FrameModel;
    use crate::panel::{PanelUi, SymbolRow};

    fn assert_safe_rows(rows: &[PanelRow], cols: usize) {
        fn check(segs: &[crate::seg::Seg], cols: usize) {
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
                        unicode_width::UnicodeWidthStr::width(segment.text.as_str()) <= cols,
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

    fn change(path: &str, added: u32, deleted: u32) -> super::super::super::ChangeRow {
        super::super::super::ChangeRow {
            status: "M".into(),
            stage: super::super::super::Stage::Unstaged,
            dir: String::new(),
            name: path.into(),
            path: path.into(),
            added,
            deleted,
            count: thegn_svc::git::DiffCount::Exact(added + deleted),
            submodule: None,
            incoming: false,
        }
    }

    fn make_ctx_with_cols<'a>(
        model: &'a FrameModel,
        ui: &'a PanelUi,
        cols: usize,
    ) -> SectionCtx<'a> {
        SectionCtx {
            model,
            ui,
            cols,
            rows: 20,
        }
    }

    fn make_ctx<'a>(model: &'a FrameModel, ui: &'a PanelUi) -> SectionCtx<'a> {
        make_ctx_with_cols(model, ui, 40)
    }

    fn sym(kind: &str, name: &str, line: u64, depth: u16) -> SymbolRow {
        SymbolRow {
            kind: kind.into(),
            name: name.into(),
            file: "src/a.rs".into(),
            line,
            col: 0,
            depth,
        }
    }

    #[test]
    fn repo_map_scope_and_json_use_the_typed_ranked_map() {
        let map = thegn_core::repo_map::RepoMap::new(
            vec![
                thegn_core::repo_map::MapEntity {
                    kind: thegn_core::semantic::EntityKind::Function,
                    name: "alpha".into(),
                    file: "src/a.rs".into(),
                    line: 3,
                    degree: 4,
                },
                thegn_core::repo_map::MapEntity {
                    kind: thegn_core::semantic::EntityKind::Struct,
                    name: "Beta".into(),
                    file: "src/b.rs".into(),
                    line: 8,
                    degree: 0,
                },
            ],
            true,
        );
        assert_eq!(map_rows(&map, 20, None).len(), 2);
        let scoped = map_rows(&map, 20, Some("src/b.rs"));
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].name, "Beta");
        assert_eq!(
            selected_map_row(&map, 20, Some("src/b.rs"), 0)
                .expect("selected scoped map row")
                .name,
            "Beta"
        );
        assert!(selected_map_row(&map, 20, Some("src/b.rs"), 1).is_none());

        let json = map_json("/repo/wt", true, &map, 20, Some("src/b.rs"));
        assert_eq!(json["worktree"], "/repo/wt");
        assert_eq!(json["partial"], true);
        assert_eq!(json["total"], 1);
        assert_eq!(json["shown"], 1);
        assert_eq!(json["rows"][0]["file"], "src/b.rs");

        let mut model = FrameModel::default();
        model.panel.repo_map = Some(std::sync::Arc::new(map));
        model.panel.repo_map_has_indexable_files = true;
        model.panel.repo_map_worktree = "/repo/wt".into();
        model.panel.repo_map_budget = 20;
        let ui = PanelUi {
            symbols_show_map: true,
            symbols_map_file: Some("src/b.rs".into()),
            ..Default::default()
        };
        let view = content(&make_ctx(&model, &ui));
        assert_eq!(
            view.iter()
                .filter(|row| matches!(row.hit, Some(PanelHit::Row(Section::Symbols, _))))
                .count(),
            1,
            "scoped Symbols map renders the selected file's one typed row"
        );
    }

    #[test]
    fn repo_map_loading_view_does_not_advertise_copy_before_data_arrives() {
        let ui = PanelUi {
            symbols_show_map: true,
            ..Default::default()
        };
        let rows = content(&make_ctx(&FrameModel::default(), &ui));
        let hint = rows.last().expect("map hints");
        let Line::Segs(segs) = &hint.line else {
            panic!("map hint row should contain segments");
        };
        let hint_text = segs.iter().map(|seg| seg.text.as_str()).collect::<String>();
        assert!(hint_text.contains("outline"));
        assert!(!hint_text.contains("copy JSON"));
    }

    #[test]
    fn repo_map_loading_note_is_sanitized_for_display() {
        let model = FrameModel {
            panel: crate::panel::PanelData {
                symbols_note: "loading\nforged".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let ui = PanelUi {
            symbols_show_map: true,
            ..Default::default()
        };
        let rows = content(&make_ctx(&model, &ui));
        let text = rows
            .iter()
            .filter_map(|row| match &row.line {
                Line::Segs(segs) => Some(
                    segs.iter()
                        .map(|part| part.text.as_str())
                        .collect::<String>(),
                ),
                _ => None,
            })
            .collect::<String>();
        assert!(text.contains("loading��forged"), "{text}");
    }

    #[test]
    fn empty_outline_prompts_for_a_file() {
        let model = FrameModel::default();
        let ui = PanelUi::default();
        let rows = content(&make_ctx(&model, &ui));
        // Prompt row + hint row, and no row hits into the Symbols section.
        assert!(rows.iter().all(|r| r.hit.is_none()));
        assert!(rows.len() >= 2);
    }

    #[test]
    fn renders_symbol_rows_with_hits() {
        let mut model = FrameModel::default();
        model.panel.symbols = vec![sym("struct", "Foo", 1, 0), sym("fn", "bar", 3, 1)];
        model.panel.symbols_file = "src/a.rs".into();
        let ui = PanelUi::default();
        let rows = content(&make_ctx(&model, &ui));
        // 2 symbol rows (each a hit) + the hint row.
        let hits = rows
            .iter()
            .filter(|r| matches!(r.hit, Some(PanelHit::Row(Section::Symbols, _))))
            .count();
        assert_eq!(hits, 2);
    }

    #[test]
    fn selected_row_has_sel_accent_bg() {
        let mut model = FrameModel::default();
        model.panel.symbols = vec![sym("fn", "a", 1, 0), sym("fn", "b", 2, 0)];
        model.panel.symbols_file = "src/a.rs".into();
        let ui = PanelUi {
            symbols_cursor: 1,
            ..Default::default()
        };
        let rows = content(&make_ctx(&model, &ui));
        assert_eq!(rows[1].bg, Some(crate::seg::Tok::SelAccent));
    }

    #[test]
    fn same_rel_path_in_another_worktree_refetches() {
        let changes = [change("src/a.rs", 1, 0)];
        let cached = outline_key(PathBuf::from("/a"), "src/a.rs", &changes);
        let target = outline_key(PathBuf::from("/b"), "src/a.rs", &changes);
        assert!(outline_fetch_needed(&OutlineDemand {
            visible: true,
            show_refs: false,
            target: Some(&target),
            cached: Some(&cached),
            inflight: None,
            busy: false,
        }));
    }

    #[test]
    fn stale_root_result_is_dropped() {
        let key = outline_key(PathBuf::from("/old"), "src/a.rs", &[]);
        assert!(!accept_outline(PathBuf::from("/new").as_path(), &key));
    }

    #[test]
    fn edit_counts_change_refetches() {
        let old = outline_key(
            PathBuf::from("/repo"),
            "src/a.rs",
            &[change("src/a.rs", 1, 0)],
        );
        let edited = outline_key(
            PathBuf::from("/repo"),
            "src/a.rs",
            &[change("src/a.rs", 2, 0)],
        );
        assert!(outline_fetch_needed(&OutlineDemand {
            visible: true,
            show_refs: false,
            target: Some(&edited),
            cached: Some(&old),
            inflight: None,
            busy: false,
        }));
    }

    #[test]
    fn cached_outline_stays_visible_for_same_root_and_file_during_refetch() {
        let cached = outline_key(
            PathBuf::from("/repo"),
            "src/a.rs",
            &[change("src/a.rs", 1, 0)],
        );
        let target = outline_key(
            PathBuf::from("/repo"),
            "src/a.rs",
            &[change("src/a.rs", 2, 0)],
        );
        assert!(cached_outline_matches_target(Some(&cached), Some(&target)));
    }

    #[test]
    fn no_outline_fetch_while_panel_hidden() {
        let key = outline_key(PathBuf::from("/repo"), "src/a.rs", &[]);
        assert!(!outline_fetch_needed(&OutlineDemand {
            visible: false,
            show_refs: false,
            target: Some(&key),
            cached: None,
            inflight: None,
            busy: false,
        }));
    }

    #[test]
    fn esc_in_refs_returns_to_outline() {
        let mut ui = PanelUi {
            symbols_show_refs: true,
            symbols_cursor: 4,
            cursor: 4,
            ..Default::default()
        };
        assert!(leave_refs(&mut ui));
        assert!(!ui.symbols_show_refs);
        assert_eq!(ui.symbols_cursor, 0);
        assert_eq!(ui.cursor, 0);
        assert!(!leave_refs(&mut ui));
    }

    #[test]
    fn empty_refs_without_server_names_the_extension() {
        let note = refs_note("Widget", "src/widget.rs", false, 0, false);
        assert!(note.contains("no language server for .rs"));
        assert!(!note.contains("no symbols in this file"));
        let model = FrameModel {
            panel: crate::panel::PanelData {
                symbols_note: note,
                symbols_file: "refs: Widget".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let ui = PanelUi {
            symbols_show_refs: true,
            ..Default::default()
        };
        assert!(
            format!("{:?}", content(&make_ctx(&model, &ui))).contains("no language server for .rs")
        );
    }

    #[test]
    fn refs_note_reports_a_busy_server_not_a_missing_one() {
        let note = refs_note("f", "a.rs", false, 0, true);
        assert!(note.contains("busy"));
        assert!(!note.contains("no language server"));
    }

    #[test]
    fn outline_slot_begin_cancels_previous_and_isolates_busy() {
        struct Guard(Arc<AtomicBool>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }

        let mut slot = LspFetchSlot::default();
        let (first, first_busy) = slot.begin();
        let first_guard = Guard(first_busy);
        let (second, _) = slot.begin();
        assert!(first.is_cancelled());
        drop(first_guard);
        assert!(slot.busy());
        assert!(!second.is_cancelled());
    }

    #[test]
    fn outline_slot_reset_cancels_and_clears_busy() {
        let mut slot = LspFetchSlot::default();
        let (cancel, _) = slot.begin();
        slot.reset();
        assert!(cancel.is_cancelled());
        assert!(!slot.busy());
    }

    #[test]
    fn refs_note_can_be_mirrored_after_model_replacement() {
        let mut panel = crate::panel::PanelData::default();
        assert!(sync_refs_note(
            &mut panel,
            "no references (no language server for .rs)"
        ));
        assert_eq!(
            panel.symbols_note,
            "no references (no language server for .rs)"
        );
        assert!(!sync_refs_note(
            &mut panel,
            "no references (no language server for .rs)"
        ));
    }

    #[test]
    fn no_target_shows_changed_file_picker() {
        let mut model = FrameModel::default();
        model.panel.changes = vec![change("src/a.rs", 1, 0), change("src/b.rs", 0, 1)];
        let rows = content(&make_ctx(&model, &PanelUi::default()));
        let hits = rows
            .iter()
            .filter(|row| matches!(row.hit, Some(PanelHit::Row(Section::Symbols, _))))
            .count();
        assert_eq!(hits, 2);
    }

    #[test]
    fn pick_beats_editor_file() {
        assert_eq!(
            symbols_target(Some("src/picked.rs"), Some("src/editor.rs")),
            Some("src/picked.rs".into())
        );
    }

    #[test]
    fn hostile_symbol_fields_render_without_terminal_controls() {
        let mut model = FrameModel::default();
        model.panel.symbols = vec![sym(
            "fn\u{202e}",
            "\u{1b}]0;pwn\u{7}日本語".repeat(12).as_str(),
            1,
            0,
        )];
        model.panel.symbols_file = "src/\u{202e}a.rs".into();
        for (width, cols) in [
            (crate::layout::PanelWidth::Normal, 39),
            (crate::layout::PanelWidth::Half, 75),
            (crate::layout::PanelWidth::Full, 150),
        ] {
            let ui = PanelUi {
                width,
                symbols_cursor: 0,
                ..Default::default()
            };
            let rows = content(&make_ctx_with_cols(&model, &ui, cols));
            assert_safe_rows(&rows, cols);
            let text = format!("{rows:?}");
            assert!(
                text.contains("�"),
                "hostile symbol fields were not rendered: {text}"
            );
            assert!(text.contains("pwn"), "symbol name was not rendered: {text}");
        }
    }
}
