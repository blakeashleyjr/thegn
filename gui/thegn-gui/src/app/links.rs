//! Hyperlinks in terminal output: finding them, vetting them, opening them.
//!
//! Anything a program prints is attacker-controlled, and a link is the one
//! thing in it that can leave the window. So:
//!
//! - **One gate.** Every open goes through [`vet_url`]: only `http` and
//!   `https` pass (never `file`, `javascript`, `data`, `ssh`, …); control,
//!   bidirectional-override and zero-width characters, whitespace, a
//!   backslash and `user@` userinfo are refused, as is an overlong URL.
//! - **Show before opening.** When the visible text differs from the target
//!   (an OSC 8 link saying "docs" that goes elsewhere), or the host is not
//!   plain ASCII, the first Ctrl+click only puts the full URL in the status
//!   bar; a second Ctrl+click on the same target within [`CONFIRM_WINDOW`]
//!   opens it.
//! - **Ctrl+click opens.** Hovering only underlines and shows the target.
//!
//! Two sources: an OSC 8 hyperlink (every cell of the same link underlines
//! together) and a plain `http(s)://` URL in the text, which is found across
//! soft-wrapped rows.

use std::ops::Range;
use std::time::Duration;

use thegn_gfx::CellRange;
use thegn_term::rich::{CellFlags, RichSnapshot};
use thegn_ui_core::PaneId;

use super::{App, Effect};
use crate::surfaces::toast::Level;

/// The longest URL opened (bytes).
pub const URL_MAX: usize = 2048;
/// How long after a first Ctrl+click a second one confirms.
pub const CONFIRM_WINDOW: Duration = Duration::from_secs(10);

/// A link under the pointer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkInfo {
    /// Where it points (not yet vetted).
    pub url: String,
    /// What the screen shows for it.
    pub shown: String,
    /// Its cells in the viewport.
    pub cells: Vec<CellRange>,
}

impl LinkInfo {
    /// The visible text is not the target.
    pub fn text_differs(&self) -> bool {
        self.shown.trim() != self.url
    }
}

/// Why a URL was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Nothing there.
    Empty,
    /// Longer than [`URL_MAX`].
    TooLong,
    /// A control, whitespace, bidirectional or zero-width character.
    HiddenCharacters,
    /// Not `http` or `https`.
    Scheme(String),
    /// `http:` without `//`.
    Malformed,
    /// No host.
    NoHost,
    /// `user@host`: the part before `@` is what a spoof hides behind.
    UserInfo,
    /// A backslash (some browsers read it as `/`).
    Backslash,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "empty link"),
            Self::TooLong => write!(f, "link longer than {URL_MAX} bytes"),
            Self::HiddenCharacters => write!(
                f,
                "link contains control, invisible or direction-changing characters"
            ),
            Self::Scheme(s) => write!(f, "only http and https links open, not {s}:"),
            Self::Malformed => write!(f, "malformed link"),
            Self::NoHost => write!(f, "link has no host"),
            Self::UserInfo => write!(f, "link has a user@ part"),
            Self::Backslash => write!(f, "link contains a backslash"),
        }
    }
}

/// A URL that passed [`vet_url`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Vetted {
    /// The URL to open.
    pub url: String,
    /// It must be confirmed with a second click first.
    pub confirm: bool,
}

/// Characters that can hide or reorder what a URL looks like.
fn is_invisible(c: char) -> bool {
    c.is_control()
        || c.is_whitespace()
        || matches!(
            c,
            '\u{00AD}' | '\u{061C}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}'
        )
}

/// `raw` as it may be DRAWN: every control, invisible or direction-changing
/// character becomes U+FFFD, so an address that fails [`vet_url`] cannot also
/// reorder or hide what is shown next to it.
pub fn drawable(raw: &str) -> String {
    raw.chars()
        .map(|c| if is_invisible(c) { '\u{FFFD}' } else { c })
        .collect()
}

/// Decide whether `raw` may be opened. `shown` is the text the screen shows
/// for it, when that is not the URL itself.
pub fn vet_url(raw: &str, shown: Option<&str>) -> Result<Vetted, Refusal> {
    let url = raw.trim();
    if url.is_empty() {
        return Err(Refusal::Empty);
    }
    if url.len() > URL_MAX {
        return Err(Refusal::TooLong);
    }
    if url.chars().any(is_invisible) {
        return Err(Refusal::HiddenCharacters);
    }
    if url.contains('\\') {
        return Err(Refusal::Backslash);
    }
    let (scheme, rest) = url.split_once(':').ok_or(Refusal::Malformed)?;
    let lower = scheme.to_ascii_lowercase();
    if lower != "http" && lower != "https" {
        return Err(Refusal::Scheme(lower.chars().take(16).collect()));
    }
    let rest = rest.strip_prefix("//").ok_or(Refusal::Malformed)?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err(Refusal::NoHost);
    }
    if authority.contains('@') {
        return Err(Refusal::UserInfo);
    }
    let lookalike = !authority.is_ascii() || authority.to_ascii_lowercase().contains("xn--");
    let differs = shown.is_some_and(|s| s.trim() != url);
    Ok(Vetted {
        url: url.to_string(),
        confirm: differs || lookalike,
    })
}

/// Whether `c` may be part of a detected URL.
fn is_url_char(c: char) -> bool {
    !c.is_whitespace() && !c.is_control() && !matches!(c, '<' | '>' | '"' | '`')
}

/// How many bytes of `s` to keep: trailing sentence punctuation and closing
/// brackets that have no opener inside the URL are not part of it.
fn trimmed_len(s: &str) -> usize {
    let mut end = s.len();
    loop {
        let cur = &s[..end];
        let Some(last) = cur.chars().next_back() else {
            return 0;
        };
        let opener = match last {
            ')' => Some('('),
            ']' => Some('['),
            '}' => Some('{'),
            _ => None,
        };
        let strip = match opener {
            Some(o) => cur.matches(last).count() > cur.matches(o).count(),
            None => matches!(last, '.' | ',' | ';' | ':' | '!' | '?' | '\''),
        };
        if !strip {
            return end;
        }
        end -= last.len_utf8();
    }
}

/// Byte ranges of the `http://` and `https://` URLs in `text`.
pub fn find_urls(text: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let boundary_ok = text.is_char_boundary(i)
            && (i == 0
                || !text[..i]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_alphanumeric));
        let scheme = if boundary_ok {
            let rest = &bytes[i..];
            let starts =
                |p: &[u8]| rest.len() >= p.len() && rest[..p.len()].eq_ignore_ascii_case(p);
            if starts(b"https://") {
                8
            } else if starts(b"http://") {
                7
            } else {
                0
            }
        } else {
            0
        };
        if scheme == 0 {
            i += 1;
            continue;
        }
        let body_start = i + scheme;
        let mut end = body_start;
        for (k, c) in text[body_start..].char_indices() {
            if !is_url_char(c) {
                break;
            }
            end = body_start + k + c.len_utf8();
        }
        let keep = i + trimmed_len(&text[i..end]);
        if keep > body_start {
            out.push(i..keep);
            i = keep;
        } else {
            i = body_start;
        }
    }
    out
}

/// A cell of a logical line: where it is and where its text starts.
struct Piece {
    row: u16,
    col: u16,
    byte: usize,
    wide: bool,
}

/// Group `(row, first col, end col)` spans, in order, into per-row ranges.
fn row_ranges(spans: &[(u16, u16, u16)]) -> Vec<CellRange> {
    let mut out: Vec<CellRange> = Vec::new();
    for &(row, start, end) in spans {
        match out.last_mut() {
            Some(last) if last.row == row && last.end == start => last.end = end,
            _ => out.push(CellRange { row, start, end }),
        }
    }
    out
}

fn wraps(snap: &RichSnapshot, row: usize) -> bool {
    snap.row(row)
        .last()
        .is_some_and(|c| c.flags.contains(CellFlags::WRAPLINE))
}

/// The link at viewport `(row, col)`: an OSC 8 hyperlink, else a plain URL in
/// the text (soft-wrapped rows are one line).
pub fn link_at(snap: &RichSnapshot, row: usize, col: usize) -> Option<LinkInfo> {
    let target = snap.get(row, col)?;
    if !target.link.is_none() {
        return osc8_at(snap, target.link);
    }
    let mut first = row;
    while first > 0 && wraps(snap, first - 1) {
        first -= 1;
    }
    let mut last = row;
    while last + 1 < snap.rows && wraps(snap, last) {
        last += 1;
    }
    let mut text = String::new();
    let mut pieces: Vec<Piece> = Vec::new();
    for r in first..=last {
        for (c, cell) in snap.row(r).iter().enumerate() {
            if cell.flags.contains(CellFlags::WIDE_SPACER)
                || cell.flags.contains(CellFlags::LEADING_WIDE_SPACER)
            {
                continue;
            }
            pieces.push(Piece {
                row: r as u16,
                col: c as u16,
                byte: text.len(),
                wide: cell.flags.contains(CellFlags::WIDE),
            });
            text.push(if cell.ch.is_control() { ' ' } else { cell.ch });
            for m in snap.marks(r, c) {
                text.push(*m);
            }
        }
    }
    let at = pieces.iter().position(|p| {
        usize::from(p.row) == row
            && (usize::from(p.col) == col || (p.wide && usize::from(p.col) + 1 == col))
    })?;
    let hit = pieces[at].byte;
    let span = find_urls(&text).into_iter().find(|r| r.contains(&hit))?;
    let spans: Vec<(u16, u16, u16)> = pieces
        .iter()
        .filter(|p| span.contains(&p.byte))
        .map(|p| (p.row, p.col, p.col + if p.wide { 2 } else { 1 }))
        .collect();
    let url = text[span].to_string();
    Some(LinkInfo {
        shown: url.clone(),
        url,
        cells: row_ranges(&spans),
    })
}

fn osc8_at(snap: &RichSnapshot, id: thegn_term::rich::LinkId) -> Option<LinkInfo> {
    let url = snap.link_uri(id)?.to_string();
    let mut shown = String::new();
    let mut spans: Vec<(u16, u16, u16)> = Vec::new();
    for r in 0..snap.rows {
        for (c, cell) in snap.row(r).iter().enumerate() {
            if cell.link != id {
                continue;
            }
            let spacer = cell.flags.contains(CellFlags::WIDE_SPACER);
            if !spacer {
                shown.push(if cell.ch.is_control() { ' ' } else { cell.ch });
            }
            spans.push((r as u16, c as u16, c as u16 + 1));
        }
    }
    Some(LinkInfo {
        url,
        shown: shown.trim().to_string(),
        cells: row_ranges(&spans),
    })
}

impl App {
    /// Whether pointer hover should look for links in pane `id` right now: a
    /// program that is reporting the mouse owns it unless Shift or Ctrl is held.
    fn links_enabled(&self, id: PaneId) -> bool {
        let Some(p) = self.panes.get(&id) else {
            return false;
        };
        let reporting =
            p.interactive && Self::modes(p).mouse != thegn_term::emulator::MouseMode::None;
        !reporting
            || self.mods.contains(thegn_term::input::Mods::SHIFT)
            || self.mods.contains(thegn_term::input::Mods::CTRL)
    }

    /// The link under viewport `(row, col)` of pane `id` (one grid copy under
    /// the emulator lock; called when the pointer enters a new cell, never per
    /// frame).
    fn scan_link(&mut self, id: PaneId, row: u16, col: u16) -> Option<LinkInfo> {
        let p = self.panes.get(&id)?;
        // The copy is reused while the pane's screen has not changed: hovering
        // across a row costs one copy, not one per cell.
        let seq = p.term.seq();
        if self.link_seen != Some((id, seq)) {
            p.term.snapshot_full(&mut self.link_scratch);
            self.link_seen = Some((id, seq));
        }
        link_at(&self.link_scratch, usize::from(row), usize::from(col))
    }

    /// The pointer is over `cell` (`(col, row)`) of pane `id`, or over no
    /// cell: refresh the hovered link.
    pub(super) fn update_link_hover(&mut self, id: PaneId, cell: Option<(u16, u16)>) {
        let want = match cell {
            Some((col, row)) if self.links_enabled(id) => self.scan_link(id, row, col),
            _ => None,
        };
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        if p.hover_link != want {
            p.hover_link = want;
            self.damage.panes.insert(id);
            self.damage.chrome = true;
            self.urgent = true;
        }
    }

    /// The pointer left every pane.
    pub(super) fn clear_link_hover(&mut self) {
        let ids: Vec<PaneId> = self
            .panes
            .iter()
            .filter(|(_, p)| p.hover_link.is_some())
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if let Some(p) = self.panes.get_mut(&id) {
                p.hover_link = None;
            }
            self.damage.panes.insert(id);
            self.damage.chrome = true;
            self.urgent = true;
        }
    }

    /// The pane's output changed: the link under a resting pointer may be gone.
    pub(super) fn refresh_link_hover(&mut self, id: PaneId) {
        let Some(p) = self.panes.get(&id) else { return };
        if p.hover_link.is_some() {
            let cell = p.pointer;
            self.update_link_hover(id, cell);
        }
    }

    /// The hovered link, with its pane, for the tooltip.
    pub fn link_tooltip(&self) -> Option<(PaneId, &LinkInfo)> {
        let id = self
            .tab()?
            .tree
            .pane_ids()
            .into_iter()
            .find(|id| self.panes.get(id).is_some_and(|p| p.hover_link.is_some()))?;
        Some((id, self.panes.get(&id)?.hover_link.as_ref()?))
    }

    /// Ctrl+click at `(x, y)` in pane `id`: open the link there, if any.
    /// `true` when a link was under the pointer (the click is consumed).
    pub(super) fn open_link_at(
        &mut self,
        id: PaneId,
        x: f32,
        y: f32,
        fx: &mut Vec<Effect>,
    ) -> bool {
        let Some(hit) = self.grid_geometry(id).map(|(c, cell, rows, cols)| {
            super::selection::locate(x, y, (c.x, c.y), cell, rows, cols)
        }) else {
            return false;
        };
        if hit.row < 0 || hit.row >= i32::from(self.panes.get(&id).map_or(0, |p| p.term.size().0)) {
            return false;
        }
        let Some(link) = self.scan_link(id, hit.row as u16, hit.col) else {
            return false;
        };
        self.open_link(&link, fx);
        true
    }

    /// Open a link of a laid-out page (a pull request's text). Only a web
    /// address can be opened: a help-page target (`[[page]]`) in text some
    /// other person wrote is refused, never followed.
    pub(super) fn open_page_link(
        &mut self,
        link: &crate::surfaces::markdown::LinkRef,
        fx: &mut Vec<Effect>,
    ) {
        match &link.target {
            crate::surfaces::markdown::Target::Url(url) => {
                self.open_surface_link(url, Some(&link.label), fx);
            }
            crate::surfaces::markdown::Target::Page(_) => {
                self.notify(Level::Warn, "link not opened: it is not a web address");
            }
        }
    }

    /// Open a link from a surface (a pull request's text, a notification):
    /// through [`vet_url`] like every link, with the same text-mismatch rule.
    /// `shown` is the text on screen for it, when that is not the address. A
    /// refused link says why in a toast; one whose text is not its address
    /// needs a second activation within [`CONFIRM_WINDOW`], and the toast
    /// shows the full address first.
    pub fn open_surface_link(&mut self, url: &str, shown: Option<&str>, fx: &mut Vec<Effect>) {
        match vet_url(url, shown) {
            Err(why) => {
                self.link_pending = None;
                self.notify(Level::Warn, &format!("link not opened: {why}"));
            }
            Ok(v) if v.confirm && !self.link_confirmed(&v.url) => {
                self.link_pending = Some((v.url.clone(), self.now));
                self.notify(
                    Level::Info,
                    &format!(
                        "Open {}? Activate the link again to confirm: the text on screen is not the address",
                        v.url
                    ),
                );
            }
            Ok(v) => {
                self.link_pending = None;
                self.notify(Level::Info, &format!("opening {}", v.url));
                fx.push(Effect::OpenUrl(v.url));
            }
        }
    }

    /// Vet `link` and open it, or say why not.
    pub fn open_link(&mut self, link: &LinkInfo, fx: &mut Vec<Effect>) {
        let msg = match vet_url(&link.url, Some(&link.shown)) {
            Err(why) => {
                self.link_pending = None;
                format!("link not opened: {why}")
            }
            Ok(v) if v.confirm && !self.link_confirmed(&v.url) => {
                self.link_pending = Some((v.url.clone(), self.now));
                format!(
                    "Open {}?  Ctrl+click it again to confirm (the text on screen is not the address)",
                    v.url
                )
            }
            Ok(v) => {
                self.link_pending = None;
                fx.push(Effect::OpenUrl(v.url.clone()));
                format!("opening {}", v.url)
            }
        };
        self.notice = Some(msg);
        self.damage.statusbar = true;
        self.urgent = true;
    }

    fn link_confirmed(&self, url: &str) -> bool {
        self.link_pending
            .as_ref()
            .is_some_and(|(u, at)| u == url && at.elapsed() <= CONFIRM_WINDOW)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::PaneTerm;
    use thegn_term::emulator::PaneEmulator;

    fn urls(s: &str) -> Vec<&str> {
        find_urls(s).into_iter().map(|r| &s[r]).collect()
    }

    #[test]
    fn detects_http_urls_and_leaves_punctuation_out() {
        assert_eq!(
            urls("see https://a.b/c, then (http://x.y/z) and https://q.r/s_(t)."),
            vec!["https://a.b/c", "http://x.y/z", "https://q.r/s_(t)"]
        );
        assert_eq!(
            urls("HTTPS://UP.CASE/Path?q=1#f"),
            vec!["HTTPS://UP.CASE/Path?q=1#f"]
        );
        assert_eq!(urls("<https://in.angle/>"), vec!["https://in.angle/"]);
        assert_eq!(
            urls("ftp://no and file:///etc/passwd and javascript:alert(1)"),
            Vec::<&str>::new()
        );
        assert_eq!(
            urls("nothttps://glued.example"),
            Vec::<&str>::new(),
            "a scheme must start a word"
        );
        assert_eq!(urls("https://"), Vec::<&str>::new(), "no body");
        assert_eq!(urls("https://ünï.example/ä"), vec!["https://ünï.example/ä"]);
    }

    #[test]
    fn only_http_and_https_are_opened() {
        let ok = |u: &str| vet_url(u, None);
        assert_eq!(
            ok("https://example.com/a?b=c#d").unwrap().url,
            "https://example.com/a?b=c#d"
        );
        assert_eq!(ok("HTTP://Example.com").unwrap().url, "HTTP://Example.com");
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<script>",
            "ssh://host",
            "mailto:a@b.c",
            "vbscript:x",
            "ftp://h/f",
            "//example.com",
            "example.com",
            "x-apple.data-detectors://1",
        ] {
            assert!(ok(bad).is_err(), "{bad} must be refused");
        }
        assert_eq!(ok("file:///x"), Err(Refusal::Scheme("file".into())));
        assert_eq!(ok("http:example.com"), Err(Refusal::Malformed));
        assert_eq!(ok("https:///path"), Err(Refusal::NoHost));
        assert_eq!(ok(""), Err(Refusal::Empty));
        assert_eq!(
            ok(&format!("https://a.b/{}", "x".repeat(URL_MAX))),
            Err(Refusal::TooLong)
        );
    }

    #[test]
    fn control_bidi_zero_width_and_spoofing_characters_are_refused() {
        for (name, bad) in [
            ("escape", "https://a.b/\x1b[31m"),
            ("nul", "https://a.b/\0"),
            ("newline", "https://a.b/\nx"),
            ("tab", "https://a.b/\tx"),
            ("space", "https://a.b/ x"),
            ("c1", "https://a.b/\u{85}x"),
            ("rlo", "https://a.b/\u{202E}gpj.exe"),
            ("lri", "https://a.b/\u{2066}x"),
            ("alm", "https://a.b/\u{061C}"),
            ("zwsp", "https://a.b/\u{200B}"),
            ("zwj", "https://a\u{200D}.b/"),
            ("bom", "https://a.b/\u{FEFF}"),
            ("soft hyphen", "https://a\u{00AD}.b/"),
        ] {
            assert_eq!(vet_url(bad, None), Err(Refusal::HiddenCharacters), "{name}");
        }
        assert_eq!(
            vet_url("https://good.com@evil.example/", None),
            Err(Refusal::UserInfo)
        );
        assert_eq!(
            vet_url("https://good.com\\@evil.example/", None),
            Err(Refusal::Backslash)
        );
        // A path containing '@' is fine; only the authority counts.
        assert!(vet_url("https://github.com/@user", None).is_ok());
    }

    #[test]
    fn a_hostile_address_is_drawn_without_its_hidden_characters() {
        assert_eq!(
            drawable("https://a.b/\u{202E}gpj.exe\u{1b}[0m"),
            "https://a.b/\u{FFFD}gpj.exe\u{FFFD}[0m"
        );
        assert_eq!(drawable("https://a.b/ünï"), "https://a.b/ünï");
    }

    #[test]
    fn a_link_whose_text_differs_or_whose_host_looks_like_another_needs_confirming() {
        let v = |u, s| vet_url(u, s).unwrap().confirm;
        assert!(!v("https://a.b/", None));
        assert!(!v("https://a.b/", Some("https://a.b/")));
        assert!(
            v("https://a.b/", Some("docs")),
            "the text is not the address"
        );
        assert!(v("https://xn--pple-43d.com/", None), "punycode lookalike");
        assert!(
            v("https://\u{0430}pple.com/", None),
            "non-ASCII (Cyrillic a) host"
        );
        assert!(!v("https://a.b/ünï", None), "non-ASCII path is ordinary");
    }

    fn snapshot(rows: u16, cols: u16, bytes: &[u8]) -> RichSnapshot {
        let t = PaneTerm::new(rows, cols);
        t.feed(bytes);
        t.publish();
        let mut s = RichSnapshot::default();
        t.lock().rich_snapshot_into(&mut s);
        s
    }

    #[test]
    fn an_osc8_link_underlines_all_its_cells_and_reports_its_target() {
        let s = snapshot(
            3,
            30,
            b"\x1b]8;;https://example.com/docs\x1b\\click here\x1b]8;;\x1b\\ plain",
        );
        let l = link_at(&s, 0, 3).expect("the link");
        assert_eq!(l.url, "https://example.com/docs");
        assert_eq!(l.shown, "click here");
        assert_eq!(
            l.cells,
            vec![CellRange {
                row: 0,
                start: 0,
                end: 10
            }]
        );
        assert!(l.text_differs());
        assert!(link_at(&s, 0, 12).is_none(), "plain text after it");
        assert!(link_at(&s, 2, 0).is_none());
    }

    #[test]
    fn a_plain_url_is_found_under_the_pointer_and_nowhere_else() {
        let s = snapshot(3, 40, b"visit https://thegn.dev/x), ok");
        let l = link_at(&s, 0, 10).expect("the url");
        assert_eq!(l.url, "https://thegn.dev/x");
        assert_eq!(
            l.cells,
            vec![CellRange {
                row: 0,
                start: 6,
                end: 25
            }]
        );
        assert!(!l.text_differs());
        assert!(link_at(&s, 0, 2).is_none());
        assert!(link_at(&s, 0, 25).is_none(), "the ')' is not part of it");
    }

    #[test]
    fn a_url_that_wraps_is_one_link_across_rows() {
        let s = snapshot(3, 10, b"https://example.com/abc");
        let l = link_at(&s, 1, 3).expect("the url");
        assert_eq!(l.url, "https://example.com/abc");
        assert_eq!(
            l.cells,
            vec![
                CellRange {
                    row: 0,
                    start: 0,
                    end: 10
                },
                CellRange {
                    row: 1,
                    start: 0,
                    end: 10
                },
                CellRange {
                    row: 2,
                    start: 0,
                    end: 3
                }
            ]
        );
    }

    #[test]
    fn a_hover_refresh_follows_the_pointer_cell() {
        use crate::app::{UiAction, UiEvent};
        use crate::net::NetEvent;
        let mut a = App::new(crate::theme::Theme::default(), true);
        a.update(UiEvent::Resized {
            width: 1600,
            height: 1000,
        });
        a.update(UiEvent::CellSize { w: 10.0, h: 20.0 });
        a.update(UiEvent::Net(NetEvent::worktrees(crate::demo::worktrees())));
        a.update(UiEvent::Net(NetEvent::sessions(crate::demo::sessions())));
        a.update(UiEvent::Action(UiAction::NewSession));
        let id = a.tabs[0].focus;
        a.panes[&id].term.feed(b"go https://thegn.dev now");
        a.panes[&id].term.publish();
        a.update_link_hover(id, Some((6, 0)));
        assert_eq!(
            a.link_tooltip().map(|(_, l)| l.url.as_str()),
            Some("https://thegn.dev")
        );
        a.update_link_hover(id, Some((0, 0)));
        assert!(a.link_tooltip().is_none());
    }

    #[test]
    fn opening_vets_confirms_on_a_text_mismatch_and_refuses_everything_else() {
        let mut a = App::new(crate::theme::Theme::default(), true);
        let mut fx = Vec::new();
        let plain = LinkInfo {
            url: "https://thegn.dev/".into(),
            shown: "https://thegn.dev/".into(),
            cells: vec![],
        };
        a.open_link(&plain, &mut fx);
        assert!(
            matches!(fx.as_slice(), [Effect::OpenUrl(u)] if u == "https://thegn.dev/"),
            "{fx:?}"
        );

        fx.clear();
        let masked = LinkInfo {
            url: "https://evil.example/".into(),
            shown: "docs".into(),
            cells: vec![],
        };
        a.open_link(&masked, &mut fx);
        assert!(fx.is_empty(), "the first click only shows the address");
        assert!(
            a.notice
                .as_deref()
                .unwrap()
                .contains("https://evil.example/")
        );
        a.open_link(&masked, &mut fx);
        assert!(
            matches!(fx.as_slice(), [Effect::OpenUrl(u)] if u == "https://evil.example/"),
            "the second confirms"
        );

        fx.clear();
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://a.b/\u{202E}x",
        ] {
            a.open_link(
                &LinkInfo {
                    url: bad.into(),
                    shown: bad.into(),
                    cells: vec![],
                },
                &mut fx,
            );
        }
        assert!(fx.is_empty(), "nothing unsafe is ever sent to the shell");
        assert!(a.notice.as_deref().unwrap().contains("not opened"));
    }
}
