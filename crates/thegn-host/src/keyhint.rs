//! Keybinding hint data + the transient **which-key** popup shown after a
//! pending prefix. The full cheatsheet is the panel's Keys section (9), whose
//! Full view renders [`cheatsheet_groups`] — rows stay derived from the core
//! keymap registry (`thegn_core::keymap::effective`) so labels live in one
//! place.

use termwiz::input::{KeyCode, Modifiers};
use termwiz::surface::Surface;

use crate::chrome::S;
use crate::compositor::Rect;
use crate::layer::{Anchor, LayerSpec, open_layer};
use crate::seg::{self, Line, Seg, Tok, seg, sp};
use crate::sequence::Key;

/// One overlay row: a chord hint on the left, a label on the right.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HintRow {
    pub chord: String,
    pub label: String,
}

/// A titled group of rows (cheatsheet sections).
#[derive(Debug, Clone)]
pub struct HintGroup {
    pub title: String,
    pub rows: Vec<HintRow>,
}

/// Build the grouped cheatsheet from the effective core registry. Actions are
/// bucketed by a coarse category derived from their id, so the overlay reads as
/// sections rather than one long list. Actions without a chord are skipped.
pub fn cheatsheet_groups(cfg: &thegn_core::config::Config) -> Vec<HintGroup> {
    let layers = cfg.effective_keybinds(None, None);
    cheatsheet_groups_with_layers(cfg, &layers)
}

pub(crate) fn cheatsheet_groups_with_layers(
    cfg: &thegn_core::config::Config,
    layers: &[thegn_core::config::KeybindConfig],
) -> Vec<HintGroup> {
    use thegn_core::keymap;
    let mut lifecycle = Vec::new();
    let mut nav = Vec::new();
    let mut tools = Vec::new();
    let mut view = Vec::new();
    let mut other = Vec::new();

    for a in keymap::effective_with_keybind_layers(cfg, layers) {
        let Some(chord) = a.chords.first() else {
            continue;
        };
        let row = HintRow {
            chord: chord.to_hint(),
            label: a.menu_label.clone(),
        };
        let bucket = match a.id.as_str() {
            id if id.starts_with("new-")
                || id == "close"
                || id == "close-worktree"
                || id == "quit" =>
            {
                &mut lifecycle
            }
            id if id.starts_with("focus-") || id.ends_with("-tab") || id == "switch-project" => {
                &mut nav
            }
            id if id.starts_with("split-")
                || id.starts_with("toggle-")
                || id == "show-diff"
                || id == "files-drawer" =>
            {
                &mut view
            }
            "lazygit" | "yazi" | "editor" | "palette" | "cheatsheet" => &mut tools,
            _ => &mut other,
        };
        bucket.push(row);
    }

    [
        ("Projects & worktrees", lifecycle),
        ("Navigation", nav),
        ("Panels & layout", view),
        ("Tools", tools),
        ("Other", other),
    ]
    .into_iter()
    .filter(|(_, rows)| !rows.is_empty())
    .map(|(title, rows)| HintGroup {
        title: title.to_string(),
        rows,
    })
    .collect()
}

/// The bottom bar's contextual keybind hints — (chord, label) pairs the
/// statusbar renders as key chips + dim labels: what works right now, given
/// the focused zone (and the panel's view when it owns the keyboard).
/// (Extracted from `run.rs`, kept flat.)
#[cfg(test)]
pub(crate) fn context_hints(
    focus: &crate::focus::FocusState,
    panel_ui: &crate::panel::PanelUi,
    cfg: &thegn_core::config::Config,
) -> Vec<(String, String)> {
    let layers = cfg.effective_keybinds(None, None);
    context_hints_with_layers(focus, panel_ui, cfg, &layers)
}

pub(crate) fn context_hints_with_layers(
    focus: &crate::focus::FocusState,
    panel_ui: &crate::panel::PanelUi,
    cfg: &thegn_core::config::Config,
    layers: &[thegn_core::config::KeybindConfig],
) -> Vec<(String, String)> {
    let mut resolved = thegn_core::keymap::effective_with_keybind_layers(cfg, layers);
    resolved.sort_by_key(|a| std::cmp::Reverse(a.priority));

    let focus_context = match focus.zone {
        // The corner overlay is a PTY zone like the center (keys forward to it).
        crate::focus::Zone::Center | crate::focus::Zone::Corner => {
            thegn_core::keymap::Context::Center
        }
        crate::focus::Zone::Sidebar => thegn_core::keymap::Context::Left,
        crate::focus::Zone::Panel => thegn_core::keymap::Context::Right,
        crate::focus::Zone::Drawer | crate::focus::Zone::Statusbar => {
            thegn_core::keymap::Context::Bottom
        }
        crate::focus::Zone::Masthead => thegn_core::keymap::Context::Top,
    };

    let mut out: Vec<(String, String)> = Vec::new();

    // Zone-local keys lead: these are handled by the focused zone itself, not
    // the keymap registry, so they'd otherwise never appear. Both come from the
    // zone's single-source key table (`panel::section_keys`,
    // `sidebar_keytable`), which is drift-tested against the real dispatch.
    if focus.zone == crate::focus::Zone::Panel {
        out = crate::panel::hints::panel_help_pairs(panel_ui);
    }
    if focus.zone == crate::focus::Zone::Sidebar {
        out = crate::sidebar_help::statusbar_pairs();
    }

    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (_, hint) in &out {
        seen.insert(hint.clone());
    }

    for action in resolved {
        if (action
            .contexts
            .contains(&thegn_core::keymap::Context::Global)
            || action.contexts.contains(&focus_context))
            && !action.hint.is_empty()
            && let Some(chord) = action.chords.first()
            // Claim the hint only once the action can actually be shown: an
            // unbound action must not hide a bound one sharing its hint.
            && seen.insert(action.hint.clone())
        {
            // `to_hint` (hyphenated) — the same rendering the cheatsheet, help
            // page and `thegn keys list` use, so a chord reads the same everywhere.
            out.push((chord.to_hint(), action.hint.clone()));
        }
    }

    if focus.locked {
        return out.into_iter().filter(|(_, hint)| hint == "lock").collect();
    }

    out
}

/// Format a single `Key` for the which-key popup (e.g. `Ctrl-x`, `Space`, `↵`).
pub fn key_hint(key: &Key) -> String {
    let mut parts = Vec::new();
    if key.mods.contains(Modifiers::CTRL) {
        parts.push("Ctrl");
    }
    if key.mods.contains(Modifiers::SUPER) {
        parts.push("Super");
    }
    if key.mods.contains(Modifiers::ALT) {
        parts.push("Alt");
    }
    if key.mods.contains(Modifiers::SHIFT) {
        parts.push("Shift");
    }
    let base = match key.code {
        KeyCode::Char(' ') => "Space".to_string(),
        // A bound control/invisible char (ESC, CSI, ZWSP, RLO…) is shown as its
        // code point: the hint reaches border titles that do not strip C0/C1,
        // so a raw char there would be written to the outer terminal.
        KeyCode::Char(c) => {
            let s = c.to_string();
            if crate::chrome_text::chrome_safe_text(&s) == s.as_str() {
                s
            } else {
                format!("U+{:04X}", c as u32)
            }
        }
        KeyCode::Enter => "↵".to_string(),
        KeyCode::Escape => "Esc".to_string(),
        KeyCode::Tab => "Tab".to_string(),
        KeyCode::Backspace => "⌫".to_string(),
        KeyCode::LeftArrow => "←".to_string(),
        KeyCode::RightArrow => "→".to_string(),
        KeyCode::UpArrow => "↑".to_string(),
        KeyCode::DownArrow => "↓".to_string(),
        other => format!("{other:?}"),
    };
    parts.push(&base);
    parts.join("-")
}

/// A short human label for an action in the which-key popup. `custom` is the
/// host's parsed custom-action list, used to resolve `Action::Custom(idx)` to
/// the action's configured name (e.g. "File: Ready to merge").
fn action_label(
    action: &crate::keymap::Action,
    custom: &[crate::keymap::HostCustomAction],
) -> String {
    use crate::keymap::Action;
    match action {
        Action::SwitchMode(m) => format!("→ {} mode", m.as_str()),
        Action::Custom(idx) => custom
            .get(*idx as usize)
            .map(|a| a.name().to_string())
            .unwrap_or_else(|| "custom action".to_string()),
        other => other.key().replace('-', " "),
    }
}

/// Max rows shown in the filtered list window before scrolling.
const WK_MAX_ROWS: usize = 10;

/// One which-key candidate row: the next `Key` to press (re-fed through
/// `keymap.dispatch` when run from filter mode), its display chord + human
/// label, and the category header it groups under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhichKeyRow {
    pub key: Key,
    pub chord: String,
    pub label: String,
    pub group: String,
}

/// Title-case a bucket key: first char upper, rest lower (`"media"` → `"Media"`).
fn titlecase(s: &str) -> String {
    let mut cs = s.chars();
    match cs.next() {
        None => String::new(),
        Some(f) => {
            let mut out = f.to_uppercase().collect::<String>();
            out.push_str(&cs.as_str().to_lowercase());
            out
        }
    }
}

/// The category header a continuation groups under. `SwitchMode` → "Mode"; a
/// label with a `":"` prefix ("File: Ready to merge") → that prefix ("File");
/// otherwise the first `-`-segment of the action key ("media-next" → "Media").
fn group_of(action: &crate::keymap::Action, label: &str) -> String {
    use crate::keymap::Action;
    if matches!(action, Action::SwitchMode(_)) {
        return "Mode".to_string();
    }
    if let Some((prefix, _)) = label.split_once(':') {
        let p = prefix.trim();
        if !p.is_empty() {
            return titlecase(p);
        }
    }
    match action.key().split_once('-') {
        Some((head, _)) if !head.is_empty() => titlecase(head),
        _ => titlecase(action.key()),
    }
}

/// Build the which-key rows for the live continuations, grouped by category.
/// Rows are stable-sorted by group (original order preserved within a group) so
/// same-group rows are contiguous for header rendering. `custom` resolves
/// `Action::Custom` rows to their configured name (e.g. "File: Ready to merge").
pub fn build_rows(
    continuations: &[(Key, crate::keymap::Action)],
    custom: &[crate::keymap::HostCustomAction],
) -> Vec<WhichKeyRow> {
    let mut rows: Vec<WhichKeyRow> = continuations
        .iter()
        .map(|(k, a)| {
            let label = action_label(a, custom);
            let group = group_of(a, &label);
            WhichKeyRow {
                key: k.clone(),
                chord: key_hint(k),
                label,
                group,
            }
        })
        .collect();
    // Stable: keeps insertion order within each group.
    rows.sort_by(|a, b| a.group.cmp(&b.group));
    rows
}

/// The which-key popup's filter/grep session; `None` on the popup means plain
/// reference mode. Mirrors the command palette's matcher over the current rows.
#[derive(Debug, Clone, Default)]
pub struct WhichKeyFilter {
    pub query: String,
    pub selected: usize,
    pub scroll_offset: usize,
    /// Indices into the popup rows, best-first (or `0..len` when the query is
    /// empty).
    pub matches: Vec<usize>,
}

impl WhichKeyFilter {
    pub fn new(rows: &[WhichKeyRow]) -> Self {
        let mut f = Self::default();
        f.recompute(rows);
        f
    }

    /// Re-rank `matches` for the current query. Empty query = identity list;
    /// otherwise fuzzy-rank over `"{chord} {label}"` so `p` matches the p-row and
    /// "play" matches by word.
    pub fn recompute(&mut self, rows: &[WhichKeyRow]) {
        if self.query.trim().is_empty() {
            self.matches = (0..rows.len()).collect();
        } else {
            let hay: Vec<String> = rows
                .iter()
                .map(|r| format!("{} {}", r.chord, r.label))
                .collect();
            let refs: Vec<&str> = hay.iter().map(String::as_str).collect();
            self.matches = crate::fff_backend::fuzzy_rank(&self.query, &refs)
                .into_iter()
                .map(|(i, _)| i)
                .collect();
        }
        if self.selected >= self.matches.len() {
            self.selected = self.matches.len().saturating_sub(1);
        }
        self.clamp_scroll();
    }

    pub fn push_char(&mut self, c: char, rows: &[WhichKeyRow]) {
        self.query.push(c);
        self.selected = 0;
        self.scroll_offset = 0;
        self.recompute(rows);
    }

    /// Delete one query char. Returns `false` when the query was already empty
    /// (the caller drops filter mode back to the plain popup).
    pub fn backspace(&mut self, rows: &[WhichKeyRow]) -> bool {
        if self.query.pop().is_none() {
            return false;
        }
        self.selected = 0;
        self.scroll_offset = 0;
        self.recompute(rows);
        true
    }

    pub fn move_down(&mut self) {
        if !self.matches.is_empty() {
            self.selected = (self.selected + 1).min(self.matches.len() - 1);
            self.clamp_scroll();
        }
    }

    pub fn move_up(&mut self) {
        self.selected = self.selected.saturating_sub(1);
        self.clamp_scroll();
    }

    /// Keep `selected` inside the visible `[offset, offset + WK_MAX_ROWS)` window.
    fn clamp_scroll(&mut self) {
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + WK_MAX_ROWS {
            self.scroll_offset = self.selected + 1 - WK_MAX_ROWS;
        }
    }

    /// The row index (into the popup rows) the selection points at.
    pub fn selected_row(&self) -> Option<usize> {
        self.matches.get(self.selected).copied()
    }
}

/// The outcome of feeding a key to the open which-key popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhichKeyKey {
    /// Not a popup key — the caller lets it fall through to normal dispatch, so
    /// the pending prefix's single-letter accelerators still run instantly.
    Ignore,
    /// The popup consumed the key (filter edit / navigation); just redraw.
    Redraw,
    /// Dismiss the popup and reset the pending prefix.
    Dismiss,
    /// Run the row at this index (its `Key` is re-fed through `keymap.dispatch`).
    Run(usize),
}

/// Feed a key to the open which-key popup. In plain mode only `/` (open filter)
/// and `Esc` (dismiss) are claimed — every other key is `Ignore`d so the pending
/// prefix's single-letter accelerators keep working. In filter mode, printable
/// chars edit the query, arrows move the selection, `Enter` runs the selection,
/// `Backspace` edits (empty → back to plain), `Esc` returns to plain.
pub fn handle_which_key_key(
    k: &termwiz::input::KeyEvent,
    rows: &[WhichKeyRow],
    filter: &mut Option<WhichKeyFilter>,
) -> WhichKeyKey {
    // SHIFT is fine (uppercase chars); CTRL/ALT/SUPER means it's a real chord.
    let plain_mods = (k.modifiers & !Modifiers::SHIFT) == Modifiers::NONE;
    // A bound `/` continuation wins: it must still run as an accelerator, so
    // plain mode only claims `/` for the filter when the exact incoming key
    // has no continuation row of its own.
    let incoming = Key::modified(k.key, k.modifiers);
    let slash_bound = continuation_binds(rows, &incoming);
    match filter {
        None => match k.key {
            KeyCode::Char('/') if plain_mods && !slash_bound => {
                *filter = Some(WhichKeyFilter::new(rows));
                WhichKeyKey::Redraw
            }
            key if crate::input::is_escape_key(&key) => WhichKeyKey::Dismiss,
            _ => WhichKeyKey::Ignore,
        },
        Some(f) => match k.key {
            KeyCode::Enter => match f.selected_row() {
                Some(idx) => WhichKeyKey::Run(idx),
                None => WhichKeyKey::Redraw,
            },
            KeyCode::UpArrow => {
                f.move_up();
                WhichKeyKey::Redraw
            }
            KeyCode::DownArrow => {
                f.move_down();
                WhichKeyKey::Redraw
            }
            KeyCode::Backspace => {
                if !f.backspace(rows) {
                    *filter = None;
                }
                WhichKeyKey::Redraw
            }
            key if crate::input::is_escape_key(&key) => {
                *filter = None;
                WhichKeyKey::Redraw
            }
            KeyCode::Char(c) if plain_mods => {
                f.push_char(c, rows);
                WhichKeyKey::Redraw
            }
            _ => WhichKeyKey::Ignore,
        },
    }
}

/// Whether the normalized incoming key is bound to one of the popup's
/// continuation rows.
fn continuation_binds(rows: &[WhichKeyRow], key: &Key) -> bool {
    rows.iter().any(|row| &row.key == key)
}

/// Whether an unmodified `/` opens the filter for these rows: false when a
/// continuation row binds the exact unmodified slash key.
pub(crate) fn slash_opens_filter(rows: &[WhichKeyRow]) -> bool {
    !continuation_binds(rows, &Key::char('/'))
}

/// The status-bar text shown while a prefix is pending, omitting the `/ to
/// filter` affordance when an unmodified `/` is a bound continuation.
pub(crate) fn pending_status(mode: crate::keymap::Mode, rows: &[WhichKeyRow]) -> String {
    if slash_opens_filter(rows) {
        format!("{} mode   next key…  (/ to filter)", mode.as_str())
    } else {
        format!("{} mode   next key…", mode.as_str())
    }
}

/// The which-key popup's render input: the human prefix, the candidate rows, and
/// the optional filter session (`None` = plain reference mode).
pub struct WhichKeyView<'a> {
    pub prefix: &'a str,
    pub rows: &'a [WhichKeyRow],
    pub filter: Option<&'a WhichKeyFilter>,
}

/// Draw the which-key popup: a bottom-anchored, bordered card styled with the
/// shared layer/seg toolkit (a sibling of the command palette). Plain mode lists
/// candidates grouped under category headers; filter mode shows a flat,
/// fuzzy-ranked, selectable list behind a query prompt.
pub fn render_which_key(surface: &mut Surface, screen: Rect, view: &WhichKeyView) {
    if view.rows.is_empty() {
        return;
    }
    const COLS: usize = 46;
    let panel = Tok::Slot(S::Panel);
    let rule = Line::Fill {
        ch: '╌',
        fg: Tok::Slot(S::Ghost3),
    };

    // Compose the body as (line, pad_bg) pairs so the box height matches the
    // content exactly and the selected filter row can carry its own tint.
    let mut body: Vec<(Line, Tok)> = Vec::new();
    let chip = |chord: &str| Seg::key(format!(" {chord} "));
    match view.filter {
        // ── Filter/grep mode: prompt + flat ranked, windowed, selectable list.
        Some(f) => {
            let mut prompt = vec![seg(Tok::Slot(S::Accent), "❯ ").bold()];
            if f.query.is_empty() {
                prompt.push(seg(Tok::Slot(S::Ghost3), "filter…"));
            } else {
                prompt.push(seg(Tok::Slot(S::Text), f.query.clone()));
            }
            body.push((Line::segs(prompt), panel));
            body.push((rule.clone(), panel));
            let shown = f.matches.len().min(WK_MAX_ROWS);
            for row in 0..shown {
                let Some(&ri) = f.matches.get(f.scroll_offset + row) else {
                    break;
                };
                let Some(hr) = view.rows.get(ri) else {
                    continue;
                };
                let selected = f.scroll_offset + row == f.selected;
                let pad = if selected { Tok::SelAccent } else { panel };
                let label = if selected {
                    seg(Tok::Slot(S::Text), hr.label.clone()).bold()
                } else {
                    seg(Tok::Slot(S::Dim), hr.label.clone())
                };
                body.push((Line::segs(vec![sp(1), chip(&hr.chord), sp(1), label]), pad));
            }
        }
        // ── Plain reference mode: rows grouped under category headers.
        None => {
            let mut last_group: Option<&str> = None;
            for hr in view.rows {
                if last_group != Some(hr.group.as_str()) {
                    body.push((
                        Line::segs(vec![seg(Tok::Slot(S::Ghost2), hr.group.clone()).bold()]),
                        panel,
                    ));
                    last_group = Some(hr.group.as_str());
                }
                body.push((
                    Line::segs(vec![
                        sp(1),
                        chip(&hr.chord),
                        sp(1),
                        seg(Tok::Slot(S::Dim), hr.label.clone()),
                    ]),
                    panel,
                ));
            }
        }
    }

    // Footer: rule + hint line (+ match count in filter mode).
    body.push((rule, panel));
    let footer = match view.filter {
        Some(f) => Line::split(
            vec![
                seg(Tok::Slot(S::Ghost2), "↑↓"),
                seg(Tok::Slot(S::Ghost), " move  "),
                seg(Tok::Slot(S::Ghost2), "↵"),
                seg(Tok::Slot(S::Ghost), " run  "),
                seg(Tok::Slot(S::Ghost2), "esc"),
                seg(Tok::Slot(S::Ghost), " back"),
            ],
            vec![seg(
                Tok::Slot(S::Ghost3),
                format!("{} matches", f.matches.len()),
            )],
        ),
        // No `↵ run` here: plain mode has no selection, so Enter is not
        // claimed and would fall through to the focused pane. The `/ filter`
        // affordance is omitted when `/` itself is a bound continuation.
        None => {
            let mut footer: Vec<Seg> = Vec::new();
            if slash_opens_filter(view.rows) {
                footer.push(seg(Tok::Slot(S::Ghost2), "/"));
                footer.push(seg(Tok::Slot(S::Ghost), " filter  "));
            }
            footer.push(seg(Tok::Slot(S::Ghost2), "esc"));
            footer.push(seg(Tok::Slot(S::Ghost), " dismiss"));
            Line::segs(footer)
        }
    };
    body.push((footer, panel));

    let filtering = view.filter.is_some();
    let spec = LayerSpec {
        title: format!("{}…", view.prefix),
        badge: Some(" keys ".into()),
        cols: COLS,
        rows: body.len(),
        anchor: Anchor::Bottom,
        dim: false,
        shadow: true,
        bg: panel,
        border: if filtering {
            Tok::Slot(S::Accent)
        } else {
            Tok::Slot(S::Faint)
        },
    };
    let Some(inner) = open_layer(surface, screen, &spec) else {
        return;
    };
    for (i, (line, pad)) in body.iter().enumerate() {
        if i >= inner.rows {
            break;
        }
        seg::draw_line(surface, inner.x, inner.y + i, inner.cols, line, *pad);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cheatsheet_groups_bucket_known_actions() {
        let cfg = thegn_core::config::Config::default();
        let groups = cheatsheet_groups(&cfg);
        assert!(!groups.is_empty(), "registry yields groups");
        let all: Vec<&HintRow> = groups.iter().flat_map(|g| &g.rows).collect();
        // A representative lifecycle action with its chord is present.
        assert!(
            all.iter().any(|r| r.label.contains("worktree")),
            "has a worktree row: {all:?}"
        );
        assert!(all.iter().all(|r| !r.chord.is_empty()));
    }

    #[test]
    fn cheatsheet_uses_workspace_keybind_overrides() {
        let cfg: thegn_core::config::Config = toml::from_str(
            "[workspace.myrepo.keybinds]\nnew-worktree = \"Ctrl Alt w\"\n",
        )
        .unwrap();
        let layers = cfg.effective_keybinds(None, Some("myrepo"));
        let groups = cheatsheet_groups_with_layers(&cfg, &layers);
        let row = groups
            .iter()
            .flat_map(|group| &group.rows)
            .find(|row| row.label.contains("worktree"))
            .expect("worktree binding is listed");
        assert_eq!(row.chord, "Ctrl-Alt-w");
    }

    /// The statusbar strip is supposed to be *contextual*. It only is if the
    /// registry's `Context` tags actually discriminate — when nearly every
    /// action was `Global`, focusing the sidebar showed the same chords as the
    /// center, so a sidebar-specific key had nowhere to appear.
    #[test]
    fn each_zone_gets_a_distinct_hint_set() {
        use crate::focus::{FocusState, Zone};
        let cfg = thegn_core::config::Config::default();
        let panel = crate::panel::PanelUi::default();
        let hints_for = |zone| {
            context_hints(
                &FocusState {
                    zone,
                    ..Default::default()
                },
                &panel,
                &cfg,
            )
        };

        let center = hints_for(Zone::Center);
        let sidebar = hints_for(Zone::Sidebar);
        let panel_hints = hints_for(Zone::Panel);
        assert_ne!(center, sidebar, "sidebar hints must differ from the center");
        assert_ne!(center, panel_hints, "panel hints must differ too");

        // Pane tools are center-only: they say nothing useful while the tree
        // has focus (and `Alt-g` there is the flat/grouped toggle's neighbour,
        // not lazygit).
        let labels =
            |v: &Vec<(String, String)>| v.iter().map(|(_, l)| l.clone()).collect::<Vec<_>>();
        assert!(labels(&center).iter().any(|l| l == "lazygit"));
        assert!(
            !labels(&sidebar).iter().any(|l| l == "lazygit"),
            "center-only hints must not leak into the sidebar: {:?}",
            labels(&sidebar)
        );

        // Truly global affordances still show everywhere.
        for set in [&center, &sidebar, &panel_hints] {
            assert!(
                labels(set).iter().any(|l| l == "menu"),
                "the palette hint is global: {:?}",
                labels(set)
            );
        }
    }

    /// The unbound core-only `close-tab` shares the hint `tabs` with a custom
    /// action bound by the host. It must not claim the hint and hide the
    /// dispatchable binding from the statusbar.
    #[test]
    fn unbound_action_does_not_hide_bound_action_with_same_hint() {
        use crate::focus::{FocusState, Zone};
        let cfg: thegn_core::config::Config = toml::from_str(
            "[[actions]]\nname = \"tabs-jump\"\nkey = \"Ctrl Alt 0\"\nhint = \"tabs\"\nrun = \"true\"\n",
        )
        .unwrap();
        let hints = context_hints(
            &FocusState {
                zone: Zone::Center,
                ..Default::default()
            },
            &crate::panel::PanelUi::default(),
            &cfg,
        );
        assert!(
            hints
                .iter()
                .any(|(chord, label)| label == "tabs" && chord == "Ctrl-Alt-0"),
            "bound custom action hint missing: {hints:?}"
        );
        // The advertised chord is dispatchable by the live host keymap.
        let mut keymap = crate::keymap::default_keymap_for(&cfg, None, None);
        let chord_key = Key::modified(KeyCode::Char('0'), Modifiers::CTRL | Modifiers::ALT);
        assert_eq!(
            keymap.dispatch(crate::keymap::Mode::Normal, chord_key),
            crate::sequence::MatchResult::Matched(crate::keymap::Action::Custom(0)),
        );
    }

    #[test]
    fn key_hint_formats_modifiers_and_specials() {
        assert_eq!(key_hint(&Key::ctrl('x')), "Ctrl-x");
        assert_eq!(key_hint(&Key::char(' ')), "Space");
        assert_eq!(key_hint(&Key::from_code(KeyCode::Enter)), "↵");
        assert_eq!(
            key_hint(&Key::modified(KeyCode::Char('w'), Modifiers::ALT)),
            "Alt-w"
        );
    }

    /// `parse_chord` accepts any single non-whitespace char as a key, so a
    /// config (including an untrusted repo overlay) can bind a C0/C1 control
    /// such as ESC or CSI. Its hint must never carry the raw control: the
    /// which-key title reaches the terminal through `draw_border_title`, which
    /// only strips bidi controls, so a raw ESC/CSI there is escape injection.
    #[test]
    fn key_hint_never_emits_raw_control_characters() {
        for c in [
            '\u{1b}', '\u{9b}', '\u{7}', '\u{7f}', '\u{200b}', '\u{202e}',
        ] {
            let hint = key_hint(&Key::modified(KeyCode::Char(c), Modifiers::CTRL));
            assert!(
                crate::chrome_text::chrome_safe_text(&hint) == hint.as_str(),
                "unsafe char in hint {hint:?}"
            );
            assert_eq!(hint, format!("Ctrl-U+{:04X}", c as u32));
        }
        // Ordinary printable keys keep their literal rendering.
        assert_eq!(key_hint(&Key::char('é')), "é");
    }

    #[test]
    fn which_key_title_from_control_prefix_paints_no_escape() {
        let rows = media_rows();
        let prefix = key_hint(&Key::modified(KeyCode::Char('\u{9b}'), Modifiers::CTRL));
        // `run.rs` builds the which-key prefix with `key_hint(&input_key)`.
        let view = WhichKeyView {
            prefix: &prefix,
            rows: &rows,
            filter: None,
        };
        let mut s = Surface::new(80, 24);
        render_which_key(
            &mut s,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
            &view,
        );
        let text = s.screen_chars_to_string();
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "raw control painted: {text:?}"
        );
        assert!(
            text.contains("Ctrl-U+009B"),
            "escaped prefix shown: {text:?}"
        );
    }

    #[test]
    fn build_rows_maps_chords_and_groups_by_category() {
        let cont = vec![
            (Key::char('m'), crate::keymap::Action::MediaPlayPause),
            (Key::char('n'), crate::keymap::Action::MediaNext),
            (Key::char('p'), crate::keymap::Action::TogglePanel),
        ];
        let rows = build_rows(&cont, &[]);
        assert_eq!(rows.len(), 3);
        // Media rows share a group and stay contiguous (stable sort).
        let media: Vec<&str> = rows
            .iter()
            .filter(|r| r.group == "Media")
            .map(|r| r.chord.as_str())
            .collect();
        assert_eq!(media, vec!["m", "n"]);
        assert!(rows.iter().any(|r| r.group == "Toggle" && r.chord == "p"));
    }

    #[test]
    fn build_rows_resolve_custom_and_group_by_label_prefix() {
        use crate::keymap::{Action, CompositeAction, HostCustomAction};
        let custom = vec![HostCustomAction::Composite {
            name: "File: Ready to merge".to_string(),
            action: CompositeAction::FileWorktree {
                folder: "Ready to merge".to_string(),
            },
        }];
        let rows = build_rows(&[(Key::char('r'), Action::Custom(0))], &custom);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].label, "File: Ready to merge");
        assert_eq!(rows[0].group, "File", "label ':' prefix drives the group");
        assert_eq!(rows[0].key, Key::char('r'), "raw key kept for re-dispatch");
        // Out-of-range custom index falls back to the generic label + group.
        let rows = build_rows(&[(Key::char('x'), Action::Custom(9))], &custom);
        assert_eq!(rows[0].label, "custom action");
        assert_eq!(rows[0].group, "Custom");
    }

    fn media_rows() -> Vec<WhichKeyRow> {
        build_rows(
            &[
                (Key::char('m'), crate::keymap::Action::MediaPlayPause),
                (Key::char('n'), crate::keymap::Action::MediaNext),
            ],
            &[],
        )
    }

    #[test]
    fn filter_narrows_and_maps_back_to_rows() {
        let rows = media_rows();
        let mut f = WhichKeyFilter::new(&rows);
        assert_eq!(f.matches.len(), 2, "empty query = identity");
        for c in "play".chars() {
            f.push_char(c, &rows);
        }
        let idx = f.selected_row().expect("a match for 'play'");
        assert_eq!(rows[idx].label, "media play pause");
        // Backspacing to empty, then once more, signals exit to plain mode.
        for _ in 0..4 {
            assert!(f.backspace(&rows));
        }
        assert!(!f.backspace(&rows));
    }

    fn kev(key: KeyCode) -> termwiz::input::KeyEvent {
        termwiz::input::KeyEvent {
            key,
            modifiers: Modifiers::NONE,
        }
    }

    #[test]
    fn plain_mode_ignores_letters_so_accelerators_survive() {
        let rows = media_rows();
        let mut filter = None;
        // A candidate letter must fall through (Ignore) so the chord still runs.
        assert_eq!(
            handle_which_key_key(&kev(KeyCode::Char('m')), &rows, &mut filter),
            WhichKeyKey::Ignore
        );
        assert!(filter.is_none());
        // Esc dismisses; `/` opens the filter.
        assert_eq!(
            handle_which_key_key(&kev(KeyCode::Escape), &rows, &mut filter),
            WhichKeyKey::Dismiss
        );
        assert_eq!(
            handle_which_key_key(&kev(KeyCode::Char('/')), &rows, &mut filter),
            WhichKeyKey::Redraw
        );
        assert!(filter.is_some());
    }

    /// A sequence bound to `prefix /` must still run: plain mode used to claim
    /// `/` for the filter unconditionally, making that binding unreachable.
    #[test]
    fn plain_mode_lets_a_bound_slash_continuation_through() {
        let rows = build_rows(
            &[
                (Key::char('m'), crate::keymap::Action::MediaPlayPause),
                (Key::char('/'), crate::keymap::Action::MediaNext),
            ],
            &[],
        );
        let mut filter = None;
        assert_eq!(
            handle_which_key_key(&kev(KeyCode::Char('/')), &rows, &mut filter),
            WhichKeyKey::Ignore
        );
        assert!(filter.is_none(), "bound `/` must not open the filter");
    }

    #[test]
    fn plain_mode_matches_slash_continuation_modifiers_exactly() {
        let shifted_slash = Key::modified(KeyCode::Char('/'), Modifiers::SHIFT);
        let shifted_event = termwiz::input::KeyEvent {
            key: KeyCode::Char('/'),
            modifiers: Modifiers::SHIFT,
        };
        // A `Shift-/` continuation must not block the unmodified `/` filter.
        let shifted_rows = build_rows(
            &[
                (Key::char('m'), crate::keymap::Action::MediaPlayPause),
                (shifted_slash.clone(), crate::keymap::Action::MediaNext),
            ],
            &[],
        );
        let mut filter = None;
        assert_eq!(
            handle_which_key_key(&kev(KeyCode::Char('/')), &shifted_rows, &mut filter),
            WhichKeyKey::Redraw
        );
        assert!(filter.is_some(), "unmodified `/` opens the filter");
        // The exact shifted continuation still runs when Shift is held.
        let mut filter = None;
        assert_eq!(
            handle_which_key_key(&shifted_event, &shifted_rows, &mut filter),
            WhichKeyKey::Ignore
        );
        assert!(filter.is_none(), "bound Shift-/ must not open the filter");
        // Conversely, a plain `/` row does not claim a `Shift-/` event.
        let plain_rows = build_rows(
            &[
                (Key::char('m'), crate::keymap::Action::MediaPlayPause),
                (Key::char('/'), crate::keymap::Action::MediaNext),
            ],
            &[],
        );
        let mut filter = None;
        assert_eq!(
            handle_which_key_key(&shifted_event, &plain_rows, &mut filter),
            WhichKeyKey::Redraw
        );
        assert!(filter.is_some(), "shifted slash does not match a plain row");
    }

    #[test]
    fn filter_mode_edits_runs_and_exits() {
        let rows = media_rows();
        let mut filter = Some(WhichKeyFilter::new(&rows));
        // A char edits the query.
        assert_eq!(
            handle_which_key_key(&kev(KeyCode::Char('p')), &rows, &mut filter),
            WhichKeyKey::Redraw
        );
        // Enter runs the selected row.
        assert!(matches!(
            handle_which_key_key(&kev(KeyCode::Enter), &rows, &mut filter),
            WhichKeyKey::Run(_)
        ));
        // Esc drops back to plain mode (not a full dismiss).
        assert_eq!(
            handle_which_key_key(&kev(KeyCode::Escape), &rows, &mut filter),
            WhichKeyKey::Redraw
        );
        assert!(filter.is_none());
    }

    #[test]
    fn render_which_key_plain_shows_prefix_group_and_hints() {
        let rows = media_rows();
        let view = WhichKeyView {
            prefix: "Alt-m",
            rows: &rows,
            filter: None,
        };
        let mut s = Surface::new(80, 24);
        render_which_key(
            &mut s,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
            &view,
        );
        let text = s.screen_chars_to_string();
        assert!(text.contains("Alt-m"), "prefix shown: {text:?}");
        assert!(text.contains("Media"), "group header shown");
        assert!(text.contains("media play pause"), "label shown");
        assert!(text.contains("keys"), "badge shown");
        assert!(text.contains("filter"), "footer hint shown");
        // Plain mode has no selection and does not claim Enter (it falls
        // through to the pane), so the footer must not advertise `↵ run`.
        assert!(
            !text.contains('↵'),
            "plain footer must not offer ↵: {text:?}"
        );
    }

    #[test]
    fn plain_popup_and_pending_status_drop_filter_hint_when_slash_is_bound() {
        let free_rows = media_rows();
        let bound_rows = build_rows(
            &[
                (Key::char('m'), crate::keymap::Action::MediaPlayPause),
                (Key::char('/'), crate::keymap::Action::MediaNext),
            ],
            &[],
        );
        let render = |rows: &[WhichKeyRow]| {
            let view = WhichKeyView {
                prefix: "Alt-m",
                rows,
                filter: None,
            };
            let mut s = Surface::new(80, 24);
            render_which_key(
                &mut s,
                Rect {
                    x: 0,
                    y: 0,
                    cols: 80,
                    rows: 24,
                },
                &view,
            );
            s.screen_chars_to_string()
        };

        let free = render(&free_rows);
        assert!(free.contains("/ filter"), "free `/` advertised: {free:?}");
        let bound = render(&bound_rows);
        assert!(
            !bound.contains("filter"),
            "bound `/` must not be advertised as filter: {bound:?}"
        );
        assert!(bound.contains("dismiss"), "esc still advertised: {bound:?}");

        let mode = crate::keymap::Mode::Normal;
        assert!(
            pending_status(mode, &free_rows).contains("(/ to filter)"),
            "free `/` shown in pending status"
        );
        assert!(
            !pending_status(mode, &bound_rows).contains("filter"),
            "bound `/` omitted from pending status"
        );

        // Reproduce the configured `Alt m /` continuation from the live keymap.
        let cfg: thegn_core::config::Config =
            toml::from_str("[keybinds]\nmedia-next = \"Alt m /\"\n").unwrap();
        let mut keymap = crate::keymap::default_keymap_for(&cfg, None, None);
        let pending_key = Key::modified(KeyCode::Char('m'), Modifiers::ALT);
        assert_eq!(
            keymap.dispatch(mode, pending_key),
            crate::sequence::MatchResult::Pending
        );
        let configured = build_rows(&keymap.pending_continuations(mode), keymap.custom_actions());
        assert!(
            configured.iter().any(|r| r.key == Key::char('/')),
            "configured `/` continuation is listed"
        );
        assert!(
            !pending_status(mode, &configured).contains("filter"),
            "configured `/` continuation hides the pending filter hint"
        );
    }

    #[test]
    fn render_which_key_filter_shows_query_and_count() {
        let rows = media_rows();
        let mut f = WhichKeyFilter::new(&rows);
        for c in "play".chars() {
            f.push_char(c, &rows);
        }
        let view = WhichKeyView {
            prefix: "Alt-m",
            rows: &rows,
            filter: Some(&f),
        };
        let mut s = Surface::new(80, 24);
        render_which_key(
            &mut s,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
            &view,
        );
        let text = s.screen_chars_to_string();
        assert!(text.contains("play"), "query echoed: {text:?}");
        assert!(text.contains("matches"), "match count shown");
    }
}
