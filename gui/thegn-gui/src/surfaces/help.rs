//! The help overlay's state: the contents, the search, the page and where the
//! reader is in it.
//!
//! The pages are the TUI's own (`docs/help/*.md`, see [`super::help_pages`]),
//! plus the keybindings page, which is generated from the keymap in force. The
//! authored pages name the TUI's chords, so [`swap_chords`] rewrites those to
//! the keymap in force as a page is read. The state is pure: keys and clicks
//! change it and return what the app must do (nothing, or open a link).
//! Painting reads it; the one thing the painter writes back is the page's
//! measured height and its links' and matches' positions ([`PageMetrics`]),
//! which only a text system can know and which scrolling needs to clamp
//! against.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::sync::{Arc, Mutex, PoisonError};

use thegn_gfx::pacing::Instant;
use thegn_term::input::Key;

use super::help_pages::{self, body};
use super::keys::OKey;
use super::markdown::{self, Block, Target};
use crate::actions::chord::{self, ChordKey, Step};
use crate::actions::help::HelpGroup;
use crate::actions::keymap::{Ctx, Ctxs, Feed, Query, SeqState};
use crate::actions::{Keymap, UiAction, fuzzy, tui};
use crate::ui::text_input::{Edit, TextInput};

/// Where keys go.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Focus {
    /// The contents (or the search results).
    List,
    /// The page.
    Page,
}

/// What a page is made of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// An authored page: its index in [`help_pages::index`].
    Doc(usize),
    /// The keybindings, generated from the keymap.
    Keys,
    /// The configuration reference, which only the host can generate.
    Config,
}

/// One entry of the contents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatPage {
    /// Page id (what links name).
    pub id: String,
    /// Title.
    pub title: String,
    /// Nesting depth.
    pub depth: u8,
    /// Where its text comes from.
    pub source: Source,
}

/// A search hit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// Index into the contents.
    pub page: usize,
    /// The page title.
    pub title: String,
    /// The first matching line of the body, when the title did not match.
    pub excerpt: Option<String>,
}

/// What painting learned about the page that state cannot know.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Measured {
    /// The page (index into the contents) this was measured for: a measurement
    /// of another page (the one shown before a link was followed) is not used.
    pub page: usize,
    /// Height of the whole laid-out page (physical px).
    pub content_h: f32,
    /// Height of the viewport it was laid out for.
    pub viewport_h: f32,
    /// Each link's top (page coordinates) and target, in reading order.
    pub links: Vec<(f32, Target)>,
    /// Top of each line that contains the search text.
    pub match_ys: Vec<f32>,
}

/// The painter's write-back slot.
#[derive(Clone, Debug, Default)]
pub struct PageMetrics(Arc<Mutex<Measured>>);

impl PageMetrics {
    /// A copy of what was last measured.
    pub fn get(&self) -> Measured {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Record a measurement.
    pub fn set(&self, m: Measured) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = m;
    }
}

/// What the app must do after a key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Out {
    /// Nothing more.
    None,
    /// Close the overlay.
    Close,
    /// Open this address (the app vets it first).
    OpenUrl(String),
    /// Text for the system clipboard (a copy or cut in the query).
    Clipboard(String),
    /// Ask the shell for the clipboard (paste).
    Paste,
}

/// The help overlay.
#[derive(Clone, Debug)]
pub struct HelpState {
    /// The contents.
    pub cat: Vec<CatPage>,
    /// The search query.
    pub input: TextInput,
    /// Where keys go.
    pub focus: Focus,
    /// Search results while the query is not empty.
    pub results: Option<Vec<Found>>,
    /// The selected row of the visible list.
    pub sel: usize,
    /// The first visible row of the list.
    pub top: usize,
    /// The page shown (index into `cat`).
    pub page: usize,
    /// Its parsed blocks.
    pub blocks: Arc<Vec<Block>>,
    /// Scroll offset into the page (physical px).
    pub scroll: f32,
    /// The selected link of the page.
    pub link: Option<usize>,
    /// Pages left behind, newest last.
    pub back: Vec<(usize, f32)>,
    /// Pages undone with back.
    pub fwd: Vec<(usize, f32)>,
    /// The generated keybindings page.
    pub keys_md: Arc<String>,
    /// What the authored pages' chords read as under the keymap in force.
    pub chords: Arc<Vec<ChordSwap>>,
    /// Scroll to the first match once the page has been measured.
    pub want_match: bool,
    /// Which match [`OKey::Enter`] in the page jumps to next.
    pub match_next: usize,
    /// What painting measured.
    pub metrics: PageMetrics,
    /// Bumps on every change the painter must see.
    pub rev: u64,
    /// The rest of the pages are being fetched (a browser build embeds only a
    /// core); the header says so.
    pub loading: bool,
    /// The page the help was opened for, which the core may not hold: the
    /// first refresh goes there if the reader has not moved on.
    pub pending_page: Option<String>,
}

const CONFIG_STUB: &str = "# Configuration reference\n\nThe reference of every configuration key is generated by the host from its example config, so it is not part of this client.\n\nOpen the help in the terminal UI (F1 in a `thegn` session) to read it, or see `config/config.toml.example` in the repository.\n";

/// The keybindings page's markdown, from the help model of the keymap.
pub fn keys_markdown(groups: &[HelpGroup]) -> String {
    let mut s = String::from(
        "# Keybindings\n\nThis client's resolved bindings, with your `[keybinds]` applied. A `*` marks a chord a terminal program keeps while an interactive pane has focus: turn on \"App keys first\" in the settings to take them back. The same table is browsable with its conflicts in the keymap viewer.\n",
    );
    for g in groups {
        s.push_str(&format!(
            "\n## {}\n\n| Action | Keys |\n|---|---|\n",
            g.title
        ));
        for e in &g.entries {
            let keys: Vec<String> = e
                .keys
                .iter()
                .map(|k| {
                    format!(
                        "{}{}{}",
                        k.label.replace('|', "Pipe"),
                        if k.yields { "*" } else { "" },
                        if k.user { " (yours)" } else { "" }
                    )
                })
                .collect();
            s.push_str(&format!(
                "| {} | {} |\n",
                e.label.replace('|', "/"),
                keys.join(" · ")
            ));
        }
    }
    s
}

/// A TUI chord the authored pages may name, and what this client shows instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChordSwap {
    /// The TUI chord, parsed.
    pub steps: Vec<Step>,
    /// The action it runs in the TUI.
    pub id: &'static str,
    /// The markdown shown in its place.
    pub show: String,
}

/// What typing `seq` in `ctx` runs, if it runs something at its last key and
/// not before.
fn fire(km: &Keymap, seq: &[Step], ctx: Ctx) -> Option<UiAction> {
    let mut st = SeqState::default();
    let now = Instant::now();
    for (i, step) in seq.iter().enumerate() {
        let c = match step {
            Step::Leader => km.leader,
            Step::Chord(c) => *c,
        };
        let key = match c.key {
            ChordKey::Char(ch) => Key::Char(ch),
            ChordKey::Key(k) => k,
        };
        let q = Query { ctx, locked: false };
        match km.feed(&mut st, key, c.mods, q, now) {
            Feed::Action(action) => return (i + 1 == seq.len()).then_some(action),
            Feed::Pending => {}
            Feed::Aborted | Feed::Pass => return None,
        }
    }
    None
}

/// The label of the binding to name for `action`: the one that runs it in the
/// most places, the first of those in table order. A binding another one
/// shadows (its first key already runs something else) runs it nowhere.
fn working_label(km: &Keymap, action: &UiAction) -> Option<String> {
    km.bindings()
        .iter()
        .filter(|b| b.mode.is_none() && b.action == *action)
        .map(|b| {
            let places = Ctxs::GLOBAL
                .list()
                .into_iter()
                .filter(|ctx| fire(km, &b.seq, *ctx).as_ref() == Some(action))
                .count();
            (places, b)
        })
        .filter(|(places, _)| *places > 0)
        .min_by_key(|(places, _)| Reverse(*places))
        .map(|(_, b)| b.label(&km.leader))
}

/// `label` as inline code. The markdown subset has no escapes, so the two
/// characters that would end the span or its table cell are spelled out.
fn code(label: &str) -> String {
    let label = label.replace('`', "Backtick").replace('|', "Pipe");
    format!("`{label}`")
}

/// The steps of a chord as the pages write it: the TUI's grammar, with each
/// modifier joined by `-` whatever the key is (`Alt-/`, `Ctrl-Alt--`), where
/// the grammar itself splits only before a letter or digit.
fn authored_steps(span: &str) -> Option<Vec<Step>> {
    let mut spec = String::new();
    let mut rest = span;
    while let Some((modifier, key)) = rest.split_once('-')
        && matches!(modifier, "Ctrl" | "Alt" | "Shift" | "Super")
        && !key.is_empty()
    {
        spec.push_str(modifier);
        spec.push(' ');
        rest = key;
    }
    spec.push_str(rest);
    chord::parse(&spec).ok()
}

/// The swaps for keymap `km`: each TUI default chord to a binding that runs
/// the same action in this client, to the action's name marked `(palette)`
/// when none does, or to its id marked `(terminal UI only)` when this client
/// lacks the action.
///
/// Of the TUI's unmodified keys only `F1` is taken: the pages use the others
/// (`PageUp`, `F2`…) for keys local to one surface, not for the global action.
pub fn chord_swaps(km: &Keymap) -> Vec<ChordSwap> {
    // A chord that yields to a terminal program is still the action's chord.
    let mut km = km.clone();
    km.app_first = true;
    tui::default_chords()
        .filter_map(|(spec, id)| {
            let steps = chord::parse(spec).ok()?;
            let bare = matches!(steps.as_slice(), [Step::Chord(c)] if c.mods.is_empty());
            if bare && id != "help" {
                return None;
            }
            let show = match UiAction::from_id(id) {
                Some(action) => match working_label(&km, &action) {
                    Some(label) => code(&label),
                    None => format!("{} (palette)", code(&action.label())),
                },
                None => format!("{} (terminal UI only)", code(id)),
            };
            Some(ChordSwap { steps, id, show })
        })
        .collect()
}

/// `md` with every inline-code span that spells one of `swaps`' chords replaced
/// by its [`ChordSwap::show`]. Fenced code blocks are left alone, and so is a
/// span followed by " means": that is a page explaining the notation itself.
/// Only the TUI's spelling (`Alt-w`, `Alt w`) names a global action; the pages
/// write `Alt+w` for a key local to one surface, or for the key press itself.
/// `Ctrl-C` is the terminal's notation for Ctrl and `c`, not the grammar's
/// Ctrl+Shift+C, so it is left alone too.
pub fn swap_chords<'a>(md: &'a str, swaps: &[ChordSwap]) -> Cow<'a, str> {
    let mut out = String::new();
    // How much of `md` is in `out`, and where the text being gathered starts.
    let (mut done, mut start, mut at) = (0, 0, 0);
    let mut fenced = false;
    // A span may wrap over a line break but not over a blank line or a fence,
    // so the text between those is scanned as one piece.
    for line in md.split_inclusive('\n') {
        let t = line.trim();
        let fence = t.starts_with("```") || t.starts_with("~~~");
        let end = at + line.len();
        if fence || t.is_empty() {
            if !fenced {
                swap_spans(md, start..at, swaps, &mut out, &mut done);
            }
            fenced ^= fence;
            start = end;
        }
        at = end;
    }
    if !fenced {
        swap_spans(md, start..at, swaps, &mut out, &mut done);
    }
    if done == 0 {
        return Cow::Borrowed(md);
    }
    out.push_str(&md[done..]);
    Cow::Owned(out)
}

/// [`swap_chords`] for the unfenced `piece` of `md`: appends to `out` up to the
/// end of the last span replaced, and moves `done` there.
fn swap_spans(
    md: &str,
    piece: std::ops::Range<usize>,
    swaps: &[ChordSwap],
    out: &mut String,
    done: &mut usize,
) {
    let text = &md[..piece.end];
    let ticks = |from: usize| text[from..].bytes().take_while(|b| *b == b'`').count();
    let mut i = piece.start;
    while let Some(open) = text[i..].find('`').map(|n| i + n) {
        let n = ticks(open);
        let from = open + n;
        // The span closes at the next run of as many backticks.
        let mut to = from;
        let close = loop {
            let Some(c) = text[to..].find('`').map(|k| to + k) else {
                break None;
            };
            let run = ticks(c);
            if run == n {
                break Some(c);
            }
            to = c + run;
        };
        let Some(close) = close else {
            i = from;
            continue;
        };
        i = close + n;
        let span = text[from..close].trim();
        let control = span
            .strip_prefix("Ctrl-")
            .is_some_and(|k| k.len() == 1 && k.as_bytes()[0].is_ascii_uppercase());
        // No chord is spelled this long: skip parsing the commands and paths.
        // Two backticks quote a chord that holds one (Alt and the backtick).
        if n > 2 || span.len() > 32 || control || text[i..].starts_with(" means") {
            continue;
        }
        if let Some(steps) = authored_steps(span)
            && let Some(swap) = swaps.iter().find(|s| s.steps == steps)
        {
            out.push_str(&md[*done..open]);
            out.push_str(&swap.show);
            *done = i;
        }
    }
}

fn catalog() -> Vec<CatPage> {
    catalog_of(help_pages::index())
}

fn catalog_of(idx: &help_pages::Index) -> Vec<CatPage> {
    let mut cat: Vec<CatPage> = idx
        .pages
        .iter()
        .enumerate()
        .map(|(i, p)| CatPage {
            id: p.meta.id.clone(),
            title: p.meta.title.clone(),
            depth: p.depth,
            source: Source::Doc(i),
        })
        .collect();
    // The generated pages: the keybindings right after the welcome page.
    let at = usize::from(!cat.is_empty());
    cat.insert(
        at,
        CatPage {
            id: "keybindings".into(),
            title: "Keybindings".into(),
            depth: 0,
            source: Source::Keys,
        },
    );
    cat.push(CatPage {
        id: "config-reference".into(),
        title: "Configuration reference".into(),
        depth: 1,
        source: Source::Config,
    });
    cat
}

impl HelpState {
    /// The help opened at page `id` (the welcome page when `None` or unknown),
    /// with the keybindings page generated from `km`.
    pub fn open(km: &Keymap, id: Option<&str>) -> Self {
        let chords = Arc::new(chord_swaps(km));
        let cat = catalog();
        let keys_md = Arc::new(keys_markdown(&crate::actions::help::help(km)));
        let page = id
            .and_then(|id| cat.iter().position(|p| p.id == id))
            .unwrap_or(0);
        // A page the pages in hand do not have yet: asked for, so remembered.
        let pending_page = id
            .filter(|id| cat.iter().all(|p| p.id != *id))
            .map(str::to_owned);
        let mut s = Self {
            cat,
            input: TextInput::new(),
            focus: Focus::List,
            results: None,
            sel: page,
            top: 0,
            page,
            blocks: Arc::new(Vec::new()),
            scroll: 0.0,
            link: None,
            back: Vec::new(),
            fwd: Vec::new(),
            keys_md,
            chords,
            want_match: false,
            match_next: 0,
            metrics: PageMetrics::default(),
            rev: 0,
            loading: false,
            pending_page,
        };
        s.load(page);
        s
    }

    /// The rest of the pages are on their way: say so (the page the help was
    /// asked to open at, if the core lacks it, is remembered by [`Self::open`]).
    pub fn begin_loading(&mut self) {
        self.loading = true;
        self.rev += 1;
    }

    /// The fetch failed: the pages in hand stay, and the header stops waiting.
    pub fn load_failed(&mut self) {
        self.loading = false;
        self.pending_page = None;
        self.rev += 1;
    }

    /// The pages in force changed (the rest arrived).
    pub fn refresh(&mut self) {
        self.refresh_with(help_pages::index());
    }

    /// [`Self::refresh`] over `index`: the contents are rebuilt, the page and
    /// the history keep their place by id, and a reader still on the welcome
    /// page is taken to the page the help was opened for.
    pub fn refresh_with(&mut self, index: &help_pages::Index) {
        let old: Vec<String> = self.cat.iter().map(|p| p.id.clone()).collect();
        let wanted = self.pending_page.take();
        let still_on_welcome = self.page == 0 && self.back.is_empty();
        self.cat = catalog_of(index);
        let at = |cat: &[CatPage], id: &str| cat.iter().position(|p| p.id == id);
        let here = old.get(self.page).cloned();
        let id = if still_on_welcome {
            wanted.or(here)
        } else {
            here
        };
        let page = id.and_then(|id| at(&self.cat, &id)).unwrap_or(0);
        let cat = &self.cat;
        let remap = |list: &mut Vec<(usize, f32)>| {
            list.retain_mut(|(i, _)| match old.get(*i).and_then(|id| at(cat, id)) {
                Some(n) => {
                    *i = n;
                    true
                }
                None => false,
            });
        };
        remap(&mut self.back);
        remap(&mut self.fwd);
        self.loading = false;
        let moved = old.get(self.page).and_then(|id| at(&self.cat, id)) != Some(page);
        self.load(page);
        if moved {
            self.scroll = 0.0;
        }
        self.refresh_results();
        if self.results.is_none() {
            self.sel = page;
        }
        self.rev += 1;
    }

    fn text_of(&self, page: usize) -> Cow<'_, str> {
        match self.cat.get(page).map(|p| p.source) {
            Some(Source::Doc(i)) => swap_chords(body(i), &self.chords),
            Some(Source::Keys) => Cow::Borrowed(self.keys_md.as_str()),
            Some(Source::Config) => Cow::Borrowed(CONFIG_STUB),
            None => Cow::Borrowed(""),
        }
    }

    fn load(&mut self, page: usize) {
        self.page = page.min(self.cat.len().saturating_sub(1));
        self.blocks = Arc::new(markdown::parse(&self.text_of(self.page)));
        self.link = None;
        self.rev += 1;
    }

    /// What painting last measured, when it was for the page shown now.
    pub fn measured(&self) -> Measured {
        let m = self.metrics.get();
        if m.page == self.page {
            m
        } else {
            Measured::default()
        }
    }

    /// The query text.
    pub fn query(&self) -> &str {
        self.input.text()
    }

    /// Rows of the visible list: the contents, or the search results.
    pub fn list_len(&self) -> usize {
        self.results.as_ref().map_or(self.cat.len(), Vec::len)
    }

    /// The page the visible row `i` stands for.
    pub fn page_of_row(&self, i: usize) -> Option<usize> {
        match &self.results {
            Some(r) => r.get(i).map(|f| f.page),
            None => (i < self.cat.len()).then_some(i),
        }
    }

    /// Show page `page`, remembering where we were (`remember`).
    pub fn goto(&mut self, page: usize, remember: bool) {
        if page >= self.cat.len() {
            return;
        }
        if remember && page != self.page {
            self.back.push((self.page, self.scroll));
            self.fwd.clear();
        }
        self.load(page);
        self.scroll = 0.0;
        // Keep the contents in step with the page, unless a search is showing.
        if self.results.is_none() {
            self.sel = page;
        }
    }

    /// Back to the previous page.
    pub fn go_back(&mut self) {
        if let Some((p, y)) = self.back.pop() {
            self.fwd.push((self.page, self.scroll));
            self.goto(p, false);
            self.scroll = y;
        }
    }

    /// Forward again.
    pub fn go_forward(&mut self) {
        if let Some((p, y)) = self.fwd.pop() {
            self.back.push((self.page, self.scroll));
            self.goto(p, false);
            self.scroll = y;
        }
    }

    /// The links of the shown page, in reading order.
    pub fn link_count(&self) -> usize {
        self.measured().links.len()
    }

    /// Follow a link's target.
    pub fn follow(&mut self, target: &Target) -> Out {
        match target {
            Target::Page(id) => {
                // The host's `actions` reference is the keybindings page here.
                let id = if id == "actions" {
                    "keybindings"
                } else {
                    id.as_str()
                };
                if let Some(p) = self.cat.iter().position(|c| c.id == id) {
                    self.goto(p, true);
                }
                Out::None
            }
            Target::Url(u) => Out::OpenUrl(u.clone()),
        }
    }

    /// The most the page can scroll, from the last measurement.
    pub fn max_scroll(&self) -> f32 {
        let m = self.measured();
        (m.content_h - m.viewport_h).max(0.0)
    }

    /// Scroll by `px` (positive is down), clamped to the page.
    pub fn scroll_by(&mut self, px: f32) {
        self.scroll = (self.scroll + px).clamp(0.0, self.max_scroll());
        self.rev += 1;
    }

    /// Scroll to the top (`false`) or the bottom (`true`).
    pub fn scroll_edge(&mut self, bottom: bool) {
        self.scroll = if bottom { self.max_scroll() } else { 0.0 };
        self.rev += 1;
    }

    /// Select the next (or previous) link, wrapping, and scroll it into view.
    pub fn cycle_link(&mut self, forward: bool) {
        let m = self.measured();
        let n = m.links.len();
        if n == 0 {
            self.link = None;
            return;
        }
        let next = match (self.link, forward) {
            (None, true) => 0,
            (None, false) => n - 1,
            (Some(i), true) => (i + 1) % n,
            (Some(i), false) => (i + n - 1) % n,
        };
        self.link = Some(next);
        let y = m.links[next].0;
        if y < self.scroll || y > self.scroll + m.viewport_h * 0.8 {
            self.scroll =
                (y - m.viewport_h * 0.25).clamp(0.0, (m.content_h - m.viewport_h).max(0.0));
        }
        self.rev += 1;
    }

    /// Keep the list's selected row visible in a window of `rows` rows.
    pub fn keep_visible(&mut self, rows: usize) {
        let rows = rows.max(1);
        if self.sel < self.top {
            self.top = self.sel;
        } else if self.sel >= self.top + rows {
            self.top = self.sel + 1 - rows;
        }
        self.top = self.top.min(self.list_len().saturating_sub(rows));
        self.rev += 1;
    }

    /// Move the list selection by `delta`, clamped.
    pub fn move_sel(&mut self, delta: isize, rows: usize) {
        let n = self.list_len();
        if n == 0 {
            return;
        }
        self.sel = (self.sel as isize + delta).clamp(0, n as isize - 1) as usize;
        self.keep_visible(rows);
    }

    /// Open the selected row (a page of the contents, or a result).
    pub fn open_selected(&mut self) {
        if let Some(p) = self.page_of_row(self.sel) {
            let from_search = self.results.is_some();
            self.goto(p, true);
            self.focus = Focus::Page;
            self.want_match = from_search;
            self.match_next = 0;
        }
    }

    /// Apply an edit to the query and refresh the results when it changed.
    fn edit(&mut self, e: Edit) -> Out {
        let out = self.input.apply(e);
        if out.changed {
            self.refresh_results();
        }
        self.rev += 1;
        out.clipboard.map_or(Out::None, Out::Clipboard)
    }

    /// Insert pasted or committed text into the query.
    pub fn insert(&mut self, text: &str) {
        self.edit(Edit::Insert(text.to_string()));
    }

    /// Paste clipboard text into the query.
    pub fn paste(&mut self, text: &str) {
        self.edit(Edit::Paste(text.to_string()));
    }

    fn refresh_results(&mut self) {
        let q = self.input.text().trim().to_string();
        self.results = (!q.is_empty()).then(|| self.search(&q));
        self.sel = if self.results.is_some() { 0 } else { self.page };
        self.top = 0;
        if self.results.is_some() {
            self.focus = Focus::List;
        }
    }

    /// Pages matching `query`: titles by fuzzy match first, then bodies by
    /// case-insensitive substring (with the first matching line as the
    /// excerpt).
    pub fn search(&self, query: &str) -> Vec<Found> {
        let needle = query.to_lowercase();
        let mut hits: Vec<(i32, Found)> = Vec::new();
        for (i, p) in self.cat.iter().enumerate() {
            if let Some(score) = fuzzy(query, &p.title) {
                hits.push((
                    1000 + score,
                    Found {
                        page: i,
                        title: p.title.clone(),
                        excerpt: None,
                    },
                ));
                continue;
            }
            let text = self.text_of(i);
            if let Some(line) = text.lines().find(|l| l.to_lowercase().contains(&needle)) {
                let line = line
                    .trim()
                    .trim_start_matches(['#', '-', '*', '>', '|', ' ']);
                let excerpt: String = line.chars().take(120).collect();
                hits.push((
                    0,
                    Found {
                        page: i,
                        title: p.title.clone(),
                        excerpt: Some(excerpt),
                    },
                ));
            }
        }
        hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.page.cmp(&b.1.page)));
        hits.into_iter().take(60).map(|(_, f)| f).collect()
    }

    /// Fold what painting measured back into the state: clamp the scroll to
    /// the page, and jump to the first search match when one was asked for.
    /// Returns whether anything moved (a repaint is due).
    pub fn sync(&mut self) -> bool {
        let m = self.measured();
        let max = (m.content_h - m.viewport_h).max(0.0);
        let mut moved = false;
        if self.scroll > max {
            self.scroll = max;
            moved = true;
        }
        if self.want_match && m.content_h > 0.0 {
            self.want_match = false;
            if let Some(y) = m.match_ys.first() {
                self.scroll = (y - m.viewport_h * 0.15).clamp(0.0, max);
                moved = true;
            }
        }
        if moved {
            self.rev += 1;
        }
        moved
    }

    /// Jump to the next search match on the page, wrapping.
    fn next_match(&mut self) {
        let m = self.measured();
        if m.match_ys.is_empty() {
            return;
        }
        self.match_next %= m.match_ys.len();
        let y = m.match_ys[self.match_next];
        self.match_next += 1;
        self.scroll = (y - m.viewport_h * 0.15).clamp(0.0, (m.content_h - m.viewport_h).max(0.0));
        self.rev += 1;
    }

    /// One key. `rows` is how many list rows are visible.
    pub fn key(&mut self, k: OKey, rows: usize) -> Out {
        let page_px = self.measured().viewport_h.max(1.0);
        let enter = k == OKey::Enter;
        match (self.focus, k) {
            (_, OKey::Close) => {
                if self.focus == Focus::Page && self.input.text().is_empty() {
                    self.focus = Focus::List;
                    self.rev += 1;
                    Out::None
                } else if !self.input.text().is_empty() {
                    self.input.set_text("");
                    self.refresh_results();
                    self.rev += 1;
                    Out::None
                } else {
                    Out::Close
                }
            }
            (_, OKey::Back) => {
                self.go_back();
                Out::None
            }
            (_, OKey::Forward) => {
                self.go_forward();
                Out::None
            }
            (_, OKey::Paste) => Out::Paste,
            (Focus::List, OKey::Up) => {
                self.move_sel(-1, rows);
                Out::None
            }
            (Focus::List, OKey::Down) => {
                self.move_sel(1, rows);
                Out::None
            }
            (Focus::List, OKey::PageUp) => {
                self.move_sel(-(rows as isize), rows);
                Out::None
            }
            (Focus::List, OKey::PageDown) => {
                self.move_sel(rows as isize, rows);
                Out::None
            }
            (Focus::List, OKey::Top) => {
                self.sel = 0;
                self.keep_visible(rows);
                Out::None
            }
            (Focus::List, OKey::Bottom) => {
                self.sel = self.list_len().saturating_sub(1);
                self.keep_visible(rows);
                Out::None
            }
            (Focus::List, OKey::Enter | OKey::Right) if enter || self.input.text().is_empty() => {
                self.open_selected();
                Out::None
            }
            (Focus::List, OKey::Tab | OKey::BackTab) => {
                self.focus = Focus::Page;
                self.rev += 1;
                Out::None
            }
            (Focus::Page, OKey::Tab) => {
                self.cycle_link(true);
                Out::None
            }
            (Focus::Page, OKey::BackTab) => {
                self.cycle_link(false);
                Out::None
            }
            (Focus::Page, OKey::Up) => {
                self.scroll_by(-page_px / 8.0);
                Out::None
            }
            (Focus::Page, OKey::Down) => {
                self.scroll_by(page_px / 8.0);
                Out::None
            }
            (Focus::Page, OKey::PageUp) => {
                self.scroll_by(-page_px * 0.9);
                Out::None
            }
            (Focus::Page, OKey::PageDown | OKey::Space) => {
                self.scroll_by(page_px * 0.9);
                Out::None
            }
            (Focus::Page, OKey::Top) => {
                self.scroll_edge(false);
                Out::None
            }
            (Focus::Page, OKey::Bottom) => {
                self.scroll_edge(true);
                Out::None
            }
            (Focus::Page, OKey::Left) if self.input.text().is_empty() => {
                self.focus = Focus::List;
                self.rev += 1;
                Out::None
            }
            (Focus::Page, OKey::Enter) => {
                let target = self
                    .link
                    .and_then(|i| self.measured().links.get(i).map(|l| l.1.clone()));
                match target {
                    Some(t) => self.follow(&t),
                    None => {
                        self.next_match();
                        Out::None
                    }
                }
            }
            (_, OKey::Space) => self.edit(Edit::Insert(" ".into())),
            (_, OKey::Edit(e)) => self.edit(e),
            (_, OKey::Left) => self.edit(Edit::Left {
                word: false,
                extend: false,
            }),
            (_, OKey::Right) => self.edit(Edit::Right {
                word: false,
                extend: false,
            }),
            _ => Out::None,
        }
    }

    /// Hash everything the painter shows.
    pub fn hash_into(&self, h: &mut crate::ui::hash::InputHasher) {
        h.put(&self.rev)
            .put(&self.focus)
            .put(&self.sel)
            .put(&self.top)
            .put(&self.page)
            .put(&self.link);
        h.f32(self.scroll)
            .put(&self.input.text())
            .put(&self.input.caret())
            .put(&self.input.selection());
        h.put(&self.back.len())
            .put(&self.fwd.len())
            .put(&self.loading)
            .put(&self.cat.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CORE_ONLY: &[&str] = &["---\nid: index\ntitle: Welcome\norder: 0\n---\nhi"];
    const FULL: &[&str] = &[
        "---\nid: index\ntitle: Welcome\norder: 0\n---\nhi",
        "---\nid: sidebar\ntitle: Sidebar\norder: 2\n---\nthe sidebar",
        "---\nid: panel\ntitle: Panel\norder: 3\n---\nthe panel",
    ];

    #[test]
    fn the_rest_of_the_pages_arriving_takes_the_help_to_the_page_it_was_opened_for() {
        let mut h = open();
        // A help opened with only the core: the page asked for is not there yet.
        h.cat = catalog_of(&help_pages::Index::build(CORE_ONLY));
        h.cat.truncate(1);
        h.page = 0;
        h.pending_page = Some("sidebar".into());
        h.begin_loading();
        assert!(h.loading);
        h.refresh_with(&help_pages::Index::build(FULL));
        assert!(!h.loading && h.pending_page.is_none());
        assert_eq!(h.cat[h.page].id, "sidebar", "the page it was asked for");
        assert_eq!(h.sel, h.page, "the contents follow");
        assert!(
            h.cat.iter().any(|p| p.id == "panel"),
            "and list the new pages"
        );
    }

    #[test]
    fn a_reader_who_moved_on_keeps_their_page_and_history_when_more_pages_arrive() {
        let mut h = open();
        h.cat = catalog_of(&help_pages::Index::build(FULL));
        let panel = h.cat.iter().position(|p| p.id == "panel").unwrap();
        h.goto(panel, true);
        h.pending_page = Some("sidebar".into());
        let before = h.cat[h.page].id.clone();
        h.refresh_with(&help_pages::Index::build(FULL));
        assert_eq!(
            h.cat[h.page].id, before,
            "not yanked to the page asked for at open"
        );
        assert!(!h.back.is_empty(), "the way back survives, remapped by id");
        assert_eq!(h.cat[h.back[0].0].id, "index");
    }

    #[test]
    fn a_failed_fetch_stops_the_header_waiting_and_changes_no_page() {
        let mut h = open();
        let cat = h.cat.clone();
        h.begin_loading();
        h.load_failed();
        assert!(!h.loading && h.pending_page.is_none());
        assert_eq!(h.cat, cat);
    }

    fn open() -> HelpState {
        HelpState::open(&Keymap::new(), None)
    }

    fn measured(
        s: &HelpState,
        content: f32,
        viewport: f32,
        links: &[(f32, Target)],
        matches: &[f32],
    ) {
        s.metrics.set(Measured {
            page: s.page,
            content_h: content,
            viewport_h: viewport,
            links: links.to_vec(),
            match_ys: matches.to_vec(),
        });
    }

    fn page_link(y: f32, id: &str) -> (f32, Target) {
        (y, Target::Page(id.into()))
    }

    #[test]
    fn the_contents_has_the_shipped_pages_and_the_generated_ones() {
        let s = open();
        assert_eq!(s.cat[0].id, "index", "the welcome page first");
        assert_eq!(s.cat[1].id, "keybindings");
        assert_eq!(
            s.cat.last().map(|p| p.id.as_str()),
            Some("config-reference")
        );
        assert!(s.cat.len() > 40);
        assert!(!s.blocks.is_empty(), "the first page is parsed");
        let at = HelpState::open(&Keymap::new(), Some("sidebar"));
        assert_eq!(at.cat[at.page].id, "sidebar");
        assert_eq!(at.sel, at.page, "the contents shows where we are");
        assert_eq!(
            HelpState::open(&Keymap::new(), Some("no-such-page")).page,
            0
        );
    }

    #[test]
    fn the_keybindings_page_is_generated_from_the_keymap_in_force() {
        let mut km = Keymap::new();
        km.apply_overrides(&[("palette", "Alt Shift x")]);
        let s = HelpState::open(&km, Some("keybindings"));
        let md = s.keys_md.as_str();
        assert!(md.starts_with("# Keybindings"));
        assert!(
            md.contains("## Global") && md.contains("| Command palette |"),
            "{md}"
        );
        assert!(
            md.contains("Alt+Shift+X (yours)"),
            "an override shows as the user's"
        );
        assert!(
            md.contains("Alt+B*"),
            "a chord a program may keep is starred"
        );
        let table = s
            .blocks
            .iter()
            .filter(|b| matches!(b, Block::Table { .. }))
            .count();
        assert!(table >= 2, "parsed into tables: {table}");
    }

    #[test]
    fn swap_chords_rewrites_tui_chords_and_leaves_code_blocks_and_plain_text() {
        let swaps = [ChordSwap {
            steps: chord::parse("Alt w").unwrap(),
            id: "new-worktree",
            show: "`X`".into(),
        }];
        let swap = |md: &str| swap_chords(md, &swaps).into_owned();
        assert_eq!(
            swap("press `Alt-w` now, or `Alt w`\r\nthen `Alt-w`"),
            "press `X` now, or `X`\r\nthen `X`"
        );
        assert_eq!(
            swap("`Alt-w`\n\n```\n`Alt-w`\n\n`Alt-w`\n```\n`Alt-w`\n"),
            "`X`\n\n```\n`Alt-w`\n\n`Alt-w`\n```\n`X`\n",
            "a fence is left alone, and what follows it is not"
        );
        assert_eq!(
            swap("run `a\nb --help` or `Alt-w`"),
            "run `a\nb --help` or `X`",
            "a span that wraps does not put the next one out of step"
        );
        assert_eq!(swap("stray ` tick\n\n`Alt-w`"), "stray ` tick\n\n`X`");
        assert_eq!(swap("``Alt-w`` and `` ` ``"), "`X` and `` ` ``");
        for same in [
            "in search, `Alt+w` is whole word",
            "`Alt-W` is another chord",
            "run `thegn wt new`",
            "`Alt-w` means hold Alt",
            "see ```Alt-w``` and Alt-w",
            "~~~\n`Alt-w`\n~~~\n",
            "unclosed `Alt-w",
            "",
        ] {
            assert!(
                matches!(swap_chords(same, &swaps), Cow::Borrowed(s) if s == same),
                "{same:?}"
            );
        }
    }

    #[test]
    fn chord_swaps_name_the_gui_binding_or_the_palette() {
        let show = |km: &Keymap, id: &str| {
            chord_swaps(km)
                .into_iter()
                .find(|s| s.id == id)
                .unwrap_or_else(|| panic!("no swap for {id}"))
                .show
        };
        let mut km = Keymap::new();
        assert_eq!(show(&km, "new-worktree"), "`Alt+W`");
        assert_eq!(
            show(&km, "voice-toggle"),
            "`voice-toggle` (terminal UI only)"
        );
        km.apply_overrides(&[("new-worktree", "Ctrl Alt F9"), ("new-project", "none")]);
        assert_eq!(show(&km, "new-worktree"), "`Ctrl+Alt+F9`");
        assert_eq!(
            show(&km, "new-project"),
            format!("`{}` (palette)", UiAction::NewProject.label())
        );
        // Marks that would break the markdown around them.
        km.apply_overrides(&[("new-worktree", "Alt `"), ("new-project", "Alt |")]);
        assert_eq!(show(&km, "new-worktree"), "`Alt+Backtick`");
        assert_eq!(show(&km, "new-project"), "`Alt+Pipe`");
    }

    #[test]
    fn a_shadowed_sequence_is_not_named_but_a_later_binding_that_works_is() {
        let show = |km: &Keymap| {
            chord_swaps(km)
                .into_iter()
                .find(|s| s.id == "new-worktree")
                .expect("a swap")
                .show
        };
        let mut km = Keymap::new();
        km.apply_overrides(&[("new-worktree", "leader w")]);
        assert_eq!(show(&km), "`Ctrl+Shift+Space W`");
        // The palette takes the sequence's first key.
        km.apply_overrides(&[("palette", "Ctrl Shift Space")]);
        assert_eq!(
            show(&km),
            format!("`{}` (palette)", UiAction::NewWorktree.label())
        );
        let mut bindings = km.bindings().to_vec();
        let mut second = bindings
            .iter()
            .find(|b| b.mode.is_none() && b.action == UiAction::NewWorktree)
            .expect("the shadowed binding")
            .clone();
        second.seq = chord::parse("Ctrl Alt F9").unwrap();
        bindings.push(second);
        let km = Keymap::with_bindings(km.leader, bindings);
        assert_eq!(show(&km), "`Ctrl+Alt+F9`");
    }

    #[test]
    fn authored_chords_split_after_each_modifier_whatever_the_key() {
        for (authored, spec) in [
            ("Alt-/", "Alt /"),
            ("Ctrl-Alt-,", "Ctrl Alt ,"),
            ("Ctrl-Alt--", "Ctrl Alt -"),
            ("Alt-`", "Alt `"),
            ("Shift-Alt-Left", "Shift Alt Left"),
            ("Alt W", "Alt W"),
            ("-", "-"),
        ] {
            let steps = chord::parse(spec).expect(spec);
            assert_eq!(authored_steps(authored), Some(steps), "{authored}");
        }
        assert_eq!(authored_steps("Alt-"), None);
        assert_eq!(authored_steps("Alt+/"), None);
    }

    #[test]
    fn unmodified_keys_of_one_surface_are_not_taken_for_global_chords() {
        let mut km = Keymap::new();
        km.apply_overrides(&[("help", "Ctrl Alt F9")]);
        let swaps = chord_swaps(&km);
        let md = "`F1`, `F2` renames, `PageUp` turns the page, `Ctrl-C` stops";
        assert_eq!(
            swap_chords(md, &swaps),
            "`Ctrl+Alt+F9`, `F2` renames, `PageUp` turns the page, `Ctrl-C` stops"
        );
    }

    /// The inline code of `blocks`, in reading order (table cells are plain).
    fn code_spans(blocks: &[Block]) -> Vec<String> {
        let mut out = Vec::new();
        let mut take = |spans: &[markdown::Span]| {
            for s in spans {
                if let markdown::Span::Code(t) = s {
                    out.push(t.clone());
                }
            }
        };
        for b in blocks {
            match b {
                Block::Heading { spans, .. } | Block::Para(spans) | Block::Quote(spans) => {
                    take(spans);
                }
                Block::List(items) => items.iter().for_each(|i| take(&i.spans)),
                Block::Code(_) | Block::Rule | Block::Table { .. } => {}
            }
        }
        out
    }

    /// The table rows of the page shown.
    fn table_rows(s: &HelpState) -> Vec<Vec<String>> {
        let mut out = Vec::new();
        for b in s.blocks.iter() {
            if let Block::Table { rows, .. } = b {
                out.extend(rows.iter().cloned());
            }
        }
        out
    }

    /// The first cell of the row whose second cell is `what`.
    fn key_for(s: &HelpState, what: &str) -> String {
        table_rows(s)
            .iter()
            .find(|r| r[1] == what)
            .unwrap_or_else(|| panic!("no row {what:?}"))[0]
            .clone()
    }

    /// What pressing a chord written in this client's spelling runs.
    fn press(km: &Keymap, label: &str) -> Option<UiAction> {
        let spec = label
            .to_lowercase()
            .replace('+', " ")
            .replace("backtick", "`")
            .replace("pipe", "|");
        fire(km, &chord::parse(&spec).ok()?, Ctx::PaneObserver)
    }

    /// Opens the page under `overrides` and checks each chord it shows against
    /// the keymap. `unreachable` are the actions no chord runs.
    fn check_getting_started(overrides: &[(&str, &str)], unreachable: &[UiAction]) {
        let mut km = Keymap::new();
        km.apply_overrides(overrides);
        let s = HelpState::open(&km, Some("getting-started"));
        let Source::Doc(doc) = s.cat[s.page].source else {
            panic!("not an authored page");
        };
        let authored = code_spans(&markdown::parse(body(doc)));
        let shown = code_spans(&s.blocks);
        assert_eq!(authored.len(), shown.len(), "{overrides:?}: {shown:?}");
        let mut told = Vec::new();
        for (was, now) in authored.iter().zip(&shown) {
            let steps = authored_steps(was);
            let bare = matches!(steps.as_deref(), Some([Step::Chord(c)]) if c.mods.is_empty());
            let id = tui::default_chords()
                .find(|(spec, _)| steps.is_some() && chord::parse(spec).ok() == steps)
                .map(|(_, id)| id)
                .filter(|id| !bare || *id == "help");
            let Some(id) = id else {
                assert_eq!(was, now, "not a global chord: left as written");
                let runs = steps.and_then(|s| fire(&km, &s, Ctx::PaneObserver));
                assert!(bare || runs.is_none(), "{now} runs {runs:?}");
                continue;
            };
            let action = UiAction::from_id(id).unwrap_or_else(|| panic!("no action {id}"));
            if unreachable.contains(&action) {
                assert_eq!(*now, action.label(), "{was}");
                let marked = format!("`{now}` (palette)");
                assert!(s.text_of(s.page).contains(&marked), "{marked}");
            } else {
                let ran = press(&km, now);
                assert_eq!(ran, Some(action.clone()), "{was} is shown as {now}");
            }
            told.push(action);
        }
        // The setup steps, in the order the page gives them.
        assert_eq!(
            told[..5],
            [
                UiAction::NewProject,
                UiAction::NewWorktree,
                UiAction::NewWorktree,
                UiAction::OpenPalette,
                UiAction::OpenHelp,
            ]
        );
    }

    #[test]
    fn getting_started_names_the_gui_chords() {
        check_getting_started(&[], &[]);
        // Rebound, exchanged and unbound actions.
        check_getting_started(
            &[
                ("new-worktree", "Ctrl Alt F9"),
                ("new-project", "Alt w"),
                ("palette", "Ctrl Alt F8"),
                ("help", "none"),
            ],
            &[UiAction::OpenHelp],
        );
        // The palette takes the leader, so no leader sequence works: neither
        // this one nor the smart split's default.
        check_getting_started(
            &[
                ("new-worktree", "leader w"),
                ("palette", "Ctrl Shift Space"),
            ],
            &[UiAction::NewWorktree, UiAction::NewPane],
        );
        // A key that is a markdown mark leaves the spans after it intact.
        check_getting_started(&[("new-worktree", "Alt `")], &[]);
    }

    #[test]
    fn keys_of_the_search_and_replace_surface_are_not_global_chords() {
        let mut km = Keymap::new();
        km.apply_overrides(&[("new-worktree", "Ctrl Alt F9")]);
        let s = HelpState::open(&km, Some("search-replace"));
        let rows = table_rows(&s);
        for (key, option) in [
            ("Alt+r", "regex"),
            ("Alt+w", "whole-word"),
            ("Alt+s", "structural"),
            ("Alt+i", "no-ignore"),
        ] {
            assert!(
                rows.iter().any(|r| r[0] == key && r[1].contains(option)),
                "{key} toggles {option}: {rows:?}"
            );
        }
        let page = s.text_of(s.page);
        assert!(page.contains("`Alt+s` selects AST mode"));
        assert!(!page.contains("Ctrl+Alt+F9") && !page.contains("(terminal UI only)"));
        // The chord that opens the surface is a global one.
        let opens = key_for(&s, "open the Search & Replace surface");
        let action = UiAction::from_id("search-replace-open").expect("a GUI action");
        assert_eq!(press(&km, &opens), Some(action), "{opens}");
    }

    #[test]
    fn quick_reference_follows_punctuation_chords() {
        let open = |overrides: &[(&str, &str)]| {
            let mut km = Keymap::new();
            km.apply_overrides(overrides);
            HelpState::open(&km, Some("quick-reference"))
        };
        let worktree = "Create a worktree, then choose what to run";
        let s = open(&[("show-diff", "Ctrl Alt F9"), ("new-worktree", "Alt /")]);
        assert_eq!(key_for(&s, "Open the git diff"), "Ctrl+Alt+F9");
        assert_eq!(key_for(&s, worktree), "Alt+/");
        let regions = "Bounce between the projects and terminals regions";
        assert_eq!(key_for(&s, regions), "Alt+Backtick");
        // Neither mark ends the cell it is shown in.
        let s = open(&[("new-worktree", "Ctrl Alt ` |")]);
        assert_eq!(key_for(&s, worktree), "Ctrl+Alt+Backtick Pipe");
    }

    #[test]
    fn search_reads_the_rewritten_pages() {
        let mut km = Keymap::new();
        km.apply_overrides(&[("new-worktree", "Ctrl Alt F9")]);
        let mut s = HelpState::open(&km, None);
        s.insert("Ctrl+Alt+F9");
        let r = s.results.as_ref().expect("results");
        assert!(
            r.iter().any(|f| s.cat[f.page].id == "getting-started"
                && f.excerpt
                    .as_deref()
                    .is_some_and(|e| e.contains("`Ctrl+Alt+F9`"))),
            "{r:?}"
        );
    }

    #[test]
    fn typing_searches_titles_first_then_bodies_and_clearing_restores_the_contents() {
        let mut s = open();
        s.insert("sidebar");
        let r = s.results.as_ref().expect("results");
        assert!(!r.is_empty());
        assert!(r[0].excerpt.is_none(), "a title match first: {:?}", r[0]);
        assert_eq!(s.cat[r[0].page].id, "sidebar");
        assert_eq!(s.sel, 0);
        // A word only in a body finds that page, with the line as the excerpt.
        let mut b = open();
        b.insert("tmux");
        let r = b.results.as_ref().expect("results");
        assert!(
            r.iter().any(|f| f
                .excerpt
                .as_deref()
                .is_some_and(|e| e.to_lowercase().contains("tmux"))),
            "{r:?}"
        );
        // Esc clears the query first, and only then closes.
        assert_eq!(b.key(OKey::Close, 10), Out::None);
        assert!(b.results.is_none() && b.query().is_empty());
        assert_eq!(b.key(OKey::Close, 10), Out::Close);
    }

    #[test]
    fn the_list_moves_clamps_and_keeps_the_selection_visible() {
        let mut s = open();
        let n = s.list_len();
        for _ in 0..3 {
            s.key(OKey::Down, 5);
        }
        assert_eq!(s.sel, 3);
        s.key(OKey::Bottom, 5);
        assert_eq!(
            (s.sel, s.top),
            (n - 1, n - 5),
            "the last row sits at the bottom of the window"
        );
        s.key(OKey::Down, 5);
        assert_eq!(s.sel, n - 1, "clamped, not wrapped");
        s.key(OKey::Top, 5);
        assert_eq!((s.sel, s.top), (0, 0));
    }

    #[test]
    fn enter_opens_the_page_and_tab_and_arrows_move_between_list_and_page() {
        let mut s = open();
        s.key(OKey::Down, 10);
        s.key(OKey::Enter, 10);
        assert_eq!((s.page, s.focus), (1, Focus::Page));
        assert_eq!(s.cat[s.page].id, "keybindings");
        assert_eq!(s.back, vec![(0, 0.0)], "the page we left is remembered");
        s.key(OKey::Left, 10);
        assert_eq!(s.focus, Focus::List);
        s.key(OKey::Tab, 10);
        assert_eq!(s.focus, Focus::Page);
        // Esc from the page goes back to the list; a second one closes.
        assert_eq!(s.key(OKey::Close, 10), Out::None);
        assert_eq!(s.focus, Focus::List);
        assert_eq!(s.key(OKey::Close, 10), Out::Close);
    }

    #[test]
    fn history_goes_back_and_forward_with_the_scroll_position() {
        let mut s = open();
        measured(&s, 1000.0, 100.0, &[], &[]);
        s.scroll_by(300.0);
        s.goto(2, true);
        assert_eq!((s.page, s.scroll), (2, 0.0));
        s.go_back();
        assert_eq!(
            (s.page, s.scroll),
            (0, 300.0),
            "back restores where we were"
        );
        s.go_forward();
        assert_eq!(s.page, 2);
        s.go_forward();
        assert_eq!(s.page, 2, "nothing further");
        s.goto(3, true);
        assert!(s.fwd.is_empty(), "a new page ends the forward history");
    }

    #[test]
    fn scrolling_clamps_to_what_the_painter_measured() {
        let mut s = open();
        s.scroll_by(500.0);
        assert_eq!(s.scroll, 0.0, "nothing measured yet: nothing to scroll");
        measured(&s, 1000.0, 400.0, &[], &[]);
        s.scroll_by(5000.0);
        assert_eq!(s.scroll, 600.0);
        s.scroll_by(-5000.0);
        assert_eq!(s.scroll, 0.0);
        s.scroll_edge(true);
        assert_eq!(s.scroll, 600.0);
        // A shorter page re-clamps.
        measured(&s, 450.0, 400.0, &[], &[]);
        assert!(s.sync());
        assert_eq!(s.scroll, 50.0);
        assert!(!s.sync(), "nothing left to fold in");
    }

    #[test]
    fn links_are_cycled_scrolled_into_view_and_followed() {
        let mut s = open();
        measured(
            &s,
            2000.0,
            400.0,
            &[
                page_link(100.0, "panel"),
                page_link(900.0, "bars"),
                page_link(1500.0, "sidebar"),
            ],
            &[],
        );
        s.focus = Focus::Page;
        s.key(OKey::Tab, 10);
        assert_eq!((s.link, s.scroll), (Some(0), 0.0), "already in view");
        s.key(OKey::Tab, 10);
        assert_eq!(s.link, Some(1));
        assert!(
            s.scroll > 0.0 && s.scroll <= 900.0,
            "scrolled to the link: {}",
            s.scroll
        );
        s.key(OKey::BackTab, 10);
        s.key(OKey::BackTab, 10);
        assert_eq!(s.link, Some(2), "wraps backwards");
        // Enter follows the selected link.
        let to = s.key(OKey::Enter, 10);
        assert_eq!(to, Out::None);
        assert_eq!(
            s.cat[s.page].id, "sidebar",
            "the selected link was the third"
        );
        assert_eq!(s.link, None, "a new page selects nothing");
        let url = s.follow(&Target::Url("https://example.org/x".into()));
        assert_eq!(url, Out::OpenUrl("https://example.org/x".into()));
        assert_eq!(s.follow(&Target::Page("nowhere".into())), Out::None);
    }

    #[test]
    fn opening_a_result_jumps_to_its_first_match_once_the_page_is_measured() {
        let mut s = open();
        s.insert("sandbox");
        s.key(OKey::Enter, 10);
        assert!(s.want_match);
        assert!(
            !s.sync() || s.scroll == 0.0,
            "nothing measured: nothing moves"
        );
        measured(&s, 3000.0, 500.0, &[], &[1200.0, 1800.0]);
        assert!(s.sync());
        assert!(!s.want_match);
        assert!((s.scroll - (1200.0 - 75.0)).abs() < 0.01, "{}", s.scroll);
        // Enter in the page (no link selected) walks the matches, wrapping.
        s.key(OKey::Enter, 10);
        assert!((s.scroll - (1200.0 - 75.0)).abs() < 0.01);
        s.key(OKey::Enter, 10);
        assert!((s.scroll - (1800.0 - 75.0)).abs() < 0.01);
        s.key(OKey::Enter, 10);
        assert!((s.scroll - (1200.0 - 75.0)).abs() < 0.01, "wrapped");
    }

    #[test]
    fn query_editing_keys_do_not_navigate_and_arrows_edit_when_there_is_a_query() {
        let mut s = open();
        s.insert("abc");
        s.key(OKey::Left, 10);
        assert_eq!(s.input.caret(), 2, "Left moved the caret");
        assert_eq!(s.key(OKey::Edit(Edit::Backspace), 10), Out::None);
        assert_eq!(s.query(), "ac");
        assert_eq!(s.key(OKey::Paste, 10), Out::Paste);
        s.paste(" xyz");
        assert!(s.query().contains(" xyz"), "{}", s.query());
    }
}
