//! The help pages' markdown, in the small subset the TUI's help renders.
//!
//! The GUI cannot link the host (it is a separate workspace, and the browser
//! build is wasm), so this is its own parser for the same files. Like the
//! TUI's it is total: anything it does not recognise degrades to literal text;
//! it never fails and never panics.
//!
//! Blocks: `#`/`##`/`###` headings, fenced code, `-`/`*`/`1.` lists (one
//! nesting level by two-space indent; indented continuation lines flow into
//! the item), `>` quotes, `---` rules, pipe tables, paragraphs. Inlines:
//! `**bold**`, `*italic*` / `_italic_` (underscores only at word boundaries, so
//! `snake_case` stays literal), `` `code` ``, `[label](url)` and the internal
//! `[[page-id]]` / `[[page-id|label]]` links.
//!
//! [`layout`] then flows a page into positioned lines for a given width and a
//! text measurer, so what is drawn and what is scrolled and clicked agree.

/// Where a link points.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// Another help page, by id.
    Page(String),
    /// An address outside the app.
    Url(String),
}

/// A run of text with one style.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Span {
    /// Plain text.
    Text(String),
    /// Strong.
    Bold(String),
    /// Emphasis.
    Italic(String),
    /// Code.
    Code(String),
    /// A link.
    Link {
        /// Where it goes.
        target: Target,
        /// What it says.
        label: String,
    },
}

impl Span {
    /// The text a span shows.
    pub fn text(&self) -> &str {
        match self {
            Self::Text(t) | Self::Bold(t) | Self::Italic(t) | Self::Code(t) => t,
            Self::Link { label, .. } => label,
        }
    }
}

/// One list item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// `0` top level, `1` nested.
    pub depth: u8,
    /// The number of an ordered item.
    pub number: Option<u32>,
    /// What it says.
    pub spans: Vec<Span>,
}

/// A block of a page body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    /// `#`, `##`, `###` (`level` is `1..=3`).
    Heading {
        /// Depth.
        level: u8,
        /// Text.
        spans: Vec<Span>,
    },
    /// A paragraph.
    Para(Vec<Span>),
    /// A fenced block.
    Code(String),
    /// A list.
    List(Vec<Item>),
    /// A quotation.
    Quote(Vec<Span>),
    /// A horizontal rule.
    Rule,
    /// A pipe table; every row has one cell per header column.
    Table {
        /// Column headings.
        header: Vec<String>,
        /// Rows.
        rows: Vec<Vec<String>>,
    },
}

/// A page's front matter.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Meta {
    /// The page id (`sidebar`).
    pub id: String,
    /// The title.
    pub title: String,
    /// Sort order among siblings.
    pub order: i32,
    /// The parent page's id.
    pub parent: Option<String>,
}

/// Split a page into its front matter and body. A file with none (or an
/// unterminated one) is all body with an empty [`Meta`].
pub fn split_frontmatter(src: &str) -> (Meta, &str) {
    let mut meta = Meta::default();
    let Some(rest) = src.strip_prefix("---\n") else {
        return (meta, src);
    };
    let Some(end) = rest.find("\n---") else {
        return (meta, src);
    };
    for line in rest[..end].lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let v = v.trim().trim_matches('"');
        match k.trim() {
            "id" => meta.id = v.to_string(),
            "title" => meta.title = v.to_string(),
            "order" => meta.order = v.parse().unwrap_or(0),
            "parent" => meta.parent = Some(v.to_string()).filter(|p| !p.is_empty()),
            _ => {}
        }
    }
    let after = &rest[end + 4..];
    (meta, after.strip_prefix('\n').unwrap_or(after))
}

// ---- inlines -------------------------------------------------------------------

fn flush(buf: &mut String, out: &mut Vec<Span>) {
    if !buf.is_empty() {
        out.push(Span::Text(std::mem::take(buf)));
    }
}

/// The index of `pat` in `chars` at or after `from`.
fn find(chars: &[char], from: usize, pat: &[char]) -> Option<usize> {
    if pat.is_empty() || chars.len() < pat.len() {
        return None;
    }
    (from..=chars.len() - pat.len()).find(|&i| chars[i..i + pat.len()] == *pat)
}

fn is_word_char(c: Option<&char>) -> bool {
    c.is_some_and(|c| c.is_alphanumeric())
}

/// Parse a line of text into styled spans.
pub fn inlines(src: &str) -> Vec<Span> {
    let chars: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let rest = &chars[i..];
        // `code`
        if c == '`'
            && let Some(end) = find(&chars, i + 1, &['`'])
            && end > i + 1
        {
            flush(&mut buf, &mut out);
            out.push(Span::Code(chars[i + 1..end].iter().collect()));
            i = end + 1;
            continue;
        }
        // **bold**
        if rest.starts_with(&['*', '*'])
            && let Some(end) = find(&chars, i + 2, &['*', '*'])
            && end > i + 2
        {
            flush(&mut buf, &mut out);
            out.push(Span::Bold(chars[i + 2..end].iter().collect()));
            i = end + 2;
            continue;
        }
        // *italic* and _italic_ (underscore only at word boundaries)
        if (c == '*' || c == '_')
            && !(c == '_' && is_word_char(i.checked_sub(1).and_then(|p| chars.get(p))))
        {
            let close =
                find(&chars, i + 1, &[c]).filter(|&e| e > i + 1 && !chars[i + 1].is_whitespace());
            if let Some(end) = close
                && !(c == '_' && is_word_char(chars.get(end + 1)))
                && !(c == '*' && chars.get(end + 1) == Some(&'*'))
            {
                flush(&mut buf, &mut out);
                out.push(Span::Italic(chars[i + 1..end].iter().collect()));
                i = end + 1;
                continue;
            }
        }
        // [[page]] and [[page|label]]
        if rest.starts_with(&['[', '['])
            && let Some(end) = find(&chars, i + 2, &[']', ']'])
        {
            let inner: String = chars[i + 2..end].iter().collect();
            let (id, label) = inner
                .split_once('|')
                .map_or((inner.as_str(), inner.as_str()), |(a, b)| (a, b));
            flush(&mut buf, &mut out);
            // `[[page#section]]` opens the page; the viewer has no in-page
            // anchors, so the section part is dropped.
            let id = id.split_once('#').map_or(id, |(page, _)| page);
            out.push(Span::Link {
                target: Target::Page(id.trim().to_string()),
                label: label.trim().to_string(),
            });
            i = end + 2;
            continue;
        }
        // [label](url)
        if c == '['
            && let Some(mid) = find(&chars, i + 1, &[']', '('])
            && let Some(end) = find(&chars, mid + 2, &[')'])
        {
            flush(&mut buf, &mut out);
            out.push(Span::Link {
                target: Target::Url(chars[mid + 2..end].iter().collect()),
                label: chars[i + 1..mid].iter().collect(),
            });
            i = end + 1;
            continue;
        }
        buf.push(c);
        i += 1;
    }
    flush(&mut buf, &mut out);
    out
}

/// The links of `blocks` in reading order: exactly the list [`layout`] reports
/// in [`Laid::links`], without needing a text measurer, so a key handler can
/// know what the Nth link of a page is.
pub fn links_of(blocks: &[Block]) -> Vec<LinkRef> {
    let mut out = Vec::new();
    let mut take = |spans: &[Span]| {
        for s in spans {
            if let Span::Link { target, label } = s {
                out.push(LinkRef {
                    target: target.clone(),
                    label: label.clone(),
                });
            }
        }
    };
    for b in blocks {
        match b {
            Block::Heading { spans, .. } | Block::Para(spans) | Block::Quote(spans) => take(spans),
            Block::List(items) => items.iter().for_each(|i| take(&i.spans)),
            Block::Code(_) | Block::Rule | Block::Table { .. } => {}
        }
    }
    out
}

/// A line's spans as plain text (what a search matches against).
pub fn plain(spans: &[Span]) -> String {
    spans.iter().map(Span::text).collect()
}

// ---- blocks ----------------------------------------------------------------------

fn heading(line: &str) -> Option<(u8, &str)> {
    let hashes = line.chars().take_while(|c| *c == '#').count();
    let rest = line[hashes..].strip_prefix(' ')?;
    (1..=6)
        .contains(&hashes)
        .then(|| (hashes.clamp(1, 3) as u8, rest.trim()))
}

fn is_rule(line: &str) -> bool {
    let t = line.trim();
    t.len() >= 3
        && (t.chars().all(|c| c == '-')
            || t.chars().all(|c| c == '*')
            || t.chars().all(|c| c == '_'))
}

/// `(indent, ordered number, text)` of a list line.
fn list_item(line: &str) -> Option<(usize, Option<u32>, &str)> {
    let indent = line.len() - line.trim_start().len();
    let t = line.trim_start();
    for m in ["- ", "* ", "+ "] {
        if let Some(rest) = t.strip_prefix(m) {
            return Some((indent, None, rest));
        }
    }
    let digits = t.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 && digits <= 4 {
        let (num, rest) = t.split_at(digits);
        if let Some(rest) = rest.strip_prefix(". ") {
            return Some((indent, num.parse().ok(), rest));
        }
    }
    None
}

fn cells(line: &str) -> Vec<String> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').unwrap_or(t);
    t.split('|').map(|c| plain(&inlines(c.trim()))).collect()
}

fn is_table_sep(line: &str) -> bool {
    let t = line.trim();
    t.contains('-') && t.starts_with('|') && t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

fn starts_block(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("```")
        || heading(line).is_some()
        || is_rule(line)
        || t.starts_with('>')
        || list_item(line).is_some()
        || t.starts_with('|')
}

/// Parse a page body.
pub fn parse(body: &str) -> Vec<Block> {
    let lines: Vec<&str> = body.lines().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let t = line.trim_start();
        if line.trim().is_empty() {
            i += 1;
        } else if t.starts_with("```") {
            let mut code = Vec::new();
            i += 1;
            while i < lines.len() && !lines[i].trim_start().starts_with("```") {
                code.push(lines[i]);
                i += 1;
            }
            i += 1; // the closing fence (or the end)
            out.push(Block::Code(code.join("\n")));
        } else if let Some((level, text)) = heading(line) {
            out.push(Block::Heading {
                level,
                spans: inlines(text),
            });
            i += 1;
        } else if is_rule(line) {
            out.push(Block::Rule);
            i += 1;
        } else if t.starts_with('>') {
            let mut text = Vec::new();
            while i < lines.len() && lines[i].trim_start().starts_with('>') {
                text.push(lines[i].trim_start().trim_start_matches('>').trim());
                i += 1;
            }
            out.push(Block::Quote(inlines(&text.join(" "))));
        } else if t.starts_with('|') && lines.get(i + 1).is_some_and(|n| is_table_sep(n)) {
            let header = cells(line);
            let n = header.len();
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() && lines[i].trim_start().starts_with('|') {
                let mut row = cells(lines[i]);
                row.resize(n, String::new());
                rows.push(row);
                i += 1;
            }
            out.push(Block::Table { header, rows });
        } else if list_item(line).is_some() {
            // Each item's raw text is kept until the list ends and parsed once:
            // re-parsing the flattened text of a continued item would lose its
            // `code` markup (so a `[[x]]` inside backticks became a link).
            let mut items: Vec<Item> = Vec::new();
            let mut raw: Vec<String> = Vec::new();
            while i < lines.len() {
                let l = lines[i];
                if let Some((indent, number, text)) = list_item(l) {
                    items.push(Item {
                        depth: u8::from(indent >= 2),
                        number,
                        spans: Vec::new(),
                    });
                    raw.push(text.trim().to_string());
                    i += 1;
                } else if !l.trim().is_empty()
                    && l.starts_with("  ")
                    && !items.is_empty()
                    && !starts_block(l)
                {
                    // A continuation line flows into the item above.
                    if let Some(last) = raw.last_mut() {
                        last.push(' ');
                        last.push_str(l.trim());
                    }
                    i += 1;
                } else {
                    break;
                }
            }
            for (item, text) in items.iter_mut().zip(&raw) {
                item.spans = inlines(text.trim());
            }
            out.push(Block::List(items));
        } else {
            let mut text = Vec::new();
            while i < lines.len()
                && !lines[i].trim().is_empty()
                && (text.is_empty() || !starts_block(lines[i]))
            {
                text.push(lines[i].trim());
                i += 1;
            }
            out.push(Block::Para(inlines(&text.join(" "))));
        }
    }
    out
}

// ---- layout ----------------------------------------------------------------------

/// A face the layout measures with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Face {
    /// Running text.
    Body,
    /// Strong running text.
    Bold,
    /// A heading of this level (`1..=3`).
    Heading(u8),
    /// Monospace (code).
    Mono,
}

/// What the layout needs from a text system.
pub trait Measure {
    /// The advance of `text` in `face`.
    fn width(&mut self, text: &str, face: Face) -> f32;
    /// The height of one line in `face`.
    fn line_height(&mut self, face: Face) -> f32;
}

/// How a run is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    /// Body text.
    Plain,
    /// Strong.
    Strong,
    /// Emphasis (drawn in the secondary colour: the faces have no italic).
    Emphasis,
    /// Inline code.
    Code,
    /// A link (underlined, accent).
    Link,
    /// A heading.
    Heading(u8),
    /// A code block's line.
    Block,
    /// A table's heading cell.
    TableHead,
    /// A quotation.
    Quote,
    /// A list bullet or number.
    Marker,
}

/// One positioned run of text.
#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    /// The text.
    pub text: String,
    /// Left edge, relative to the page's left.
    pub x: f32,
    /// Width.
    pub w: f32,
    /// Style.
    pub look: Look,
    /// The link (index into [`Laid::links`]) the run belongs to.
    pub link: Option<usize>,
}

/// One line of laid-out text.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    /// Top, relative to the page's top.
    pub y: f32,
    /// Height.
    pub h: f32,
    /// The runs, left to right.
    pub runs: Vec<Run>,
    /// A rule is drawn instead of text.
    pub rule: bool,
    /// A quote bar or a code block's panel is drawn behind it.
    pub backing: Backing,
    /// The line's text without styling (search highlighting).
    pub plain: String,
}

/// What is painted behind a line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backing {
    /// Nothing.
    None,
    /// A code block's panel.
    Code,
    /// A quote's bar.
    Quote,
}

/// A link of the page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkRef {
    /// Where it goes.
    pub target: Target,
    /// What it says.
    pub label: String,
}

/// A laid-out page.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Laid {
    /// The lines, top to bottom.
    pub lines: Vec<Line>,
    /// The page's links, in reading order.
    pub links: Vec<LinkRef>,
    /// Total height.
    pub height: f32,
}

/// The vertical gap between blocks, as a multiple of the body line height.
const BLOCK_GAP: f32 = 0.6;
/// A list's indent per level, in body-line heights.
const INDENT: f32 = 1.4;

struct Flow<'m> {
    m: &'m mut dyn Measure,
    width: f32,
    y: f32,
    out: Laid,
}

struct Word {
    text: String,
    face: Face,
    look: Look,
    link: Option<usize>,
}

impl Flow<'_> {
    fn gap(&mut self) {
        let h = self.m.line_height(Face::Body);
        if !self.out.lines.is_empty() {
            self.y += (h * BLOCK_GAP).round();
        }
    }

    fn push_line(&mut self, h: f32, runs: Vec<Run>, backing: Backing) {
        let mut plain = String::new();
        let mut end = 0.0f32;
        for r in &runs {
            if !plain.is_empty() && r.x - end > 0.5 {
                plain.push(' ');
            }
            plain.push_str(&r.text);
            end = r.x + r.w;
        }
        self.out.lines.push(Line {
            y: self.y,
            h,
            runs,
            rule: false,
            backing,
            plain,
        });
        self.y += h;
    }

    fn words(&mut self, spans: &[Span], base: Face, base_look: Look, out: &mut Vec<Word>) {
        for s in spans {
            let (text, face, look, link) = match s {
                Span::Text(t) => (t.as_str(), base, base_look, None),
                Span::Bold(t) => (
                    t.as_str(),
                    if base == Face::Body { Face::Bold } else { base },
                    Look::Strong,
                    None,
                ),
                Span::Italic(t) => (t.as_str(), base, Look::Emphasis, None),
                Span::Code(t) => (t.as_str(), Face::Mono, Look::Code, None),
                Span::Link { target, label } => {
                    self.out.links.push(LinkRef {
                        target: target.clone(),
                        label: label.clone(),
                    });
                    (
                        label.as_str(),
                        base,
                        Look::Link,
                        Some(self.out.links.len() - 1),
                    )
                }
            };
            // A span's leading and trailing space survive as a joint with its neighbour.
            let lead = text.starts_with(char::is_whitespace);
            let trail = text.ends_with(char::is_whitespace);
            let ws: Vec<&str> = text.split_whitespace().collect();
            for (i, w) in ws.iter().enumerate() {
                // A word has a space before it when the span began with one, and
                // after it when another word or the span's trailing space follows.
                let glue = if i == 0 && lead { " " } else { "" };
                let after = if i + 1 < ws.len() || trail { " " } else { "" };
                out.push(Word {
                    text: format!("{glue}{w}{after}"),
                    face,
                    look,
                    link,
                });
            }
            if ws.is_empty()
                && trail
                && let Some(last) = out.last_mut()
            {
                last.text.push(' ');
            }
        }
    }

    /// Flow `spans` into lines inside `[x, x + w)`.
    fn paragraph(
        &mut self,
        spans: &[Span],
        base: Face,
        look: Look,
        x: f32,
        w: f32,
        backing: Backing,
    ) {
        let mut words = Vec::new();
        self.words(spans, base, look, &mut words);
        let lh = self.m.line_height(base);
        let space = self.m.width(" ", base);
        let mut runs: Vec<Run> = Vec::new();
        let mut pen = 0.0f32;
        let mut line_h = lh;
        let mut prev_joined = false;
        for word in words {
            let lead_space = word.text.starts_with(' ');
            let trail_space = word.text.ends_with(' ');
            let body = word.text.trim();
            if body.is_empty() {
                continue;
            }
            let ww = self.m.width(body, word.face);
            let need = if runs.is_empty() {
                0.0
            } else if lead_space || !prev_joined {
                space
            } else {
                0.0
            };
            if !runs.is_empty() && pen + need + ww > w {
                self.push_line(line_h, std::mem::take(&mut runs), backing);
                pen = 0.0;
                line_h = lh;
            }
            let gap = if runs.is_empty() {
                0.0
            } else if lead_space || !prev_joined {
                space
            } else {
                0.0
            };
            pen += gap;
            line_h = line_h.max(self.m.line_height(word.face));
            runs.push(Run {
                text: body.to_string(),
                x: x + pen,
                w: ww,
                look: word.look,
                link: word.link,
            });
            pen += ww;
            prev_joined = !trail_space;
        }
        if !runs.is_empty() {
            self.push_line(line_h, runs, backing);
        }
    }
}

/// Flow `blocks` into lines `width` wide.
pub fn layout(blocks: &[Block], width: f32, m: &mut dyn Measure) -> Laid {
    let mut f = Flow {
        m,
        width: width.max(1.0),
        y: 0.0,
        out: Laid::default(),
    };
    let body_h = f.m.line_height(Face::Body);
    let mono_h = f.m.line_height(Face::Mono);
    for b in blocks {
        f.gap();
        match b {
            Block::Heading { level, spans } => {
                // Extra air above a section heading.
                if *level <= 2 && !f.out.lines.is_empty() {
                    f.y += (body_h * BLOCK_GAP).round();
                }
                f.paragraph(
                    spans,
                    Face::Heading(*level),
                    Look::Heading(*level),
                    0.0,
                    f.width,
                    Backing::None,
                );
            }
            Block::Para(spans) => {
                f.paragraph(spans, Face::Body, Look::Plain, 0.0, f.width, Backing::None)
            }
            Block::Quote(spans) => {
                let pad = (body_h * INDENT).round();
                f.paragraph(
                    spans,
                    Face::Body,
                    Look::Quote,
                    pad,
                    f.width - pad,
                    Backing::Quote,
                );
            }
            Block::Code(text) => {
                let pad = (body_h * 0.5).round();
                for l in text.lines() {
                    let w = f.m.width(l, Face::Mono);
                    let run = Run {
                        text: l.to_string(),
                        x: pad,
                        w,
                        look: Look::Block,
                        link: None,
                    };
                    let runs = if l.is_empty() { Vec::new() } else { vec![run] };
                    f.out.lines.push(Line {
                        y: f.y,
                        h: mono_h,
                        runs,
                        rule: false,
                        backing: Backing::Code,
                        plain: l.to_string(),
                    });
                    f.y += mono_h;
                }
            }
            Block::Rule => {
                f.out.lines.push(Line {
                    y: f.y,
                    h: body_h,
                    runs: Vec::new(),
                    rule: true,
                    backing: Backing::None,
                    plain: String::new(),
                });
                f.y += body_h;
            }
            Block::List(items) => {
                let step = (body_h * INDENT).round();
                for it in items {
                    let x0 = f.width.min(step * (f32::from(it.depth) + 1.0));
                    let marker = it
                        .number
                        .map_or_else(|| "\u{2022}".to_string(), |n| format!("{n}."));
                    let before = f.out.lines.len();
                    f.paragraph(
                        &it.spans,
                        Face::Body,
                        Look::Plain,
                        x0,
                        (f.width - x0).max(1.0),
                        Backing::None,
                    );
                    if let Some(first) = f.out.lines.get_mut(before) {
                        let mw = f.m.width(&marker, Face::Body);
                        first.runs.insert(
                            0,
                            Run {
                                text: marker,
                                x: x0 - step + (step - mw).max(0.0) / 2.0,
                                w: mw,
                                look: Look::Marker,
                                link: None,
                            },
                        );
                    }
                }
            }
            Block::Table { header, rows } => {
                let n = header.len().max(1);
                let col_w = f.width / n as f32;
                let pad = (body_h * 0.5).round();
                let emit = |f: &mut Flow<'_>, row: &[String], look: Look| {
                    let face = if look == Look::TableHead {
                        Face::Bold
                    } else {
                        Face::Body
                    };
                    let mut cols: Vec<Vec<String>> = Vec::new();
                    for c in row {
                        let spans = vec![Span::Text(c.clone())];
                        let before = f.out.lines.len();
                        let y0 = f.y;
                        f.paragraph(
                            &spans,
                            face,
                            look,
                            0.0,
                            (col_w - pad).max(1.0),
                            Backing::None,
                        );
                        let made: Vec<String> =
                            f.out.lines.drain(before..).map(|l| l.plain).collect();
                        f.y = y0;
                        cols.push(made);
                    }
                    let lines = cols.iter().map(Vec::len).max().unwrap_or(1).max(1);
                    let lh = f.m.line_height(face);
                    for k in 0..lines {
                        let mut runs = Vec::new();
                        for (ci, c) in cols.iter().enumerate() {
                            if let Some(t) = c.get(k) {
                                let w = f.m.width(t, face);
                                runs.push(Run {
                                    text: t.clone(),
                                    x: ci as f32 * col_w,
                                    w,
                                    look,
                                    link: None,
                                });
                            }
                        }
                        f.push_line(lh, runs, Backing::None);
                    }
                };
                emit(&mut f, header, Look::TableHead);
                for r in rows {
                    emit(&mut f, r, Look::Plain);
                }
            }
        }
    }
    f.out.height = f.y;
    f.out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every glyph is 10 wide and every line 20 tall.
    struct Fixed;

    impl Measure for Fixed {
        fn width(&mut self, text: &str, _: Face) -> f32 {
            text.chars().count() as f32 * 10.0
        }
        fn line_height(&mut self, _: Face) -> f32 {
            20.0
        }
    }

    #[test]
    fn front_matter_is_split_and_a_missing_one_is_all_body() {
        let (m, body) = split_frontmatter(
            "---\nid: sidebar\ntitle: The sidebar\norder: 3\nparent: panel\nactions: [a, b]\n---\n\n# Hi\ntext",
        );
        assert_eq!(
            (
                m.id.as_str(),
                m.title.as_str(),
                m.order,
                m.parent.as_deref()
            ),
            ("sidebar", "The sidebar", 3, Some("panel"))
        );
        assert!(body.trim_start().starts_with("# Hi"), "{body:?}");
        let (m, body) = split_frontmatter("# no front matter");
        assert_eq!(m, Meta::default());
        assert_eq!(body, "# no front matter");
        let (m, body) = split_frontmatter("---\nid: x\nnever closed");
        assert_eq!(m, Meta::default(), "an unterminated header is body text");
        assert!(body.starts_with("---"));
    }

    #[test]
    fn inline_styles_and_links_parse_and_snake_case_stays_literal() {
        let s = inlines(
            "a **bold** and *it* and `code` and [[sidebar|the tree]] and [site](https://x.dev) and snake_case_name",
        );
        assert_eq!(
            s,
            vec![
                Span::Text("a ".into()),
                Span::Bold("bold".into()),
                Span::Text(" and ".into()),
                Span::Italic("it".into()),
                Span::Text(" and ".into()),
                Span::Code("code".into()),
                Span::Text(" and ".into()),
                Span::Link {
                    target: Target::Page("sidebar".into()),
                    label: "the tree".into()
                },
                Span::Text(" and ".into()),
                Span::Link {
                    target: Target::Url("https://x.dev".into()),
                    label: "site".into()
                },
                Span::Text(" and snake_case_name".into()),
            ]
        );
        assert_eq!(
            inlines("_under_ x"),
            vec![Span::Italic("under".into()), Span::Text(" x".into())]
        );
        assert_eq!(
            inlines("2 * 3 and 4 * 5"),
            vec![Span::Text("2 * 3 and 4 * 5".into())],
            "a spaced star is not emphasis"
        );
        assert_eq!(
            inlines("unclosed `tick"),
            vec![Span::Text("unclosed `tick".into())]
        );
        assert!(plain(&s).len() > 20);
    }

    #[test]
    fn blocks_parse() {
        let md = "# Title\n\nSome *text*\nacross two lines.\n\n- one\n- two\n  continued\n  - nested\n1. first\n2. second\n\n```sh\nls -la\n\ncd ..\n```\n\n> quoted\n> text\n\n---\n\n| A | B |\n|---|---|\n| 1 | `x` |\n| 2 |\n";
        let b = parse(md);
        assert!(matches!(&b[0], Block::Heading { level: 1, .. }));
        assert_eq!(
            b[1],
            Block::Para(vec![
                Span::Text("Some ".into()),
                Span::Italic("text".into()),
                Span::Text(" across two lines.".into())
            ])
        );
        let Block::List(items) = &b[2] else {
            panic!("{:?}", b[2])
        };
        assert_eq!(items.len(), 5);
        assert_eq!(plain(&items[1].spans), "two continued");
        assert_eq!((items[2].depth, items[2].number), (1, None));
        assert_eq!((items[3].number, items[4].number), (Some(1), Some(2)));
        assert_eq!(b[3], Block::Code("ls -la\n\ncd ..".into()));
        assert_eq!(b[4], Block::Quote(vec![Span::Text("quoted text".into())]));
        assert_eq!(b[5], Block::Rule);
        assert_eq!(
            b[6],
            Block::Table {
                header: vec!["A".into(), "B".into()],
                rows: vec![
                    vec!["1".into(), "x".into()],
                    vec!["2".into(), String::new()]
                ]
            }
        );
    }

    #[test]
    fn the_parser_is_total() {
        for src in [
            "",
            "\n\n",
            "```",
            "|",
            "| a |\n",
            "# ",
            "####### x",
            "- ",
            "> ",
            "**",
            "[[",
            "[x](",
            "`",
            "1. ",
            "---",
            "|a|\n|-|",
        ] {
            let _ = parse(src);
            let _ = inlines(src);
        }
    }

    #[test]
    fn paragraphs_wrap_at_the_width_and_every_line_fits() {
        let blocks = parse("one two three four five six seven eight nine ten");
        let laid = layout(&blocks, 100.0, &mut Fixed);
        assert!(laid.lines.len() > 1);
        for l in &laid.lines {
            let right = l.runs.iter().map(|r| r.x + r.w).fold(0.0, f32::max);
            assert!(right <= 100.0 + 0.01, "{l:?}");
        }
        let all: Vec<&str> = laid
            .lines
            .iter()
            .flat_map(|l| l.runs.iter().map(|r| r.text.as_str()))
            .collect();
        assert_eq!(
            all.join(" "),
            "one two three four five six seven eight nine ten"
        );
        assert_eq!(laid.height, laid.lines.iter().map(|l| l.h).sum::<f32>());
    }

    #[test]
    fn words_of_one_span_are_a_space_apart_and_punctuation_hugs_its_word() {
        let laid = layout(&parse("one two **bold**, three"), 1000.0, &mut Fixed);
        let runs = &laid.lines[0].runs;
        let at: Vec<(&str, f32)> = runs.iter().map(|r| (r.text.as_str(), r.x)).collect();
        // Every glyph is 10 wide and a space is 10: "one" 0..30, "two" 40..70, "bold" 80..120,
        // "," follows with no space, "three" a space after that.
        assert_eq!(
            at,
            vec![
                ("one", 0.0),
                ("two", 40.0),
                ("bold", 80.0),
                (",", 120.0),
                ("three", 140.0)
            ]
        );
    }

    #[test]
    fn lines_do_not_overlap_and_links_are_collected_in_order() {
        let blocks = parse(
            "# Head\n\nSee [[sidebar]] and [docs](https://x.dev).\n\n- item with [[panel|tree]]\n\n```\ncode\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n",
        );
        let laid = layout(&blocks, 400.0, &mut Fixed);
        for w in laid.lines.windows(2) {
            assert!(
                w[1].y >= w[0].y + w[0].h - 0.01,
                "{:?} then {:?}",
                w[0],
                w[1]
            );
        }
        assert_eq!(
            laid.links,
            vec![
                LinkRef {
                    target: Target::Page("sidebar".into()),
                    label: "sidebar".into()
                },
                LinkRef {
                    target: Target::Url("https://x.dev".into()),
                    label: "docs".into()
                },
                LinkRef {
                    target: Target::Page("panel".into()),
                    label: "tree".into()
                },
            ]
        );
        let linked: Vec<usize> = laid
            .lines
            .iter()
            .flat_map(|l| l.runs.iter().filter_map(|r| r.link))
            .collect();
        assert_eq!(linked, vec![0, 1, 2]);
        // The measurer-free list a key handler reads is the same list.
        assert_eq!(links_of(&blocks), laid.links);
    }

    #[test]
    fn list_items_get_a_marker_and_code_keeps_its_blank_lines() {
        let laid = layout(&parse("- a\n1. b\n\n```\nx\n\ny\n```"), 400.0, &mut Fixed);
        assert_eq!(laid.lines[0].runs[0].look, Look::Marker);
        assert_eq!(laid.lines[0].runs[0].text, "\u{2022}");
        assert_eq!(laid.lines[1].runs[0].text, "1.");
        let code: Vec<&Line> = laid
            .lines
            .iter()
            .filter(|l| l.backing == Backing::Code)
            .collect();
        assert_eq!(code.len(), 3, "the blank line is kept");
        assert!(code[1].runs.is_empty());
    }

    #[test]
    fn a_table_lays_its_cells_in_columns_and_wraps_long_cells() {
        let laid = layout(
            &parse(
                "| key | meaning |\n|---|---|\n| a | a very long cell that has to wrap onto lines |\n",
            ),
            300.0,
            &mut Fixed,
        );
        assert!(laid.lines.len() >= 3, "{}", laid.lines.len());
        let xs: Vec<f32> = laid.lines[0].runs.iter().map(|r| r.x).collect();
        assert_eq!(xs, vec![0.0, 150.0], "two equal columns");
        assert_eq!(laid.lines[0].runs[0].look, Look::TableHead);
    }

    #[test]
    fn a_zero_width_still_terminates() {
        let laid = layout(&parse("word another"), 0.0, &mut Fixed);
        assert_eq!(
            laid.lines.len(),
            2,
            "one word per line, never an infinite loop"
        );
    }
}
