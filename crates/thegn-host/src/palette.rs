//! The Cmd-K command palette, rebuilt as a native in-process overlay. Main
//! palette search uses core label and hidden-alias ranking; dedicated pickers
//! keep fuzzy ranking. The overlay draws into the back-buffer `Surface`. Action
//! dispatch calls host methods directly — no subprocess hop, no plugin round-trip.
//!
//! This is the native view + matcher the host drives, populated from host state.

use std::collections::HashSet;
use termwiz::surface::Surface;

use crate::chrome::S;
use crate::compositor::Rect;
use crate::i18n_surface::PaletteText;
use crate::layer::{Anchor, LayerSpec, open_layer};
use crate::seg::{self, Line, Tok, seg, sp};
use thegn_core::store::WorkspaceStore;

/// A selectable palette row. `key` is the stable dispatch/frecency key; `label`
/// is what the user sees. Search ranks the label and also consults `search` as
/// hidden aliases that widen discoverability without cluttering the row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteItem {
    pub key: String,
    pub label: String,
    /// Hidden search aliases (see the struct doc).
    /// Empty for rows that have no synonyms beyond their label.
    pub search: String,
    /// Optional explicit source for rows outside the legacy key prefixes.
    pub source: Option<thegn_core::palette_search::Source>,
    /// Stable identity for rows whose dispatch keys can repeat.
    pub identity: Option<String>,
}

impl PaletteItem {
    pub fn new(key: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            search: String::new(),
            source: None,
            identity: None,
        }
    }

    /// Attach hidden search terms (folded into the fuzzy haystack, never shown).
    #[must_use]
    pub fn with_search(mut self, search: impl Into<String>) -> Self {
        self.search = search.into();
        self
    }

    /// Assign an explicit universal-search source to this row.
    #[must_use]
    pub fn with_source(mut self, source: thegn_core::palette_search::Source) -> Self {
        self.source = Some(source);
        self
    }

    /// Assign a stable selection identity independent of the visible label.
    #[must_use]
    pub fn with_identity(mut self, identity: impl Into<String>) -> Self {
        self.identity = Some(identity.into());
        self
    }

    fn haystack(&self) -> String {
        if self.search.is_empty() {
            self.label.clone()
        } else {
            format!("{} {}", self.label, self.search)
        }
    }
}

/// Order palette items by frecency for the empty-query view: items seen in
/// `usage` (`(key, count, last_used)`) float to the top by their frecency
/// score (`thegn_core::frecency` — frequency × recency decay, so a place
/// used often *and* recently outranks a stale heavy-hitter); unseen items keep
/// their original relative order below. Pure → unit-tested.
pub fn order_by_frecency(
    items: Vec<PaletteItem>,
    usage: &[(String, i64, i64)],
) -> Vec<PaletteItem> {
    order_by_frecency_at(items, usage, thegn_core::util::now())
}

/// [`order_by_frecency`] with an explicit `now` (epoch seconds) for testing.
fn order_by_frecency_at(
    items: Vec<PaletteItem>,
    usage: &[(String, i64, i64)],
    now: i64,
) -> Vec<PaletteItem> {
    use std::cmp::Ordering;
    use std::collections::HashMap;
    let rank: HashMap<&str, f64> = usage
        .iter()
        .map(|(k, c, l)| (k.as_str(), thegn_core::frecency::score(*c, *l, now)))
        .collect();
    let mut idx: Vec<usize> = (0..items.len()).collect();
    idx.sort_by(|&a, &b| {
        match (
            rank.get(items[a].key.as_str()),
            rank.get(items[b].key.as_str()),
        ) {
            (Some(x), Some(y)) => y.partial_cmp(x).unwrap_or(Ordering::Equal),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => a.cmp(&b), // stable: original order
        }
    });
    idx.into_iter().map(|i| items[i].clone()).collect()
}

/// Maximum visible rows in the palette list at one time.
const MAX_ITEMS: usize = 10;

/// Rows the live palette layer (`PaletteSession::render`) draws at once. The
/// keyboard scroll window must match it, or the selection walks off-screen.
pub(crate) const LIVE_VISIBLE_ROWS: usize = 8;

/// Recently opened files surfaced as Files rows in the main palette.
const MAX_RECENT_FILES: usize = 10;

#[derive(Debug)]
struct PaletteLabels {
    title: String,
    badge: String,
    filter_placeholder: String,
    move_hint: String,
    run_hint: String,
    dismiss_hint: String,
    match_count: String,
}

impl PaletteLabels {
    fn localized(total: usize, scroll_offset: usize) -> Self {
        let match_count = if total > MAX_ITEMS {
            let end = (scroll_offset + MAX_ITEMS).min(total);
            // Numeric range data deliberately stays locale-neutral.
            format!("{}-{end}/{total}", scroll_offset + 1)
        } else {
            crate::i18n_surface::palette_matches(total)
        };
        Self {
            title: crate::i18n_surface::palette(PaletteText::Title),
            badge: crate::i18n_surface::palette(PaletteText::Badge),
            filter_placeholder: crate::i18n_surface::palette(PaletteText::FilterPlaceholder),
            move_hint: crate::i18n_surface::palette(PaletteText::Move),
            run_hint: crate::i18n_surface::palette(PaletteText::Run),
            dismiss_hint: crate::i18n_surface::palette(PaletteText::Dismiss),
            match_count,
        }
    }
}

pub struct Palette {
    items: Vec<PaletteItem>,
    query: String,
    selected: usize,
    /// Scroll offset: index of the first visible match row.
    scroll_offset: usize,
    /// Indices into `items`, best match first (or original order when empty).
    matches: Vec<usize>,
    rank_actions: bool,
    source_filter: Option<thegn_core::palette_search::Source>,
}

impl Palette {
    pub fn new(items: Vec<PaletteItem>) -> Self {
        Self::with_action_ranking(items, true)
    }

    pub(crate) fn new_picker(items: Vec<PaletteItem>) -> Self {
        Self::with_action_ranking(items, false)
    }

    fn with_action_ranking(items: Vec<PaletteItem>, rank_actions: bool) -> Self {
        let mut p = Self {
            items,
            query: String::new(),
            selected: 0,
            scroll_offset: 0,
            matches: Vec::new(),
            rank_actions,
            source_filter: None,
        };
        p.recompute();
        p
    }

    #[allow(dead_code)] // accessor used by tests; live loop reads via render/selected_item
    pub fn query(&self) -> &str {
        &self.query
    }

    /// All items in insertion (frecency) order — the candidate source for the
    /// palette's Worktrees mode, which filters this list by key prefix.
    pub fn items(&self) -> &[PaletteItem] {
        &self.items
    }

    /// Visible rows (resolved items), best match first.
    #[allow(dead_code)] // accessor used by tests
    pub fn matches(&self) -> Vec<&PaletteItem> {
        self.matches
            .iter()
            .filter_map(|&i| self.items.get(i))
            .collect()
    }

    pub fn selected_item(&self) -> Option<&PaletteItem> {
        self.matches
            .get(self.selected)
            .and_then(|&i| self.items.get(i))
    }

    /// The raw selected index (used to sync `PaletteSession.selected`).
    pub fn selected_idx(&self) -> usize {
        self.selected
    }

    /// The current scroll offset (used by `PaletteSession::render`).
    pub fn scroll_offset(&self) -> usize {
        self.scroll_offset
    }

    pub(crate) fn is_main(&self) -> bool {
        self.rank_actions
    }

    pub fn set_query(&mut self, q: impl Into<String>) {
        self.query = q.into();
        self.source_filter = None;
        self.selected = 0;
        self.scroll_offset = 0;
        self.recompute();
    }

    pub(crate) fn set_source_query(
        &mut self,
        source: thegn_core::palette_search::Source,
        q: impl Into<String>,
    ) {
        self.query = q.into();
        self.source_filter = Some(source);
        self.selected = 0;
        self.scroll_offset = 0;
        self.recompute();
    }

    /// Replace rows after an off-loop DB read without losing the active query
    /// or the selected row identity when that row still exists.
    pub(crate) fn replace_items(&mut self, items: Vec<PaletteItem>) {
        let selected_item = self.selected_item().cloned();
        let previous_row = self.selected.saturating_sub(self.scroll_offset);
        let query = self.query.clone();
        let source_filter = self.source_filter;
        self.items = items;
        self.query = query;
        self.source_filter = source_filter;
        self.recompute();
        if let Some(item) = selected_item {
            let exact = self.matches.iter().position(|candidate| {
                let candidate = &self.items[*candidate];
                // When both rows carry an identity it is authoritative: two
                // rows can share key and label (the same setting name in two
                // config sections) and only the identity tells them apart.
                candidate.key == item.key
                    && match (&candidate.identity, &item.identity) {
                        (Some(left), Some(right)) => left == right,
                        _ => candidate.label == item.label,
                    }
            });
            let same_key = self
                .matches
                .iter()
                .enumerate()
                .filter(|(_, candidate)| self.items[**candidate].key == item.key)
                .map(|(index, _)| index)
                .collect::<Vec<_>>();
            self.selected = exact
                .or_else(|| (same_key.len() == 1).then(|| same_key[0]))
                .unwrap_or(0);
        } else {
            self.selected = 0;
        }
        self.scroll_offset = self.selected.saturating_sub(previous_row);
    }

    #[allow(dead_code)] // used in tests
    pub fn push_char(&mut self, c: char) {
        self.query.push(c);
        self.selected = 0;
        self.scroll_offset = 0;
        self.recompute();
    }

    #[allow(dead_code)] // used in tests
    pub fn backspace(&mut self) {
        self.query.pop();
        self.selected = 0;
        self.scroll_offset = 0;
        self.recompute();
    }

    pub fn move_down(&mut self) {
        if !self.matches.is_empty() {
            self.selected = (self.selected + 1).min(self.matches.len() - 1);
            // Keep the cursor visible: scroll down when it passes the bottom.
            // Main and picker palettes share the live layer's row budget.
            self.clamp_scroll(LIVE_VISIBLE_ROWS);
        }
    }

    pub fn move_up(&mut self) {
        self.selected = self.selected.saturating_sub(1);
        // Keep the cursor visible: scroll up when it passes the top.
        self.clamp_scroll(LIVE_VISIBLE_ROWS);
    }

    /// Adjust scroll_offset so `selected` stays within [offset, offset+visible).
    fn clamp_scroll(&mut self, visible: usize) {
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + visible {
            self.scroll_offset = self.selected + 1 - visible;
        }
    }

    fn recompute(&mut self) {
        let query = thegn_core::palette_search::Query::literal(self.query.clone());
        self.matches = if self.rank_actions {
            use thegn_core::palette_search::{Budget, SearchProvider, SnapshotProvider, Source};
            let sources = [
                Source::Actions,
                Source::Worktrees,
                Source::Files,
                Source::TerminalOutput,
                Source::PullRequests,
                Source::Issues,
                Source::Settings,
                Source::Help,
            ];
            let provider_hits = sources.into_iter().flat_map(|source| {
                let hits = self
                    .items
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| palette_item_source(item) == source)
                    .map(|(index, item)| {
                        thegn_core::palette_search::Hit::new(
                            source,
                            index.to_string(),
                            item.label.clone(),
                        )
                        .with_detail(item.search.clone())
                    })
                    .collect();
                SnapshotProvider::new(source, hits).query(&query, Budget::new(usize::MAX))
            });
            let hits = if self.source_filter.is_some() {
                provider_hits
                    .filter(|hit| Some(hit.source) == self.source_filter)
                    .collect::<Vec<_>>()
            } else {
                thegn_core::palette_search::merge_hits(&query, provider_hits)
            };
            hits.into_iter()
                .filter_map(|hit| hit.key.parse::<usize>().ok())
                .collect()
        } else {
            let haystacks: Vec<String> = self.items.iter().map(PaletteItem::haystack).collect();
            let refs: Vec<&str> = haystacks.iter().map(String::as_str).collect();
            crate::fff_backend::fuzzy_rank(&self.query, &refs)
                .into_iter()
                .map(|(index, _)| index)
                .collect()
        };
        if self.selected >= self.matches.len() {
            self.selected = self.matches.len().saturating_sub(1);
        }
    }

    /// Draw the palette as the boxed "jump" layer (dim backdrop + shadow,
    /// upper-third anchor). The badge reads " menu " — the honest name for
    /// the Ctrl+Space binding (the mockup's ⌘K chip).
    #[allow(dead_code)] // used in tests
    pub fn render(&self, surface: &mut Surface, screen: Rect) {
        let labels = PaletteLabels::localized(self.matches.len(), self.scroll_offset);
        self.render_with_labels(surface, screen, &labels);
    }

    fn render_with_labels(&self, surface: &mut Surface, screen: Rect, labels: &PaletteLabels) {
        const COLS: usize = 66;
        let shown = self.matches.len().min(MAX_ITEMS);
        let spec = LayerSpec {
            title: labels.title.clone(),
            badge: Some(format!(" {} ", labels.badge)),
            cols: COLS,
            rows: shown + 4, // prompt + rule + items + rule + footer
            anchor: Anchor::TopThird,
            ..LayerSpec::default()
        };
        let Some(inner) = open_layer(surface, screen, &spec) else {
            return;
        };
        let panel = Tok::Slot(S::Panel);
        let rule = Line::Fill {
            ch: '╌',
            fg: Tok::Slot(S::Ghost3),
        };

        // Prompt row: accent chevron, live query (ghost placeholder when empty).
        let mut prompt = vec![seg(Tok::Slot(S::Accent), "❯ ").bold()];
        if self.query.is_empty() {
            prompt.push(seg(Tok::Slot(S::Ghost3), labels.filter_placeholder.clone()));
        } else {
            prompt.push(seg(Tok::Slot(S::Text), self.query.clone()));
        }
        seg::draw_line(
            surface,
            inner.x,
            inner.y,
            inner.cols,
            &Line::segs(prompt),
            panel,
        );
        if inner.rows < 2 {
            return;
        }
        seg::draw_line(surface, inner.x, inner.y + 1, inner.cols, &rule, panel);

        // Item rows: render the window [scroll_offset, scroll_offset+rows_avail).
        // The selected row carries the accent selection tint.
        let rows_avail = inner.rows.saturating_sub(4);
        let offset = self.scroll_offset;
        for row in 0..rows_avail {
            let match_idx = offset + row;
            let Some(&item_idx) = self.matches.get(match_idx) else {
                break;
            };
            let Some(item) = self.items.get(item_idx) else {
                continue;
            };
            let selected = match_idx == self.selected;
            let pad = if selected { Tok::SelAccent } else { panel };
            let name = if selected {
                seg(Tok::Slot(S::Text), item.label.clone()).bold()
            } else {
                seg(Tok::Slot(S::Dim), item.label.clone())
            };
            seg::draw_line(
                surface,
                inner.x,
                inner.y + 2 + row,
                inner.cols,
                &Line::segs(vec![sp(1), name]),
                pad,
            );
        }

        // Footer: navigation hints + the live match count + scroll indicator.
        if inner.rows >= 4 {
            let fy = inner.y + inner.rows - 2;
            seg::draw_line(surface, inner.x, fy, inner.cols, &rule, panel);
            let footer = Line::split(
                vec![
                    seg(Tok::Slot(S::Ghost2), "↑↓"),
                    seg(Tok::Slot(S::Ghost), format!(" {}   ", labels.move_hint)),
                    seg(Tok::Slot(S::Ghost2), "↵"),
                    seg(Tok::Slot(S::Ghost), format!(" {}   ", labels.run_hint)),
                    seg(Tok::Slot(S::Ghost2), "esc"),
                    seg(Tok::Slot(S::Ghost), format!(" {}", labels.dismiss_hint)),
                ],
                vec![seg(Tok::Slot(S::Ghost3), labels.match_count.clone())],
            );
            seg::draw_line(surface, inner.x, fy + 1, inner.cols, &footer, panel);
        }
    }
}

pub(crate) fn palette_item_source(item: &PaletteItem) -> thegn_core::palette_search::Source {
    use thegn_core::palette_search::Source;
    if let Some(source) = item.source {
        return source;
    }
    if item.key.starts_with("tab:")
        || item.key.starts_with("wt:")
        || item.key.starts_with("repo:")
        || item.key.starts_with("summon-pin-")
    {
        Source::Worktrees
    } else if item.key.starts_with("issue:") {
        Source::Issues
    } else if item.key.starts_with("open-file:") || item.key.starts_with("move-to-folder:") {
        Source::Files
    } else {
        Source::Actions
    }
}

/// Build the static command/action rows for Cmd-K from the native host action
/// registry. Labels include the effective chord so the palette doubles as
/// searchable keybind help; custom `[[actions]]` with `menu = true` join the
/// same list automatically.
pub(crate) fn build_command_palette_items(
    cfg: &thegn_core::config::Config,
) -> Vec<crate::palette::PaletteItem> {
    let mut items: Vec<crate::palette::PaletteItem> = crate::keymap::action_specs()
        .iter()
        // The fold-actor commands only make sense when the merge queue is on.
        .filter(|spec| {
            if matches!(
                spec.id,
                "integrate" | "open-merge-queue" | "merge-drain" | "sweep-merged"
            ) {
                // Global on purpose: palette entry registration is not
                // repo-scoped. See `Config::merge_queue`.
                cfg.merge_queue.enabled
            } else if matches!(
                spec.id,
                "open-pr-queue" | "pr-queue-add" | "pr-queue-refresh"
            ) {
                // Same reasoning for the PR queue, which is off by default.
                cfg.pr_queue.enabled
            } else {
                spec.palette
            }
        })
        .map(|spec| {
            let translated = crate::i18n_surface::action_label(spec.id, spec.label);
            let label = crate::keymap::chord_hint_for(cfg, spec.id)
                .map(|chord| format!("{translated}  ({chord})"))
                .unwrap_or(translated);
            // Fold the action's hidden keywords into the fuzzy haystack so
            // synonyms ("fullscreen", "maximize", …) surface it too.
            crate::palette::PaletteItem::new(spec.id, label).with_search(spec.keywords.join(" "))
        })
        .collect();

    for action in &cfg.actions {
        if !action.menu {
            continue;
        }
        let label = if action.key.trim().is_empty() {
            action.name.clone()
        } else {
            format!("{}  ({})", action.name, action.key.replace(' ', "-"))
        };
        // Custom actions carry no keyword list; fold their `hint` into the
        // haystack so a short synonym still helps them surface.
        let search = action.hint.clone().unwrap_or_default();
        items
            .push(crate::palette::PaletteItem::new(action.name.clone(), label).with_search(search));
    }

    // New-terminal wizard (name / connection / sandbox). The `new-terminal`
    // ActionSpec is `palette: false` (so the spec loop above doesn't list it),
    // letting us surface the wizard here with its `＋ …` styling and the resolved
    // chord hint. It still dispatches as a plain Action.
    {
        let translated = crate::i18n_surface::palette(PaletteText::NewTerminal);
        let label = crate::keymap::chord_hint_for(cfg, "new-terminal")
            .map(|c| format!("＋ {translated}  ({c})"))
            .unwrap_or_else(|| format!("＋ {translated}"));
        let search = crate::keymap::action_specs()
            .iter()
            .find(|s| s.id == "new-terminal")
            .map(|s| s.keywords.join(" "))
            .unwrap_or_default();
        items.push(crate::palette::PaletteItem::new("new-terminal", label).with_search(search));
    }
    // Every other row came from `ACTION_SPECS` above — including the
    // navigation/wizard verbs (`connect-root`, `clone-open`,
    // `new-environment`, `setup-wizard`), which are ordinary Actions with no
    // default chord. `every_palette_key_is_an_action` pins that no string-keyed
    // back door returns.

    items
}

/// Folder names declared by `file-worktree` custom actions in config order,
/// de-duplicated case-insensitively. Mirrors `HostKeymap::file_worktree_folders`
/// but reads raw config so call sites without the parsed keymap (the palette)
/// can derive the same list.
pub(crate) fn configured_file_worktree_folders(cfg: &thegn_core::config::Config) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for action in &cfg.actions {
        if action.action.as_deref() != Some("file-worktree") {
            continue;
        }
        let Some(folder) = action.params.get("folder").map(|f| f.trim()) else {
            continue;
        };
        if folder.is_empty() || out.iter().any(|f| f.eq_ignore_ascii_case(folder)) {
            continue;
        }
        out.push(folder.to_string());
    }
    out
}

/// Picker rows for "Move worktree to folder…": one row per existing folder in
/// the workspace (`move-to-folder:<name>`), then any `configured` folder (from
/// `file-worktree` custom actions) not already present, plus a trailing "new
/// folder" row (`move-to-folder:__new__`) that prompts for a name. Selecting a
/// configured-but-not-yet-existing folder creates it via `ensure_folder`.
pub(crate) fn build_move_to_folder_items(
    db: &thegn_core::db::Db,
    repo_path: &str,
    configured: &[String],
) -> Vec<crate::palette::PaletteItem> {
    use crate::palette::PaletteItem;
    let existing: Vec<String> = db
        .folders_for_workspace(repo_path)
        .unwrap_or_default()
        .into_iter()
        .map(|f| f.name)
        .collect();
    let mut items: Vec<PaletteItem> = existing
        .iter()
        .map(|name| PaletteItem::new(format!("move-to-folder:{name}"), name.clone()))
        .collect();
    for folder in configured {
        if existing.iter().any(|e| e.eq_ignore_ascii_case(folder)) {
            continue;
        }
        items.push(PaletteItem::new(
            format!("move-to-folder:{folder}"),
            folder.clone(),
        ));
    }
    items.push(PaletteItem::new(
        "move-to-folder:__new__",
        move_to_folder_new_label(),
    ));
    items
}

pub(crate) fn build_move_to_folder_seed(configured: &[String]) -> Vec<crate::palette::PaletteItem> {
    use crate::palette::PaletteItem;
    let mut items = configured
        .iter()
        .map(|folder| {
            PaletteItem::new(
                format!("move-to-folder:{folder}"),
                crate::i18n_surface::move_to_folder(folder),
            )
        })
        .collect::<Vec<_>>();
    items.push(PaletteItem::new(
        "move-to-folder:__new__",
        move_to_folder_new_label(),
    ));
    items
}

fn move_to_folder_new_label() -> String {
    format!(
        "＋ {}",
        crate::i18n_surface::palette(PaletteText::NewFolder)
    )
}

/// The display label for a workspace switch entry. Carries the Ctrl+1..9
/// quick-jump slot (1-based position in the visible sidebar `workspace_order`)
/// for slots 1..9, so the entry fuzzy-matches by number or name and the digit
/// matches the sidebar hint. Workspaces past slot 9, or not in `workspace_order`
/// (no DB row yet), get no number.
fn workspace_palette_label(name: &str, repo_path: &str, workspace_order: &[String]) -> String {
    match workspace_order
        .iter()
        .position(|p| p == repo_path)
        .filter(|i| *i < 9)
        .map(|i| i + 1)
    {
        Some(n) => format!("\u{2726} {n} \u{b7} {name}"),
        None => format!("\u{2726} {name}"),
    }
}

/// A workspace-only palette: one `repo:<path>` row per OTHER workspace, keyed
/// exactly like the switch rows in [`build_palette`] (so the existing `repo:`
/// dispatch arm performs the switch). Backs `Action::SwitchWorkspace` — the
/// dedicated Alt+o / "Switch workspace" entry point (audit run.rs:17226), which
/// was previously a dead no-op because it read `palette.selected_key()` at
/// dispatch time, when the palette had already been closed.
pub(crate) fn build_workspace_switch_palette(
    session: &crate::session::Session,
    db: &thegn_core::db::Db,
    workspace_order: &[String],
) -> Vec<crate::palette::PaletteItem> {
    use crate::palette::PaletteItem;
    let mut items = Vec::new();
    if let Ok(workspaces) = db.workspaces() {
        for w in workspaces {
            if w.repo_path != session.id {
                let label = workspace_palette_label(&w.name, &w.repo_path, workspace_order);
                items.push(PaletteItem::new(format!("repo:{}", w.repo_path), label));
            }
        }
    }
    let usage = crate::client_prefs::read(|prefs| prefs.palette.ranked());
    crate::palette::order_by_frecency(items, &usage)
}

fn issue_palette_label(issue: &thegn_core::issue::Issue, shared: &HashSet<&str>) -> String {
    let account_tag = if shared.contains(issue.id.as_str()) {
        format!(
            " ({})",
            issue
                .account
                .as_deref()
                .map(|account| thegn_core::pipeline_report::display_clip(account, 16))
                .unwrap_or_else(|| "?".to_string())
        )
    } else {
        String::new()
    };
    format!(
        "{} {}{account_tag} {}",
        issue.status.glyph(),
        issue.number,
        issue.title
    )
}

/// Build the palette's item list: the command actions + a nav row per open tab
/// (`tab:<name>`), ordered by frecency for the empty-query view (the host port
/// of the old engine's command + nav + frecency sources).
pub(crate) fn build_palette(
    session: &crate::session::Session,
    db: &thegn_core::db::Db,
    cfg: &thegn_core::config::Config,
    issues: &[thegn_core::issue::Issue],
    workspace_order: &[String],
) -> Vec<crate::palette::PaletteItem> {
    use crate::palette::PaletteItem;
    let mut items = build_command_palette_items(cfg);

    // Folders declared by `file-worktree` custom actions: searchable "file into"
    // destinations, so a configured folder is reachable from Cmd-K even before
    // it exists in the DB (the `move-to-folder:` dispatch arm creates it).
    for folder in configured_file_worktree_folders(cfg) {
        let key = format!("move-to-folder:{folder}");
        if items.iter().any(|i| i.key == key) {
            continue;
        }
        items.push(PaletteItem::new(
            key,
            crate::i18n_surface::move_to_folder(&folder),
        ));
    }

    // Configured pins (scope-filtered to the current workspace): summon by name.
    let ws = (!session.id.is_empty()).then_some(session.id.as_str());
    for (i, p) in crate::pins::PinSupervisor::resolve(cfg, ws)
        .into_iter()
        .enumerate()
    {
        items.push(PaletteItem::new(
            format!("summon-pin-{}", i + 1),
            format!("📌 {}", p.display_label()),
        ));
    }

    // Add the session's open worktrees (the palette jumps to a worktree; its
    // remembered active tab is restored).
    for g in &session.worktrees {
        items.push(PaletteItem::new(
            format!("tab:{}", g.name),
            format!("{} {}", crate::caps::active_glyphs().arrow_right, g.name),
        ));
    }

    // Add persisted worktrees from other workspaces so the palette can jump
    // directly to a worktree and persist that target workspace's active tab.
    if let Ok(worktrees) = db.worktrees() {
        for wt in worktrees {
            // Tab names are unique only within one workspace, so a same-named
            // worktree in another workspace is still a distinct jump target.
            if session.worktrees.iter().any(|g| {
                (!g.path.is_empty() && g.path == wt.worktree)
                    || (wt.repo_root == session.id && g.name == wt.tab_name)
            }) {
                continue;
            }
            let label = if wt.branch.trim().is_empty() {
                wt.tab_name.clone()
            } else {
                wt.branch.clone()
            };
            items.push(PaletteItem::new(
                format!("wt:{}\t{}", wt.repo_root, wt.tab_name),
                format!("⎇ {label}"),
            ));
        }
    }

    // Terminals: jump directly to an existing terminal session.
    if let Ok(terms) = db.terminals() {
        for t in terms {
            // An open terminal is already listed as a session group row with
            // the same `tab:` key; a second row would be a duplicate target.
            let key = format!("tab:{}", t.name);
            if items.iter().any(|item| item.key == key) {
                continue;
            }
            let label = if t.connection_string.starts_with("ssh") {
                format!("🌐 {}", t.name)
            } else if t.connection_string.starts_with("mosh") {
                format!("🚀 {}", t.name)
            } else {
                format!("💻 {}", t.name)
            };
            items.push(PaletteItem::new(key, label));
        }
    }

    // Add workspaces (repos) for switching. The label carries the Ctrl+1..9
    // quick-jump slot (from the visible sidebar order) for slots 1..9, so the
    // entry is fuzzy-matchable by number *or* name and the digit matches the
    // sidebar hint. The active workspace stays excluded, but its slot is still
    // reserved in `workspace_order` so the numbers line up.
    if let Ok(workspaces) = db.workspaces() {
        for w in workspaces {
            // Don't add the current workspace as a switch target
            if w.repo_path != session.id {
                let label = workspace_palette_label(&w.name, &w.repo_path, workspace_order);
                items.push(PaletteItem::new(format!("repo:{}", w.repo_path), label));
            }
        }
    }

    // Tracked issues: `issue:<id>` prefix, searchable by number + title.
    let shared = thegn_core::issue::ids_shared_across_accounts(
        issues
            .iter()
            .map(|issue| (issue.id.as_str(), issue.account.as_deref())),
    );
    for issue in issues {
        let label = issue_palette_label(issue, &shared);
        items.push(
            PaletteItem::new(format!("issue:{}", issue.id), label).with_identity(format!(
                "{}:{}",
                issue.id,
                issue.account.as_deref().unwrap_or_default()
            )),
        );
    }

    // Recent files surfaced in All mode via frecency. Keys: "open-file:{path}:1".
    // We surface up to 10 recently opened files so they appear immediately.
    let usage = crate::client_prefs::read(|prefs| prefs.palette.ranked());
    let now = thegn_core::util::now();
    let recent_files = thegn_core::frecency::rank(
        usage
            .iter()
            .filter(|(key, _, _)| key.starts_with("open-file:"))
            .map(|(key, count, last)| (key, *count, *last))
            .collect(),
        now,
    );
    // One file may have many persisted locations (content and symbol results
    // retain their line numbers). Count distinct usable paths toward the cap,
    // and keep that file's highest-ranked location as its dispatch target.
    let mut recent_paths = HashSet::new();
    for key in recent_files {
        let Some(payload) = key.strip_prefix("open-file:") else {
            continue;
        };
        // payload = "{rel_path}:{line_no}"
        let Some((rel_path, _line_no)) = payload.rsplit_once(':') else {
            continue;
        };
        if rel_path.is_empty() || !recent_paths.insert(rel_path.to_string()) {
            continue;
        }
        if !items.iter().any(|item| item.key == *key) {
            items.push(PaletteItem::new(key.clone(), format!("📄 {rel_path}")));
        }
        if recent_paths.len() >= MAX_RECENT_FILES {
            break;
        }
    }
    append_help_topics(&mut items, cfg);
    crate::palette::order_by_frecency(items, &usage)
}

/// Rows that can be shown on the loop while the persisted palette sources load.
///
/// `help` is the loop's shared help registry: its topics are reused rather
/// than rebuilt (a build parses every embedded page) unless it has not loaded.
pub(crate) fn build_palette_seed(
    session: &crate::session::Session,
    cfg: &thegn_core::config::Config,
    issues: &[thegn_core::issue::Issue],
    help: &std::sync::Arc<thegn_core::help::HelpRegistry>,
) -> Vec<crate::palette::PaletteItem> {
    use crate::palette::PaletteItem;
    let mut items = build_command_palette_items(cfg);
    for folder in configured_file_worktree_folders(cfg) {
        let key = format!("move-to-folder:{folder}");
        if !items.iter().any(|item| item.key == key) {
            items.push(PaletteItem::new(
                key,
                crate::i18n_surface::move_to_folder(&folder),
            ));
        }
    }
    let ws = (!session.id.is_empty()).then_some(session.id.as_str());
    for (i, pin) in crate::pins::PinSupervisor::resolve(cfg, ws)
        .into_iter()
        .enumerate()
    {
        items.push(PaletteItem::new(
            format!("summon-pin-{}", i + 1),
            format!("📌 {}", pin.display_label()),
        ));
    }
    for group in &session.worktrees {
        items.push(PaletteItem::new(
            format!("tab:{}", group.name),
            format!(
                "{} {}",
                crate::caps::active_glyphs().arrow_right,
                group.name
            ),
        ));
    }
    let shared = thegn_core::issue::ids_shared_across_accounts(
        issues
            .iter()
            .map(|issue| (issue.id.as_str(), issue.account.as_deref())),
    );
    for issue in issues {
        items.push(
            PaletteItem::new(
                format!("issue:{}", issue.id),
                issue_palette_label(issue, &shared),
            )
            .with_identity(format!(
                "{}:{}",
                issue.id,
                issue.account.as_deref().unwrap_or_default()
            )),
        );
    }
    append_help_topics_from(&mut items, &crate::help::loaded_or_build(help, cfg));
    items
}

fn append_help_topics(items: &mut Vec<PaletteItem>, cfg: &thegn_core::config::Config) {
    let (registry, _) = crate::help::pages::build_registry(cfg);
    append_help_topics_from(items, &registry);
}

fn append_help_topics_from(
    items: &mut Vec<PaletteItem>,
    registry: &thegn_core::help::HelpRegistry,
) {
    for page in registry.pages() {
        if page.meta.id == thegn_core::help::config_ref::PAGE_ID {
            let source = thegn_core::palette_search::Source::Settings;
            let key = format!("help:{}", thegn_core::help::config_ref::PAGE_ID);
            items.push(
                PaletteItem::new(key.clone(), page.meta.title.clone())
                    .with_search("configuration config reference")
                    .with_identity("setting:config-reference")
                    .with_source(source),
            );
            for (section, setting) in config_reference_settings(&page.body) {
                items.push(
                    PaletteItem::new(key.clone(), setting.clone())
                        .with_search(section.clone())
                        .with_identity(format!("setting:{section}:{setting}"))
                        .with_source(source),
                );
            }
        } else {
            items.push(
                PaletteItem::new(format!("help:{}", page.meta.id), page.meta.title.clone())
                    .with_search(page.body.clone())
                    .with_source(thegn_core::palette_search::Source::Help),
            );
        }
    }
}

/// Extract only documented setting names and section names from the generated
/// config reference. Prose stays in the help page and does not become a fuzzy
/// alias for every setting.
fn config_reference_settings(body: &str) -> Vec<(String, String)> {
    let mut section = String::new();
    let mut in_toml = false;
    let mut settings = Vec::new();
    for line in body.lines() {
        let line = line.trim();
        if let Some(title) = line
            .strip_prefix("## `")
            .and_then(|line| line.strip_suffix('`'))
        {
            section = title.trim_matches('`').to_string();
            continue;
        }
        if line.starts_with("```toml") {
            in_toml = true;
            continue;
        }
        if line.starts_with("```") {
            in_toml = false;
            continue;
        }
        if !in_toml || line.is_empty() || line.starts_with('[') {
            continue;
        }
        let candidate = line.strip_prefix('#').unwrap_or(line).trim();
        if let Some((key, _)) = candidate.split_once('=') {
            let key = key.trim();
            // Config keys are snake_case. Requiring a lowercase first letter
            // drops commented prose and placeholders that merely contain `=`
            // (`# Y=yazi, Lg=lazygit`, `# 0 = no age bound`,
            // `#     THEGN_PICKER=fzf`, `# FOO = "bar"`).
            if key.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                && key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
            {
                settings.push((section.clone(), key.to_string()));
            }
        }
    }
    settings
}

pub(crate) fn build_account_palette_seed(cfg: &thegn_core::config::Config) -> Vec<PaletteItem> {
    let mut items = Vec::new();
    for provider in thegn_core::account::providers() {
        for account in cfg
            .accounts
            .iter()
            .filter(|account| account.provider == provider.id)
        {
            items.push(PaletteItem::new(
                format!("account:{}:{}", provider.id, account.name),
                format!(
                    "{} {} · {}",
                    crate::caps::active_glyphs().diamond_filled,
                    provider.id,
                    account.name
                ),
            ));
        }
        items.push(PaletteItem::new(
            format!("account-add:{}", provider.id),
            format!("Add {} account…", provider.id),
        ));
    }
    items
}

pub(crate) fn build_bundle_palette_seed(cfg: &thegn_core::config::Config) -> Vec<PaletteItem> {
    let mut items = vec![PaletteItem::new(
        "bundle-clear",
        format!("{} No bundle", crate::caps::active_glyphs().dot_hollow),
    )];
    items.extend(cfg.bundle.keys().map(|name| {
        PaletteItem::new(
            format!("bundle:{name}"),
            format!("{} {name}", crate::caps::active_glyphs().diamond_filled),
        )
    }));
    items
}

pub(crate) fn build_identity_palette_seed(cfg: &thegn_core::config::Config) -> Vec<PaletteItem> {
    let mut items = vec![PaletteItem::new(
        "identity-clear",
        format!("{} No identity", crate::caps::active_glyphs().dot_hollow),
    )];
    items.extend(cfg.identities.keys().map(|name| {
        PaletteItem::new(
            format!("identity:{name}"),
            format!("{} {name}", crate::caps::active_glyphs().diamond_filled),
        )
    }));
    items
}

/// Build the sandbox picker shown before the agent picker for a new worktree.
pub(crate) fn build_sandbox_palette(
    cfg: &thegn_core::config::Config,
) -> Vec<crate::palette::PaletteItem> {
    use thegn_core::config::SandboxBackend;

    // Palette keys intentionally use friendly aliases (`host`,
    // `podman-rootless`) while the enum's canonical strings are `none` and
    // `podman`. Compare parsed values so those defaults still sort and label
    // correctly.
    let is_default = |key: &str| {
        SandboxBackend::from_str_validated(key)
            .is_ok_and(|backend| backend == cfg.sandbox.default_backend)
    };
    let mut rows = vec![
        ("auto", "Auto (configured chain)"),
        ("podman-rootless", "Rootless Podman"),
        ("podman-rootful", "Rootful Podman"),
        ("docker", "Docker"),
        ("bwrap", "Bubblewrap"),
        ("host", "Host / uncontained"),
    ];
    rows.sort_by_key(|(key, _)| if is_default(key) { 0 } else { 1 });
    rows.into_iter()
        .map(|(key, label)| {
            let suffix = if is_default(key) { "  default" } else { "" };
            crate::palette::PaletteItem::new(format!("sandbox:{key}"), format!("▣ {label}{suffix}"))
        })
        .collect()
}

/// Build the host picker shown for a new worktree: one row per execution
/// environment (`[env.<name>]`) plus an implicit `default` (host / base
/// `[sandbox]`) when none is defined. The key is the bare env name — it is
/// passed straight to [`thegn_core::config::Config::resolve_env`]. The label
/// carries the placement kind so the user can tell local from ssh/k8s/provider.
/// The config-default env (`[sandbox] default_env`, else `default`) sorts first.
pub(crate) fn build_env_palette(
    cfg: &thegn_core::config::Config,
) -> Vec<crate::palette::PaletteItem> {
    build_env_palette_in(cfg, crate::channel_state::current())
}

/// [`build_env_palette`] for an explicit release channel: the "+ set up …"
/// discovery rows offer only the kinds the channel allows.
fn build_env_palette_in(
    cfg: &thegn_core::config::Config,
    channel: thegn_core::channel::Channel,
) -> Vec<crate::palette::PaletteItem> {
    use thegn_core::config::PlacementMode as P;
    let def = {
        let d = cfg.sandbox.default_env.trim();
        if d.is_empty() { "default" } else { d }.to_string()
    };
    let mut items = Vec::new();
    if !cfg.env.contains_key("default") {
        items.push(crate::palette::PaletteItem::new(
            "default",
            "host default [local]",
        ));
    }
    for (name, e) in &cfg.env {
        let kind = match e.placement {
            P::Local => "local".to_string(),
            P::Ssh => {
                if e.ssh.host.is_empty() {
                    "ssh".to_string()
                } else {
                    format!("ssh:{}", e.ssh.host)
                }
            }
            P::K8s => {
                if e.k8s.namespace.is_empty() {
                    format!("k8s:{}", e.k8s.pod)
                } else {
                    format!("k8s:{}/{}", e.k8s.namespace, e.k8s.pod)
                }
            }
            P::Provider => {
                if e.provider.id.is_empty() {
                    e.provider.provider.clone()
                } else {
                    format!("{}:{}", e.provider.provider, e.provider.id)
                }
            }
            P::AgentOnly => format!("worker:{}", e.provider.provider),
        };
        items.push(crate::palette::PaletteItem::new(
            name.clone(),
            format!("host {name} [{kind}]"),
        ));
    }
    items.sort_by_key(|i| if i.key == def { 0 } else { 1 });
    // Discovery rows: every known provider kind with no configured env gets a
    // trailing "+ set up <kind>…" sentinel (`env-setup:<kind>`). Enter on one
    // opens the env wizard pre-seeded to that kind — the picker doubles as the
    // map of what thegn can run on, not just what is already configured.
    for kind in ENV_SETUP_KINDS
        .iter()
        .filter(|kind| crate::env_wizard::kind_allowed_in(kind, channel))
    {
        let configured = cfg
            .env
            .values()
            .any(|e| matches!(e.placement, P::Provider) && e.provider.provider.trim() == *kind);
        if !configured {
            items.push(crate::palette::PaletteItem::new(
                format!("env-setup:{kind}"),
                format!("+ set up {kind}… [not configured]"),
            ));
        }
    }
    items
}

/// Provider kinds offered as "set up …" discovery rows in the host picker,
/// in display order. Must stay within the kinds the env wizard can author.
pub(crate) const ENV_SETUP_KINDS: &[&str] = &[
    "fly",
    "hetzner",
    "digitalocean",
    "sprites",
    "daytona",
    "machine0",
    "vercel",
];
/// Build the agent-picker palette items from an already-chosen (e.g.
/// host-filtered) list: one row per agent/tool, plus a literal shell. The key
/// is the bare choice name (the `PendingAgent` gate in the Enter handler routes
/// it to a launch, not a command dispatch).
pub(crate) fn build_agent_palette_for(
    _cfg: &thegn_core::config::Config,
    choices: Vec<String>,
) -> Vec<crate::palette::PaletteItem> {
    choices
        .into_iter()
        .map(|name| {
            let label = format!(
                "{} {name}",
                thegn_core::theme::agent_glyph(&name, crate::caps::agent_glyph_style())
            );
            crate::palette::PaletteItem::new(name, label)
        })
        .collect()
}

/// Build the runtime **launch menu** palette: the theme-builder action first,
/// then every `[[presets]]` entry (name + description), then the agent picker's
/// choices (agents, tools, `shell`). Preset rows key on `launch-preset:<name>`
/// and choice rows on `launch:<name>`, so the Enter handler's pending-selection
/// gate routes them to a launch rather than an action dispatch — the main
/// command palette's rows-are-actions invariant is untouched.
pub(crate) fn build_launch_palette(
    cfg: &thegn_core::config::Config,
) -> Vec<crate::palette::PaletteItem> {
    // Keep the builder reachable from the launch menu and route it through the
    // same action dispatcher as the command palette.
    let mut items = vec![
        crate::palette::PaletteItem::new("theme-builder-open", "Theme…")
            .with_search("appearance colors palette customize"),
    ];
    for p in &cfg.presets {
        let name = p.name.trim();
        if name.is_empty() {
            continue;
        }
        let desc = p.description.trim();
        let label = if desc.is_empty() {
            format!("{name}  (preset)")
        } else {
            format!("{name}  (preset) — {desc}")
        };
        items.push(
            crate::palette::PaletteItem::new(format!("launch-preset:{name}"), label)
                .with_search(format!("preset launch {}", p.commands.join(" "))),
        );
    }
    for name in crate::agent::choices(cfg) {
        let label = format!(
            "{} {name}",
            thegn_core::theme::agent_glyph(&name, crate::caps::agent_glyph_style())
        );
        items.push(
            crate::palette::PaletteItem::new(format!("launch:{name}"), label)
                .with_search("launch run".to_string()),
        );
    }
    items
}

/// Build the dedicated bottom-drawer picker. Rows are stable selection keys,
/// not command-palette actions: the loop's pending drawer gate consumes the
/// `drawer:<occupant-id>` prefix before generic action dispatch.
pub(crate) fn build_drawer_palette(
    cfg: &thegn_core::config::Config,
    _scope: thegn_core::config::DrawerScope,
) -> Vec<crate::palette::PaletteItem> {
    thegn_core::config_drawer::drawer_policy(cfg)
        .occupants()
        .iter()
        .map(|occupant| {
            let label = if occupant.id == thegn_core::config_drawer::FILES_OCCUPANT_ID {
                "files (built-in)".to_string()
            } else {
                format!(
                    "{}  ({})",
                    occupant.name,
                    occupant
                        .scope
                        .map(|scope| scope.as_str())
                        .unwrap_or("scope")
                )
            };
            crate::palette::PaletteItem::new(format!("drawer:{}", occupant.id), label)
                .with_search(format!("drawer {}", occupant.name))
        })
        .collect()
}

/// Decode a dedicated drawer-picker row. Keeping this separate from
/// `Action::from_key` prevents occupant IDs from becoming fake command
/// actions, while still giving the loop a single pending-selection gate.
pub(crate) fn drawer_picker_occupant(key: &str) -> Option<&str> {
    key.strip_prefix("drawer:")
        .filter(|id| !id.trim().is_empty())
}

/// Build the account-switcher palette: every coding-agent account (config +
/// managed) grouped by provider, plus an "Add account" row per provider.
/// Selecting `account:<provider>:<name>` pins it as the focused repo's default
/// (or the global default when no repo is focused); `account-add:<provider>`
/// starts an interactive login. See [`thegn_core::account`].
pub(crate) fn build_account_palette(
    cfg: &thegn_core::config::Config,
    db: &thegn_core::db::Db,
) -> Vec<PaletteItem> {
    use thegn_core::account;
    let mut items = Vec::new();
    for p in account::providers() {
        match account::list_checked(cfg, db, p.id) {
            Ok(accounts) => {
                for a in accounts {
                    let mark = if a.authed { "✓" } else { "• needs login" };
                    items.push(PaletteItem::new(
                        format!("account:{}:{}", p.id, a.name),
                        format!("◈ {} · {} {mark}", p.id, a.name),
                    ));
                }
            }
            Err(error) => items.push(PaletteItem::new(
                format!("account-error:{}", p.id),
                format!("◈ {} accounts unavailable: {error:#}", p.id),
            )),
        }
        items.push(PaletteItem::new(
            format!("account-add:{}", p.id),
            format!("➕ Add {} account…", p.id),
        ));
    }
    items
}

/// Build the env-bundle switcher palette: every configured `[bundle.<name>]`
/// plus a "no bundle" row to clear the binding. Selecting `bundle:<name>` pins
/// it as the focused repo's default (workspace scope) or the global default when
/// no repo is focused; `bundle-clear` removes the binding. The currently active
/// bundle is marked. See [`thegn_core::bundle`].
pub(crate) fn build_bundle_palette(
    cfg: &thegn_core::config::Config,
    db: &thegn_core::db::Db,
    worktree: &str,
    slug: Option<&str>,
) -> Vec<PaletteItem> {
    use thegn_core::bundle;
    let active = bundle::active_name(cfg, db, worktree, slug);
    let mut items = Vec::new();
    items.push(PaletteItem::new(
        "bundle-clear",
        format!("○ No bundle{}", if active.is_none() { " ✓" } else { "" }),
    ));
    for name in cfg.bundle.keys() {
        let mark = if active.as_deref() == Some(name.as_str()) {
            " ✓"
        } else {
            ""
        };
        items.push(PaletteItem::new(
            format!("bundle:{name}"),
            format!("◆ {name}{mark}"),
        ));
    }
    items
}

/// Build the identity switcher palette: a "no identity" clear row plus every
/// `[identities.<name>]`, marking the directly-bound one. Selecting
/// `identity:<name>` pins it at the focused repo's scope (workspace when a repo
/// is focused, else global); `identity-clear` removes the binding. Each tool the
/// identity sets overrides that credential for subsequently-spawned panes; unset
/// tools fall through. See [`thegn_core::identity`].
pub(crate) fn build_identity_palette(
    cfg: &thegn_core::config::Config,
    db: &thegn_core::db::Db,
    worktree: &str,
    slug: Option<&str>,
) -> Vec<PaletteItem> {
    let active = thegn_core::identity::active_name(db, worktree, slug);
    let mut items = Vec::new();
    items.push(PaletteItem::new(
        "identity-clear",
        format!("○ No identity{}", if active.is_none() { " ✓" } else { "" }),
    ));
    for name in cfg.identities.keys() {
        let mark = if active.as_deref() == Some(name.as_str()) {
            " ✓"
        } else {
            ""
        };
        items.push(PaletteItem::new(
            format!("identity:{name}"),
            format!("◈ {name}{mark}"),
        ));
    }
    items
}

/// The set of known profile names (`default` + `[profiles.<name>]` config +
/// on-disk `profiles/<name>/config.toml`), sorted alphabetically. Split out so
/// the switcher and the reorder handler share one source of truth.
pub(crate) fn known_profile_names(cfg: &thegn_core::config::Config) -> Vec<String> {
    let mut names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    names.insert("default".to_string());
    for k in cfg.profiles.keys() {
        names.insert(k.clone());
    }
    // Profiles defined only by a `profiles/<name>/config.toml` file on disk.
    let pdir = thegn_core::util::thegn_config_dir().join("profiles");
    if let Ok(entries) = std::fs::read_dir(&pdir) {
        for e in entries.flatten() {
            if e.path().join("config.toml").is_file()
                && let Some(n) = e.file_name().to_str()
            {
                names.insert(n.to_string());
            }
        }
    }
    names.into_iter().collect()
}

/// Effective switcher order for `known` profiles: the shared, never-rerooted
/// sidecar order if present, else the config `profile_order` seed; any profile
/// named in neither is appended in the given (alphabetical) order. Pure —
/// [`thegn_core::profile::order::apply_order`] does the arranging.
pub(crate) fn ordered_profiles(
    known: &[String],
    sidecar: &[String],
    seed: &[String],
) -> Vec<String> {
    let order = if sidecar.is_empty() { seed } else { sidecar };
    thegn_core::profile::order::apply_order(known, order)
}

/// The profiles in their persisted switcher order (sidecar → config seed →
/// alphabetical). Reads the shared sidecar off `xdg_config_home` (never rerooted).
pub(crate) fn profiles_in_order(cfg: &thegn_core::config::Config) -> Vec<String> {
    let known = known_profile_names(cfg);
    let sidecar = thegn_core::profile::order::load_order();
    ordered_profiles(&known, &sidecar, &cfg.profile_order)
}

/// Build the profile switcher palette: `default` plus every profile known from
/// `[profiles.<name>]` config and every `profiles/<name>/config.toml` on disk,
/// arranged in the user's persisted order (reorder the highlighted row with the
/// move-item chord while the switcher is open). Selecting `profile:<name>`
/// launches (or re-uses) that profile's window; the active profile is marked.
/// See [`thegn_core::profile`].
pub(crate) fn build_profile_palette(cfg: &thegn_core::config::Config) -> Vec<PaletteItem> {
    let active = thegn_core::profile::name();
    profiles_in_order(cfg)
        .into_iter()
        .map(|n| {
            let mark = if n == active { " ✓" } else { "" };
            PaletteItem::new(format!("profile:{n}"), format!("⬢ {n}{mark}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use unicode_width::UnicodeWidthStr;

    use super::*;

    fn items() -> Vec<PaletteItem> {
        vec![
            PaletteItem::new("new-worktree", "New worktree"),
            PaletteItem::new("new-project", "New project"),
            PaletteItem::new("switch", "Switch project"),
            PaletteItem::new("diff", "Show diff"),
        ]
    }

    #[test]
    fn sandbox_palette_matches_friendly_aliases_to_enum_defaults() {
        use thegn_core::config::{Config, SandboxBackend};

        for (backend, key) in [
            (SandboxBackend::None, "sandbox:host"),
            (SandboxBackend::Podman, "sandbox:podman-rootless"),
        ] {
            let cfg = Config {
                sandbox: thegn_core::config::SandboxConfig {
                    default_backend: backend,
                    ..Default::default()
                },
                ..Default::default()
            };
            let rows = build_sandbox_palette(&cfg);
            assert_eq!(rows[0].key, key);
            assert!(rows[0].label.ends_with("default"));
        }
    }

    #[test]
    fn launch_menu_theme_entry_dispatches_to_the_theme_builder() {
        let items = build_launch_palette(&thegn_core::config::Config::default());
        let theme = items.first().expect("launch menu theme entry");

        assert_eq!(theme.key, "theme-builder-open");
        assert_eq!(theme.label, "Theme…");
        assert_eq!(
            crate::keymap::Action::from_key(&theme.key),
            Some(crate::keymap::Action::ThemeBuilderOpen)
        );
    }

    #[test]
    fn build_bundle_palette_lists_bundles_clear_and_marks_active() {
        use thegn_core::config::{Bundle, Config};
        use thegn_core::db::Db;
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.bundle.insert("work".into(), Bundle::default());
        cfg.bundle.insert("personal".into(), Bundle::default());
        thegn_core::bundle::set_active(&db, thegn_core::bundle::Bind::Global, "/wt", None, "work")
            .unwrap();
        let items = build_bundle_palette(&cfg, &db, "/wt", None);
        let keys: Vec<&str> = items.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(keys, vec!["bundle-clear", "bundle:personal", "bundle:work"]);
        // The active bundle is marked with a check.
        let work = items.iter().find(|i| i.key == "bundle:work").unwrap();
        assert!(work.label.contains('✓'));
    }

    #[test]
    fn build_profile_palette_includes_default_and_configured_marks_active() {
        use thegn_core::config::{Config, ProfileConfig};
        let mut cfg = Config::default();
        cfg.profiles.insert("work".into(), ProfileConfig::default());
        let items = build_profile_palette(&cfg);
        let keys: Vec<&str> = items.iter().map(|i| i.key.as_str()).collect();
        // Always offers default + the configured profile (dir scan may add more).
        assert!(keys.contains(&"profile:default"));
        assert!(keys.contains(&"profile:work"));
        // No profile active in tests ⇒ default is marked.
        let def = items.iter().find(|i| i.key == "profile:default").unwrap();
        assert!(def.label.contains('✓'));
    }

    #[test]
    fn build_identity_palette_lists_identities_clear_and_marks_active() {
        use thegn_core::config::{Config, IdentityConfig};
        use thegn_core::db::Db;
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.identities
            .insert("school".into(), IdentityConfig::default());
        cfg.identities
            .insert("personal".into(), IdentityConfig::default());
        thegn_core::identity::set_active(
            &db,
            thegn_core::bundle::Bind::Global,
            "/wt",
            None,
            "school",
        )
        .unwrap();
        let items = build_identity_palette(&cfg, &db, "/wt", None);
        let keys: Vec<&str> = items.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(
            keys,
            vec!["identity-clear", "identity:personal", "identity:school"]
        );
        let school = items.iter().find(|i| i.key == "identity:school").unwrap();
        assert!(school.label.contains('✓'));
    }

    #[test]
    fn ordered_profiles_prefers_sidecar_then_seed_then_alpha() {
        let s = |xs: &[&str]| xs.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // `known` arrives alphabetically (a BTreeSet), like the switcher builds it.
        let known = s(&["default", "work", "personal", "school"]);
        // Sidecar present ⇒ it wins over the seed; unlisted names append alpha.
        assert_eq!(
            ordered_profiles(&known, &s(&["school", "personal"]), &s(&["work"])),
            s(&["school", "personal", "default", "work"])
        );
        // No sidecar ⇒ the config `profile_order` seed drives order.
        assert_eq!(
            ordered_profiles(&known, &[], &s(&["work"])),
            s(&["work", "default", "personal", "school"])
        );
        // Neither ⇒ pure alphabetical (unchanged known order).
        assert_eq!(ordered_profiles(&known, &[], &[]), known);
    }

    #[test]
    fn build_palette_numbers_workspace_entries_and_excludes_active() {
        use thegn_core::config::Config;
        use thegn_core::db::Db;

        let dir = std::env::temp_dir().join(format!(
            "tg-palette-build-{}-{}",
            std::process::id(),
            thegn_core::util::now()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open_at(&dir.join("thegn.db")).unwrap();
        // Three workspaces in the DB; "/repo/app" is the active session.
        db.put_workspace("/repo/app", "app", "repo").unwrap();
        db.put_workspace("/repo/svc", "svc", "repo").unwrap();
        db.put_workspace("/repo/web", "web", "repo").unwrap();

        let session = crate::session::Session {
            id: "/repo/app".into(),
            worktrees: vec![],
            active: 0,
        };
        // Slot order (as `sidebar_workspace_order` would report): app=1, svc=2,
        // web=3. The active "app" still occupies slot 1 so svc/web get 2/3.
        let order = vec![
            "/repo/app".to_string(),
            "/repo/svc".to_string(),
            "/repo/web".to_string(),
        ];
        let cfg = Config::default();
        let items = build_palette(&session, &db, &cfg, &[], &order);

        let find = |key: &str| items.iter().find(|i| i.key == key).cloned();
        // Active workspace is not offered as a switch target.
        assert!(
            find("repo:/repo/app").is_none(),
            "active workspace excluded: {items:?}"
        );
        // The other two carry their quick-jump slot in the label.
        assert_eq!(
            find("repo:/repo/svc").map(|i| i.label),
            Some("\u{2726} 2 \u{b7} svc".to_string()),
        );
        assert_eq!(
            find("repo:/repo/web").map(|i| i.label),
            Some("\u{2726} 3 \u{b7} web".to_string()),
        );

        let _ = std::fs::remove_dir_all(&dir); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
    }

    #[test]
    fn workspace_label_carries_quick_jump_slot() {
        let order = vec![
            "/repo/app".to_string(),
            "/repo/svc".to_string(),
            "/repo/web".to_string(),
        ];
        // Slot = 1-based position in the visible sidebar order, matching Ctrl+N.
        assert_eq!(
            workspace_palette_label("svc", "/repo/svc", &order),
            "\u{2726} 2 \u{b7} svc"
        );
        // Unknown repo (no DB row in the order yet) → no number.
        assert_eq!(
            workspace_palette_label("ghost", "/repo/ghost", &order),
            "\u{2726} ghost"
        );
        // Past slot 9 → no number (Ctrl+N only covers 1..9).
        let mut long: Vec<String> = (0..10).map(|i| format!("/repo/w{i}")).collect();
        long.push("/repo/tenth".into());
        assert_eq!(
            workspace_palette_label("tenth", "/repo/tenth", &long),
            "\u{2726} tenth"
        );
        // The 9th (index 8) still gets a number.
        assert_eq!(
            workspace_palette_label("w8", "/repo/w8", &long),
            "\u{2726} 9 \u{b7} w8"
        );
    }

    #[test]
    fn build_env_palette_lists_default_first_and_labels_placement() {
        use thegn_core::config::{
            Config, EnvConfig, EnvProviderConfig, EnvSshConfig, PlacementMode,
        };
        let mut cfg = Config::default();
        cfg.env.insert(
            "remote".into(),
            EnvConfig {
                placement: PlacementMode::Ssh,
                ssh: EnvSshConfig {
                    host: "build-box".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        cfg.env.insert(
            "sprite".into(),
            EnvConfig {
                placement: PlacementMode::Provider,
                provider: EnvProviderConfig {
                    api_version: None,
                    provider: "sprites".into(),
                    id: "s-123".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        );

        let items = build_env_palette(&cfg);
        // No [env.default] defined ⇒ synthetic default row, and it sorts first.
        assert_eq!(items.first().map(|i| i.key.as_str()), Some("default"));
        let find = |k: &str| items.iter().find(|i| i.key == k).unwrap();
        assert!(find("remote").label.contains("[ssh:build-box]"));
        assert!(find("sprite").label.contains("[sprites:s-123]"));
    }

    #[test]
    fn build_env_palette_offers_setup_rows_for_unconfigured_providers() {
        use thegn_core::config::{Config, EnvConfig, EnvProviderConfig, PlacementMode};
        let mut cfg = Config::default();
        cfg.env.insert(
            "sprite".into(),
            EnvConfig {
                placement: PlacementMode::Provider,
                provider: EnvProviderConfig {
                    api_version: None,
                    provider: "sprites".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        );

        let items = build_env_palette_in(&cfg, thegn_core::channel::Channel::Dev);
        let keys: Vec<&str> = items.iter().map(|i| i.key.as_str()).collect();
        // Configured kind gets no setup row; every unconfigured kind gets one.
        assert!(!keys.contains(&"env-setup:sprites"));
        for kind in ["fly", "hetzner", "digitalocean", "daytona"] {
            assert!(
                keys.contains(&format!("env-setup:{kind}").as_str()),
                "{kind}"
            );
        }
        // Discovery rows trail the real envs.
        let first_setup = keys
            .iter()
            .position(|k| k.starts_with("env-setup:"))
            .unwrap();
        let last_real = keys
            .iter()
            .rposition(|k| !k.starts_with("env-setup:"))
            .unwrap();
        assert!(last_real < first_setup);
        let setup = items.iter().find(|i| i.key == "env-setup:hetzner").unwrap();
        assert!(setup.label.contains("set up hetzner"));
        assert!(setup.label.contains("[not configured]"));
    }

    #[test]
    fn build_env_palette_offers_only_stable_setup_rows_on_stable() {
        let cfg = thegn_core::config::Config::default();
        let items = build_env_palette_in(&cfg, thegn_core::channel::Channel::Stable);
        let setup: Vec<&str> = items
            .iter()
            .map(|i| i.key.as_str())
            .filter(|k| k.starts_with("env-setup:"))
            .collect();
        assert_eq!(setup, vec!["env-setup:sprites", "env-setup:vercel"]);
    }

    #[test]
    fn frecency_floats_recent_then_frequent_to_the_top() {
        const DAY: i64 = 24 * 3600;
        let now = 100 * DAY;
        let items = vec![
            PaletteItem::new("a", "A"),
            PaletteItem::new("b", "B"),
            PaletteItem::new("c", "C"),
            PaletteItem::new("d", "D"),
        ];
        // a is a stale heavy-hitter (5 uses, a month ago); c is light but
        // fresh (2 uses, yesterday). The frecency score puts c first; unseen
        // b/d keep their original order below.
        let usage = vec![
            ("a".to_string(), 5, now - 30 * DAY),
            ("c".to_string(), 2, now - DAY),
        ];
        let ordered = order_by_frecency_at(items, &usage, now);
        let out: Vec<&str> = ordered.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(out, vec!["c", "a", "b", "d"]);
    }

    #[test]
    fn frecency_more_recent_wins_at_equal_count() {
        const DAY: i64 = 24 * 3600;
        let now = 100 * DAY;
        let items = vec![PaletteItem::new("old", "O"), PaletteItem::new("new", "N")];
        let usage = vec![
            ("old".to_string(), 3, now - 20 * DAY),
            ("new".to_string(), 3, now - DAY),
        ];
        let out = order_by_frecency_at(items, &usage, now);
        assert_eq!(out[0].key, "new");
    }

    #[test]
    fn empty_query_shows_all_in_order() {
        let p = Palette::new(items());
        let m: Vec<&str> = p.matches().iter().map(|i| i.key.as_str()).collect();
        assert_eq!(m, vec!["new-worktree", "new-project", "switch", "diff"]);
    }

    #[test]
    fn fuzzy_query_filters_and_ranks() {
        let mut p = Palette::new(items());
        p.set_query("worktree");
        let m = p.matches();
        assert_eq!(m.first().map(|i| i.key.as_str()), Some("new-worktree"));
        assert!(m.iter().all(|i| i.key != "diff"), "non-matches excluded");
    }

    #[test]
    fn fuzzy_subsequence_matches() {
        let mut p = Palette::new(items());
        p.set_query("nwk"); // subsequence of "New worKspace"/"New worKtree"
        assert!(
            !p.matches().is_empty(),
            "subsequence should match something"
        );
    }

    #[test]
    fn action_ranker_puts_new_pane_first_and_matches_split() {
        let cfg = thegn_core::config::Config::default();
        let mut palette = Palette::new(build_command_palette_items(&cfg));
        palette.set_query("new pane");
        assert_eq!(
            palette.matches().first().map(|item| item.key.as_str()),
            Some("new-pane")
        );
        palette.set_query("split");
        assert!(
            palette
                .matches()
                .first()
                .is_some_and(|item| item.key.starts_with("split-"))
        );
    }

    #[test]
    fn main_palette_ranks_action_ahead_of_an_earlier_matching_tab() {
        let mut palette = Palette::new(vec![
            PaletteItem::new("tab:smart-split", "Smart split"),
            PaletteItem::new("new-pane", "New pane").with_search("smart split"),
        ]);
        palette.set_query("smart split");
        let matches = palette.matches();
        let keys: Vec<&str> = matches.iter().map(|item| item.key.as_str()).collect();
        assert_eq!(keys, vec!["new-pane", "tab:smart-split"]);
    }

    #[test]
    fn main_palette_keeps_question_mark_literal_until_help_ui_exists() {
        let mut palette = Palette::new(vec![
            PaletteItem::new("split-right", "Split right"),
            PaletteItem::new("help", "Help"),
        ]);
        for query in ["?", "?split"] {
            palette.set_query(query);
            assert!(
                palette.matches().is_empty(),
                "{query:?} is literal at host boundary"
            );
        }
    }

    #[test]
    fn live_main_model_uses_core_caps_help_suppression_and_help_prefix_results() {
        use thegn_core::palette_search::Source;
        let mut rows = (0..7)
            .map(|index| PaletteItem::new(format!("action-{index}"), "New pane action"))
            .collect::<Vec<_>>();
        rows.extend((0..4).map(|index| {
            PaletteItem::new(format!("help:split-{index}"), "New pane guide")
                .with_search("split pane documentation")
                .with_source(Source::Help)
        }));
        let mut palette = Palette::new(rows.clone());
        palette.set_query("new pane");
        assert_eq!(
            palette.matches().len(),
            6,
            "All mode applies the Actions cap"
        );
        assert!(
            palette
                .matches()
                .iter()
                .all(|item| item.source != Some(Source::Help)),
            "a strong action match suppresses the competing Help row"
        );

        palette.set_source_query(Source::Help, "new pane");
        assert_eq!(
            palette.matches().len(),
            4,
            "Help source mode lifts its All cap"
        );
        assert_eq!(
            palette.selected_item().map(|item| item.key.as_str()),
            Some("help:split-0")
        );

        let mut help_rows = Vec::new();
        append_help_topics(&mut help_rows, &thegn_core::config::Config::default());
        let mut session = crate::search_everywhere::PaletteSession::new_main(help_rows);
        for ch in "?split".chars() {
            session.push_char(ch);
        }
        assert_eq!(session.mode, crate::search_everywhere::PaletteMode::Help);
        assert!(
            session.visible_count() > 0,
            "?split resolves real help pages"
        );
        assert!(session.selected_key().unwrap().starts_with("help:"));
    }

    #[test]
    fn generated_config_reference_is_searchable_in_settings_mode() {
        use thegn_core::palette_search::Source;

        let mut rows = Vec::new();
        append_help_topics(&mut rows, &thegn_core::config::Config::default());
        let mut palette = Palette::new(rows);

        palette.set_source_query(Source::Settings, "file_max_results");
        let selected = palette.selected_item().expect("setting key matches");
        assert_eq!(selected.key, "help:config-reference");
        assert_eq!(selected.label, "file_max_results");
        assert_eq!(
            selected.identity.as_deref(),
            Some("setting:[palette]:file_max_results")
        );

        palette.set_source_query(Source::Settings, "palette");
        assert!(palette.matches().iter().any(|item| {
            item.identity
                .as_deref()
                .is_some_and(|identity| identity.starts_with("setting:[palette]:"))
        }));
        palette.set_source_query(Source::Settings, "config reference");
        assert_eq!(
            palette.selected_item().map(|item| item.label.as_str()),
            Some("Config reference")
        );

        palette.set_source_query(Source::Help, "file_max_results");
        assert!(
            palette
                .matches()
                .iter()
                .all(|item| item.key != format!("help:{}", thegn_core::help::config_ref::PAGE_ID))
        );

        let mut session = crate::search_everywhere::PaletteSession::new_main({
            let mut rows = Vec::new();
            append_help_topics(&mut rows, &thegn_core::config::Config::default());
            rows
        });
        for ch in "=file_max_results".chars() {
            session.push_char(ch);
        }
        assert_eq!(
            session.mode,
            crate::search_everywhere::PaletteMode::Settings
        );
        assert_eq!(
            session.selected_key().as_deref(),
            Some("help:config-reference")
        );
        assert_eq!(
            session
                .palette
                .selected_item()
                .map(|item| item.label.as_str()),
            Some("file_max_results")
        );
    }

    #[test]
    fn settings_search_does_not_fuzz_unrelated_reference_prose() {
        let mut rows = Vec::new();
        append_help_topics(&mut rows, &thegn_core::config::Config::default());
        let mut palette = Palette::new(rows);
        palette.set_query("banana astronaut");
        assert!(
            palette
                .matches()
                .iter()
                .all(|item| item.source != Some(thegn_core::palette_search::Source::Settings))
        );
        palette.set_query("new pane");
        assert!(
            palette
                .matches()
                .iter()
                .all(|item| item.source != Some(thegn_core::palette_search::Source::Settings))
        );
    }

    #[test]
    fn late_section_insert_keeps_selected_identity_and_viewport_row() {
        use thegn_core::palette_search::Source;
        let mut items = (0..5)
            .map(|index| PaletteItem::new(format!("action-{index}"), format!("Action {index}")))
            .collect::<Vec<_>>();
        items.extend((0..4).map(|index| {
            PaletteItem::new(format!("tab:worktree-{index}"), format!("Worktree {index}"))
        }));
        items.extend((0..4).map(|index| {
            PaletteItem::new(format!("open-file:file-{index}:1"), format!("File {index}"))
        }));
        items.push(PaletteItem::new("issue:shared", "Issue shared (home)"));
        let mut palette = Palette::new(items.clone());
        for _ in 0..13 {
            palette.move_down();
        }
        let selected = palette.selected_item().unwrap().clone();
        let old_row = palette.selected_idx() - palette.scroll_offset();
        items.push(PaletteItem::new("late-action", "Late action").with_source(Source::Actions));
        palette.replace_items(items);
        assert_eq!(palette.selected_item(), Some(&selected));
        assert_eq!(palette.selected_idx() - palette.scroll_offset(), old_row);
    }

    #[test]
    fn duplicate_issue_keys_restore_the_selected_account_row_by_identity() {
        let issue_home = PaletteItem::new("issue:shared", "Issue shared (home)")
            .with_identity("issue:shared:home");
        let issue_work = PaletteItem::new("issue:shared", "Issue shared (work)")
            .with_identity("issue:shared:work");
        let mut palette = Palette::new(vec![issue_home.clone(), issue_work.clone()]);
        palette.move_down();
        palette.replace_items(vec![
            PaletteItem::new("late", "Late action"),
            PaletteItem::new("issue:shared", "Updated issue (home)")
                .with_identity("issue:shared:home"),
            PaletteItem::new("issue:shared", "Updated issue (work)")
                .with_identity("issue:shared:work"),
        ]);
        assert_eq!(
            palette
                .selected_item()
                .and_then(|item| item.identity.as_deref()),
            issue_work.identity.as_deref()
        );
    }

    #[test]
    fn same_key_and_label_rows_restore_selection_by_identity() {
        // The same setting name documented in two config sections shares the
        // `help:config-reference` key and its label; only identity differs.
        let row = |section: &str| {
            PaletteItem::new("help:config-reference", "enabled")
                .with_identity(format!("setting:{section}:enabled"))
                .with_source(thegn_core::palette_search::Source::Settings)
        };
        let rows = vec![row("[merge_queue]"), row("[pr_queue]")];
        let mut palette = Palette::new(rows.clone());
        palette.move_down();
        assert_eq!(
            palette
                .selected_item()
                .and_then(|item| item.identity.as_deref()),
            Some("setting:[pr_queue]:enabled")
        );
        palette.replace_items(rows);
        assert_eq!(
            palette
                .selected_item()
                .and_then(|item| item.identity.as_deref()),
            Some("setting:[pr_queue]:enabled")
        );
    }

    #[test]
    fn config_reference_settings_skip_commented_prose_and_placeholders() {
        let body = "\
## `[ui]`

```toml
# Labels (Y=yazi, Lg=lazygit) render in any font.
# Y=yazi, Lg=lazygit, Ed=editor, D=diff) that render in any font
#     THEGN_PICKER=fzf        THEGN_SANDBOX_BACKEND=docker
#                      0 = no age bound). A new commit invalidates
# Empty  = thegn's built-in default
# FOO = \"bar\"
# sidebar_width = 32
language = \"auto\"
```
";
        assert_eq!(
            config_reference_settings(body),
            vec![
                ("[ui]".to_string(), "sidebar_width".to_string()),
                ("[ui]".to_string(), "language".to_string()),
            ]
        );
    }

    #[test]
    fn generated_settings_rows_are_snake_case_config_keys() {
        let mut rows = Vec::new();
        append_help_topics(&mut rows, &thegn_core::config::Config::default());
        let bogus: Vec<&str> = rows
            .iter()
            .filter(|row| {
                row.identity.as_deref().is_some_and(|identity| {
                    identity.starts_with("setting:") && identity != "setting:config-reference"
                })
            })
            .map(|row| row.label.as_str())
            .filter(|label| !label.as_bytes().first().is_some_and(u8::is_ascii_lowercase))
            .collect();
        assert!(bogus.is_empty(), "prose parsed as settings: {bogus:?}");
    }

    #[test]
    fn navigation_clamps_and_tracks_selection() {
        let mut p = Palette::new(items());
        assert_eq!(
            p.selected_item().map(|i| i.key.as_str()),
            Some("new-worktree")
        );
        p.move_up(); // clamps at 0
        assert_eq!(
            p.selected_item().map(|i| i.key.as_str()),
            Some("new-worktree")
        );
        p.move_down();
        assert_eq!(
            p.selected_item().map(|i| i.key.as_str()),
            Some("new-project")
        );
        for _ in 0..20 {
            p.move_down(); // clamps at the end
        }
        assert_eq!(p.selected_item().map(|i| i.key.as_str()), Some("diff"));
    }

    #[test]
    fn incremental_typing_updates_matches() {
        let mut p = Palette::new(items());
        p.push_char('d');
        p.push_char('i');
        p.push_char('f');
        assert_eq!(p.selected_item().map(|i| i.key.as_str()), Some("diff"));
        p.backspace();
        p.backspace();
        p.backspace();
        assert_eq!(p.matches().len(), 4, "cleared query shows all again");
    }

    #[test]
    fn command_palette_surfaces_every_registered_keybind() {
        let cfg = thegn_core::config::Config::default();
        let items = build_command_palette_items(&cfg);
        let keys: std::collections::BTreeSet<&str> = items.iter().map(|i| i.key.as_str()).collect();

        for key in [
            "close-tab",
            "new-pane",
            "split-down",
            "split-right",
            "focus-left",
            "focus-right",
            "toggle-key-lock",
        ] {
            assert!(
                keys.contains(key),
                "palette missing registered keybind {key}"
            );
        }
    }

    #[test]
    fn ci_mutations_are_searchable_from_the_command_palette() {
        let cfg = thegn_core::config::Config::default();
        let items = build_command_palette_items(&cfg);
        assert!(items.iter().any(|item| item.key == "open-ci"), "CI action");

        let mut palette = Palette::new(items);
        for term in ["trigger", "rerun", "retry", "cancel"] {
            palette.set_query(term);
            assert!(
                palette.matches().iter().any(|item| item.key == "open-ci"),
                "searching {term:?} does not offer the CI panel: {:?}",
                palette.matches()
            );
        }
    }

    #[test]
    fn system_key_and_log_cli_terms_open_their_existing_views() {
        let items = build_command_palette_items(&thegn_core::config::Config::default());
        for (terms, action) in [
            (
                &["keys list", "keys validate", "keys hints"][..],
                "open-keys",
            ),
            (&["logs tail", "logs count"][..], "open-logs"),
        ] {
            for term in terms {
                let mut palette = Palette::new(items.clone());
                palette.set_query(*term);
                assert!(
                    palette.matches().iter().any(|item| item.key == action),
                    "searching {term:?} should offer {action}"
                );
            }
        }
    }

    #[test]
    fn command_palette_search_terms_include_cli_aliases_for_mapped_actions() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.merge_queue.enabled = true;
        cfg.pr_queue.enabled = true;
        let items = build_command_palette_items(&cfg);
        for (key, alias) in [
            ("open-ci", "thegn ci"),
            ("open-merge-queue", "thegn merge list"),
            ("open-pr-queue", "pr queue"),
            ("show-diff", "thegn diff"),
        ] {
            let item = items
                .iter()
                .find(|item| item.key == key)
                .unwrap_or_else(|| panic!("palette missing mapped action {key}"));
            assert!(item.search.contains(alias), "{key} missing {alias}");
        }
        let mut palette = crate::palette::Palette::new(items);
        palette.set_query("thegn diff");
        assert_eq!(
            palette.selected_item().map(|item| item.key.as_str()),
            Some("show-diff"),
            "a CLI path filters to the mapped action"
        );
    }

    /// Every palette row is either an `Action` (by `ACTION_SPECS` id) or a
    /// user `[[actions]]` entry — no string-keyed back door that bypasses the
    /// keymap registry, `thegn keys list`, the help ratchet and rebinding.
    #[test]
    fn every_palette_key_is_an_action() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.merge_queue.enabled = true;
        cfg.pr_queue.enabled = true;
        let user: std::collections::BTreeSet<String> =
            cfg.actions.iter().map(|a| a.name.clone()).collect();
        let items = build_command_palette_items(&cfg);
        let stray: Vec<&str> = items
            .iter()
            .map(|i| i.key.as_str())
            .filter(|k| crate::keymap::Action::from_key(k).is_none() && !user.contains(*k))
            .collect();
        assert!(
            stray.is_empty(),
            "palette keys that are not Actions: {stray:?}"
        );
        // The verbs that used to be back doors are now ordinary rows.
        let keys: std::collections::BTreeSet<String> = build_command_palette_items(&cfg)
            .into_iter()
            .map(|i| i.key)
            .collect();
        for k in [
            "connect-root",
            "clone-open",
            "new-environment",
            "setup-wizard",
        ] {
            assert!(keys.contains(k), "{k} missing from the palette");
        }
    }

    #[test]
    fn drawer_palette_keeps_files_first_and_uses_pending_keys() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.tools.push(thegn_core::config::NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            name: "atac".into(),
            command: "atac".into(),
            hints: Vec::new(),
            provider: None,
            harness: None,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            resume: false,
            route_via_proxy: false,
            drawer_scope: Some(thegn_core::config::DrawerScope::Worktree),
            drawer_cwd: None,
        });
        cfg.tools.push(thegn_core::config::NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            name: "db".into(),
            command: "psql".into(),
            hints: Vec::new(),
            provider: None,
            harness: None,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            resume: false,
            route_via_proxy: false,
            drawer_scope: Some(thegn_core::config::DrawerScope::Global),
            drawer_cwd: None,
        });
        let rows = build_drawer_palette(&cfg, thegn_core::config::DrawerScope::Worktree);
        assert_eq!(
            rows.iter().map(|row| row.key.as_str()).collect::<Vec<_>>(),
            vec!["drawer:files", "drawer:tool:atac", "drawer:tool:db"]
        );
        assert!(rows.iter().all(|row| row.key.starts_with("drawer:")));
        assert_eq!(drawer_picker_occupant(&rows[0].key), Some("files"));
        assert_eq!(drawer_picker_occupant("files-drawer"), None);
    }

    #[test]
    fn command_palette_labels_include_effective_chords() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.keybinds.insert("close-tab".into(), "Ctrl Alt x".into());
        let items = build_command_palette_items(&cfg);
        let close = items
            .iter()
            .find(|i| i.key == "close-tab")
            .expect("close-tab item");
        assert!(
            close.label.contains("Ctrl-Alt-x"),
            "label was {}",
            close.label
        );
    }

    #[test]
    fn command_palette_includes_custom_menu_actions_with_chords() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.actions.push(thegn_core::config::CustomAction {
            name: "run-tests".into(),
            key: "Ctrl Alt r".into(),
            run: Some("just test".into()),
            action: None,
            params: Default::default(),
            menu: true,
            hint: Some("tests".into()),
        });
        let items = build_command_palette_items(&cfg);
        let custom = items
            .iter()
            .find(|i| i.key == "run-tests")
            .expect("custom menu action");
        assert!(
            custom.label.contains("Ctrl-Alt-r"),
            "label was {}",
            custom.label
        );
    }

    fn cfg_with_file_worktree(folders: &[&str]) -> thegn_core::config::Config {
        let mut cfg = thegn_core::config::Config::default();
        for (i, folder) in folders.iter().enumerate() {
            cfg.actions.push(thegn_core::config::CustomAction {
                name: format!("File: {folder}"),
                key: format!("Alt m f {i}"),
                run: None,
                action: Some("file-worktree".into()),
                params: [("folder".to_string(), folder.to_string())]
                    .into_iter()
                    .collect(),
                menu: false,
                hint: None,
            });
        }
        cfg
    }

    #[test]
    fn configured_folders_collects_filters_and_dedups() {
        let cfg = cfg_with_file_worktree(&["Ready to merge", "PRing", "ready to MERGE"]);
        assert_eq!(
            configured_file_worktree_folders(&cfg),
            vec!["Ready to merge".to_string(), "PRing".to_string()]
        );
        // A shell action (no `action = "file-worktree"`) is ignored.
        let mut cfg = cfg_with_file_worktree(&["Done"]);
        cfg.actions.push(thegn_core::config::CustomAction {
            name: "run".into(),
            key: "Ctrl r".into(),
            run: Some("just test".into()),
            action: None,
            params: Default::default(),
            menu: true,
            hint: None,
        });
        assert_eq!(
            configured_file_worktree_folders(&cfg),
            vec!["Done".to_string()]
        );
    }

    #[test]
    fn move_to_folder_unions_db_and_configured_without_dupes() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_workspace("/x/app", "app", "repo").unwrap();
        db.create_folder("/x/app", "Ready to merge").unwrap();
        // "ready to MERGE" is a case-dup of the DB folder → not added twice;
        // "PRing" is configured-only → appears; "__new__" stays last.
        let configured = vec!["ready to MERGE".to_string(), "PRing".to_string()];
        let items = build_move_to_folder_items(&db, "/x/app", &configured);
        let keys: Vec<&str> = items.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "move-to-folder:Ready to merge",
                "move-to-folder:PRing",
                "move-to-folder:__new__",
            ]
        );
    }

    #[test]
    fn command_palette_surfaces_configured_folder_destinations() {
        let cfg = cfg_with_file_worktree(&["Ready to merge"]);
        // `build_command_palette_items` is the static command list; the dynamic
        // destination row is added by `build_palette`, but we can assert the
        // helper feeds it: the folder is present and not gated on `menu = true`.
        assert!(configured_file_worktree_folders(&cfg).contains(&"Ready to merge".to_string()));
        let items = build_command_palette_items(&cfg);
        assert!(
            !items.iter().any(|i| i.key == "File: Ready to merge"),
            "menu=false keeps the action itself out of the static list"
        );
    }

    #[test]
    fn render_draws_query_and_results_into_surface() {
        let mut p = Palette::new(items());
        p.set_query("work");
        let mut s = Surface::new(80, 24);
        p.render(
            &mut s,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
        );
        let text = s.screen_chars_to_string();
        assert!(text.contains("❯ work"), "query prompt drawn: {text:?}");
        assert!(text.contains("New work"), "a matching label drawn");
        assert!(text.contains("jump"), "layer title drawn");
        assert!(text.contains("menu"), "badge drawn");
        // One fixture label still matches "work" ("New worktree") since the
        // project rename retired "New workspace", so the footer is singular.
        assert!(text.contains("1 match"), "footer count drawn: {text:?}");
    }

    #[test]
    fn japanese_labels_render_within_palette_cells_without_splitting_rows() {
        let lookup = |key: &str| crate::i18n_surface::test_catalog_value("ja-JP", key);
        let row = lookup("action-new-worktree");
        let p = Palette::new(vec![PaletteItem::new("new-worktree", row.clone())]);
        let labels = PaletteLabels {
            title: lookup("palette-title"),
            badge: lookup("palette-badge"),
            filter_placeholder: lookup("palette-filter-placeholder"),
            move_hint: lookup("palette-footer-move"),
            run_hint: lookup("palette-footer-run"),
            dismiss_hint: lookup("palette-footer-dismiss"),
            match_count: crate::i18n_surface::palette_matches(1),
        };
        let mut surface = Surface::new(72, 16);
        p.render_with_labels(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 72,
                rows: 16,
            },
            &labels,
        );
        let text = surface.screen_chars_to_string();
        assert!(
            text.contains(&row),
            "the translated row stays atomic: {text:?}"
        );
        assert!(
            text.contains("↑↓ 移動"),
            "move keyhint stays atomic: {text:?}"
        );
        assert!(
            text.contains("↵ 実行"),
            "run keyhint stays atomic: {text:?}"
        );
        assert!(
            text.contains("esc 閉じる"),
            "dismiss keyhint stays atomic: {text:?}"
        );
        assert!(
            text.lines().all(|line| line.width() <= 72),
            "a rendered line exceeded the screen cell budget: {text:?}"
        );
    }

    #[test]
    fn replacing_rows_preserves_query_and_selected_key() {
        let mut palette = Palette::new(vec![
            PaletteItem::new("alpha", "Alpha"),
            PaletteItem::new("beta", "Beta"),
            PaletteItem::new("gamma", "Gamma"),
        ]);
        palette.set_query("a");
        palette.move_down();
        let selected_key = palette.selected_item().unwrap().key.clone();
        palette.replace_items(vec![
            PaletteItem::new("gamma", "Gamma updated"),
            PaletteItem::new("beta", "Beta updated"),
            PaletteItem::new("alpha", "Alpha updated"),
        ]);
        assert_eq!(palette.query(), "a");
        assert_eq!(palette.selected_item().unwrap().key, selected_key);
    }

    #[test]
    fn replacing_rows_with_shorter_list_clamps_empty_query_selection() {
        let mut palette = Palette::new(vec![
            PaletteItem::new("alpha", "Alpha"),
            PaletteItem::new("beta", "Beta"),
            PaletteItem::new("gamma", "Gamma"),
        ]);
        palette.move_down();
        palette.move_down();
        assert_eq!(palette.selected_item().unwrap().key, "gamma");

        palette.replace_items(vec![
            PaletteItem::new("alpha", "Alpha refreshed"),
            PaletteItem::new("beta", "Beta refreshed"),
        ]);

        assert_eq!(palette.selected_idx(), 0);
        assert_eq!(palette.selected_item().unwrap().key, "alpha");
        assert_eq!(palette.scroll_offset(), 0);
    }

    #[test]
    fn db_free_palette_seed_rows_match_the_full_builder_sources() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_workspace("/repo/app", "app", "repo").unwrap();
        db.put_workspace("/repo/svc", "svc", "repo").unwrap();
        let session = crate::session::Session {
            id: "/repo/app".into(),
            worktrees: vec![],
            active: 0,
        };
        let cfg = thegn_core::config::Config::default();
        let issues = Vec::new();
        let seed = build_palette_seed(&session, &cfg, &issues, &std::sync::Arc::default());
        let full = build_palette(&session, &db, &cfg, &issues, &[]);
        for row in seed {
            assert!(
                full.iter()
                    .any(|full_row| full_row.key == row.key && full_row.label == row.label),
                "DB-backed palette omitted its immediate row: {row:?}"
            );
        }
    }

    fn group(
        name: &str,
        kind: crate::session::GroupKind,
        path: &str,
    ) -> crate::session::WorktreeGroup {
        crate::session::WorktreeGroup {
            name: name.into(),
            kind,
            path: path.into(),
            tabs: Vec::new(),
            active_tab: 0,
            epoch: 0,
            git_identity: None,
        }
    }

    #[test]
    fn picker_scroll_keeps_selection_inside_the_live_layer_rows() {
        let rows = (0..12)
            .map(|index| PaletteItem::new(format!("pick-{index}"), format!("Pick {index:02}")))
            .collect::<Vec<_>>();
        let mut session = crate::search_everywhere::PaletteSession::new(rows.clone());
        for _ in 0..9 {
            session.move_down();
        }
        assert_eq!(session.selected_key(), Some("pick-9".to_string()));
        let mut surface = Surface::new(90, 30);
        session.render(&mut surface, Rect::full(90, 30));
        let text = surface.screen_chars_to_string();
        assert!(
            text.contains("Pick 09"),
            "the selected picker row is drawn: {text}"
        );

        let mut short_session = crate::search_everywhere::PaletteSession::new(rows);
        for _ in 0..5 {
            short_session.move_down();
        }
        assert_eq!(short_session.selected_key(), Some("pick-5".to_string()));
        let mut short_surface = Surface::new(90, 12);
        short_session.render(&mut short_surface, Rect::full(90, 12));
        let short_text = short_surface.screen_chars_to_string();
        assert!(
            short_text.contains("Pick 05"),
            "the selected row remains visible in a short layer: {short_text}"
        );
    }

    #[test]
    fn same_named_worktree_in_another_workspace_stays_a_jump_target() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_workspace("/repo/app", "app", "repo").unwrap();
        db.put_workspace("/repo/svc", "svc", "repo").unwrap();
        db.put_worktree("feat", "/repo/app", "/wt/app-feat", "feat", None, None)
            .unwrap();
        db.put_worktree("feat", "/repo/svc", "/wt/svc-feat", "feat", None, None)
            .unwrap();
        let session = crate::session::Session {
            id: "/repo/app".into(),
            worktrees: vec![group(
                "feat",
                crate::session::GroupKind::Branch,
                "/wt/app-feat",
            )],
            active: 0,
        };
        let items = build_palette(
            &session,
            &db,
            &thegn_core::config::Config::default(),
            &[],
            &[],
        );
        let keys = items.iter().map(|i| i.key.as_str()).collect::<Vec<_>>();
        assert!(keys.contains(&"wt:/repo/svc\tfeat"), "{keys:?}");
        assert!(!keys.contains(&"wt:/repo/app\tfeat"), "{keys:?}");
        assert!(keys.contains(&"tab:feat"), "{keys:?}");
    }

    #[test]
    fn open_terminal_is_listed_once() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_terminal("prod", "ssh", "ssh build-host-1", None)
            .unwrap();
        db.put_terminal("idle", "local", "", None).unwrap();
        let session = crate::session::Session {
            id: String::new(),
            worktrees: vec![group("prod", crate::session::GroupKind::Terminal, "")],
            active: 0,
        };
        let items = build_palette(
            &session,
            &db,
            &thegn_core::config::Config::default(),
            &[],
            &[],
        );
        let count = |key: &str| items.iter().filter(|i| i.key == key).count();
        assert_eq!(count("tab:prod"), 1, "{items:?}");
        assert_eq!(count("tab:idle"), 1, "{items:?}");
    }

    #[test]
    fn recent_files_are_capped_to_ten() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        for index in 0..25 {
            crate::client_prefs::update(|prefs| {
                prefs.palette.bump(
                    &format!("open-file:src/f{index}.rs:1"),
                    thegn_core::util::now(),
                )
            });
        }
        // The heaviest-used file must survive the cap.
        for _ in 0..3 {
            crate::client_prefs::update(|prefs| {
                prefs
                    .palette
                    .bump("open-file:src/f24.rs:1", thegn_core::util::now())
            });
        }
        let items = build_palette(
            &crate::session::Session::default(),
            &db,
            &thegn_core::config::Config::default(),
            &[],
            &[],
        );
        let files = items
            .iter()
            .filter(|i| i.key.starts_with("open-file:"))
            .collect::<Vec<_>>();
        assert_eq!(files.len(), MAX_RECENT_FILES, "{files:?}");
        assert!(files.iter().any(|i| i.key == "open-file:src/f24.rs:1"));
    }

    #[test]
    fn recent_file_cap_counts_distinct_paths_not_locations() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        for line in 1..=10 {
            for _ in 0..3 {
                crate::client_prefs::update(|prefs| {
                    prefs.palette.bump(
                        &format!("open-file:src/lib.rs:{line}"),
                        thegn_core::util::now(),
                    )
                });
            }
        }
        crate::client_prefs::update(|prefs| {
            prefs
                .palette
                .bump("open-file:src/main.rs:1", thegn_core::util::now())
        });

        let items = build_palette(
            &crate::session::Session::default(),
            &db,
            &thegn_core::config::Config::default(),
            &[],
            &[],
        );
        let files = items
            .iter()
            .filter(|item| item.key.starts_with("open-file:"))
            .collect::<Vec<_>>();
        assert_eq!(files.len(), 2, "{files:?}");
        assert_eq!(
            files
                .iter()
                .filter(|item| item.label == "📄 src/lib.rs")
                .count(),
            1,
            "{files:?}"
        );
        assert!(
            files
                .iter()
                .any(|item| item.key == "open-file:src/main.rs:1"),
            "the lower-ranked second file survives: {files:?}"
        );
    }

    #[test]
    fn account_suffix_only_for_shared_issue_ids() {
        let work = thegn_core::issue::Issue {
            id: "linear:ENG-1".into(),
            number: "ENG-1".into(),
            title: "first".into(),
            account: Some("work".into()),
            ..Default::default()
        };
        let home = thegn_core::issue::Issue {
            id: "linear:ENG-1".into(),
            number: "ENG-1".into(),
            title: "second".into(),
            account: Some("home".into()),
            ..Default::default()
        };
        let solo = thegn_core::issue::Issue {
            id: "linear:ENG-2".into(),
            number: "ENG-2".into(),
            title: "solo".into(),
            account: Some("work".into()),
            ..Default::default()
        };
        let issues = [work, home, solo];
        let session = crate::session::Session::default();
        let cfg = thegn_core::config::Config::default();
        let seed = build_palette_seed(&session, &cfg, &issues, &std::sync::Arc::default());
        let db = thegn_core::db::Db::open_memory().unwrap();
        let full = build_palette(&session, &db, &cfg, &issues, &[]);
        let rows = seed
            .iter()
            .filter(|row| row.key.starts_with("issue:"))
            .collect::<Vec<_>>();
        assert_eq!(
            rows.iter().map(|row| row.key.as_str()).collect::<Vec<_>>(),
            [
                "issue:linear:ENG-1",
                "issue:linear:ENG-1",
                "issue:linear:ENG-2",
            ]
        );
        assert!(rows[0].label.contains("(work)"), "{rows:?}");
        assert!(rows[1].label.contains("(home)"), "{rows:?}");
        assert!(!rows[2].label.contains("(work)"), "{rows:?}");
        for row in rows {
            assert!(
                full.iter()
                    .any(|full_row| full_row.key == row.key && full_row.label == row.label),
                "DB-backed palette omitted the account label: {row:?}"
            );
        }
    }

    /// Opening the palette runs on the event loop: the seed must reuse the
    /// loop's loaded help registry, not rebuild every embedded page per open.
    #[test]
    fn palette_seed_reuses_the_loaded_help_registry() {
        let (reg, errors) = thegn_core::help::HelpRegistry::build(
            &["---\nid: index\ntitle: Probe welcome\n---\n# Probe\n"],
            &[],
        );
        assert!(errors.is_empty(), "{errors:?}");
        let loaded = std::sync::Arc::new(reg);
        let cfg = thegn_core::config::Config::default();
        let session = crate::session::Session::default();
        let seed = build_palette_seed(&session, &cfg, &[], &loaded);
        let help: Vec<&PaletteItem> = seed
            .iter()
            .filter(|row| row.key.starts_with("help:"))
            .collect();
        assert_eq!(help.len(), 1, "{help:?}");
        assert_eq!(help[0].key, "help:index");
        assert_eq!(help[0].label, "Probe welcome");

        let unloaded = build_palette_seed(&session, &cfg, &[], &std::sync::Arc::default());
        assert!(
            unloaded.iter().any(|row| row.key == "help:keybindings"),
            "before the registry loads, the seed still lists the built topics"
        );
    }

    #[test]
    fn repo_map_is_discoverable_by_cli_spellings_and_dispatches_as_an_action() {
        let cfg = thegn_core::config::Config::default();
        let session = crate::session::Session::default();
        let row = build_palette_seed(&session, &cfg, &[], &std::sync::Arc::default())
            .into_iter()
            .find(|row| row.key == "open-repo-map")
            .expect("repo map palette action");
        assert!(row.search.contains("map"));
        assert!(row.search.contains("semantic.map"));
        assert!(row.search.contains("thegn map"));
        assert!(row.search.contains("--worktree"));
        assert!(row.search.contains("--budget"));
        assert!(row.search.contains("--file"));
        assert!(row.search.contains("--json"));
        assert_eq!(
            crate::keymap::Action::from_key(&row.key),
            Some(crate::keymap::Action::OpenRepoMap)
        );
    }
}
