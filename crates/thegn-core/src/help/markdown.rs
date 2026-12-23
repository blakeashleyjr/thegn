//! A deliberately small markdown subset for help pages — no dependency, no
//! HTML, no surprises. Anything the grammar doesn't recognize degrades to
//! literal text; the parser never fails and never panics.
//!
//! Blocks: `#`/`##`/`###` headings, fenced code, `-`/`*`/`1.` lists (one
//! nesting level via 2-space indent, indented continuation lines flow into
//! the item), `>` quotes, `---` rules, pipe tables, paragraphs.
//! A line that starts with `<!--` opens a reviewer comment that runs to the
//! first line containing `-->`; it is dropped, never rendered or searched.
//! Inlines: `**bold**`, `*italic*` / `_italic_` (underscores only at word
//! boundaries, so `snake_case` identifiers stay literal — prettier rewrites
//! emphasis to underscores, so both spellings must parse), `` `code` ``,
//! `[label](url)` external links, and `[[page-id]]` / `[[page-id|label]]`
//! internal links.

/// Where a link points: another help page (validated by the registry) or an
/// external URL (surfaced, not followed, by the TUI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkTarget {
    Page(String),
    Url(String),
}

/// A styled run within a line of text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inline {
    Text(String),
    Bold(String),
    Italic(String),
    Code(String),
    Link { target: LinkTarget, label: String },
}

/// One list bullet. `depth` is 0 for top-level items, 1 for the single
/// supported nesting level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListItem {
    pub depth: u8,
    pub ordered: bool,
    pub spans: Vec<Inline>,
}

/// A block-level element of a help page body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    /// `level` is clamped to 1..=3.
    Heading {
        level: u8,
        spans: Vec<Inline>,
    },
    Para(Vec<Inline>),
    Code {
        lang: String,
        text: String,
    },
    List(Vec<ListItem>),
    Quote(Vec<Inline>),
    Rule,
    /// A pipe table. `header` and every row hold one cell per column; the
    /// parser pads short rows and truncates long ones so `header.len()` is
    /// the column count for the whole block.
    Table {
        header: Vec<Vec<Inline>>,
        rows: Vec<Vec<Vec<Inline>>>,
    },
}

/// Split one pipe-table line into raw cell texts. Leading/trailing pipes are
/// optional; `\|` escapes a literal pipe inside a cell.
fn table_cells(line: &str) -> Vec<String> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = match t.strip_suffix('|') {
        Some(without) => {
            let backslashes = without
                .bytes()
                .rev()
                .take_while(|&b| b == b'\\')
                .count();
            if backslashes.is_multiple_of(2) {
                without
            } else {
                t
            }
        }
        None => t,
    };
    let mut cells = vec![String::new()];
    let mut escaped = false;
    for c in t.chars() {
        match c {
            '\\' if !escaped => escaped = true,
            '|' if !escaped => cells.push(String::new()),
            _ => {
                // A backslash before anything but `|` stays literal.
                if escaped && c != '|' {
                    cells.last_mut().expect("non-empty").push('\\');
                }
                escaped = false;
                cells.last_mut().expect("non-empty").push(c);
            }
        }
    }
    if escaped {
        cells.last_mut().expect("non-empty").push('\\');
    }
    cells.into_iter().map(|c| c.trim().to_string()).collect()
}

/// Is this the `| --- | :--: |` delimiter row under a table header?
/// Every cell must be dashes with optional leading/trailing colons.
fn is_table_delimiter(line: &str) -> bool {
    let cells = table_cells(line);
    if cells.len() < 2 {
        return false;
    }
    cells.iter().all(|c| {
        let c = c.strip_prefix(':').unwrap_or(c);
        let c = c.strip_suffix(':').unwrap_or(c);
        !c.is_empty() && c.chars().all(|ch| ch == '-')
    })
}

/// Does `line` (plus the line after it) open a table? A table needs a header
/// row of >= 2 cells followed by a delimiter row with the same cell count —
/// anything less falls through to the paragraph rule, so a stray `|` in prose
/// is never mistaken for a table.
fn starts_table(line: &str, next: Option<&str>) -> bool {
    if !line.contains('|') {
        return false;
    }
    let Some(next) = next else { return false };
    if !is_table_delimiter(next) {
        return false;
    }
    table_cells(line).len() == table_cells(next).len() && table_cells(line).len() >= 2
}

/// `- item` / `* item` / `12. item`, with a 2-space indent marking depth 1.
fn list_item(line: &str) -> Option<(u8, bool, &str)> {
    let indent = line.len() - line.trim_start().len();
    let depth = u8::from(indent >= 2);
    let t = line.trim_start();
    if let Some(rest) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
        return Some((depth, false, rest.trim_start()));
    }
    let digits = t.chars().take_while(char::is_ascii_digit).count();
    if digits > 0
        && let Some(rest) = t[digits..].strip_prefix(". ")
    {
        return Some((depth, true, rest.trim_start()));
    }
    None
}

fn is_rule(t: &str) -> bool {
    t.len() >= 3 && t.chars().all(|c| c == '-')
}

/// Does this line open a non-paragraph block? (Used to end a paragraph run.)
/// `next` is the following line, needed only to recognize a table header.
fn starts_block(t: &str, next: Option<&str>) -> bool {
    t.starts_with("```")
        || t.starts_with('>')
        || t.starts_with("<!--")
        || is_rule(t)
        || list_item(t).is_some()
        || heading_level(t).is_some()
        || starts_table(t, next)
}

/// `(level, rest)` for `# `-style headings; `####`+ clamps to 3.
fn heading_level(t: &str) -> Option<(u8, &str)> {
    let hashes = t.chars().take_while(|&c| c == '#').count();
    if hashes == 0 {
        return None;
    }
    let rest = &t[hashes..];
    let rest = rest.strip_prefix(' ')?;
    Some((hashes.min(3) as u8, rest.trim_start()))
}

/// Parse a page body into blocks. Total: no input fails.
pub fn parse(body: &str) -> Vec<Block> {
    let lines: Vec<&str> = body.lines().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim_end();
        let t = line.trim_start();
        if t.is_empty() {
            i += 1;
            continue;
        }
        // Reviewer comment (e.g. a page's proof notes) — dropped through the
        // first line that closes it, or to EOF if it never closes.
        if t.starts_with("<!--") {
            while i < lines.len() {
                let closes = lines[i].contains("-->");
                i += 1;
                if closes {
                    break;
                }
            }
            continue;
        }
        // Fenced code — everything verbatim until the closing fence (or EOF).
        if let Some(rest) = t.strip_prefix("```") {
            let lang = rest.trim().to_string();
            let mut text = String::new();
            i += 1;
            let mut first = true;
            while i < lines.len() && lines[i].trim() != "```" {
                if !first {
                    text.push('\n');
                }
                text.push_str(lines[i].trim_end());
                first = false;
                i += 1;
            }
            if i < lines.len() {
                i += 1; // consume the closing fence
            }
            out.push(Block::Code { lang, text });
            continue;
        }
        if let Some((level, rest)) = heading_level(t) {
            out.push(Block::Heading {
                level,
                spans: inlines(rest),
            });
            i += 1;
            continue;
        }
        if is_rule(t) {
            out.push(Block::Rule);
            i += 1;
            continue;
        }
        // Quote — contiguous `>` lines flow into one block.
        if t.starts_with('>') {
            let mut parts: Vec<&str> = Vec::new();
            while i < lines.len() {
                let qt = lines[i].trim_start();
                let Some(inner) = qt.strip_prefix('>') else {
                    break;
                };
                let inner = inner.strip_prefix(' ').unwrap_or(inner).trim_end();
                if !inner.is_empty() {
                    parts.push(inner);
                }
                i += 1;
            }
            out.push(Block::Quote(inlines(&parts.join(" "))));
            continue;
        }
        // Table — a header row, a delimiter row, then body rows until a line
        // that isn't a pipe row. Ragged rows are padded/truncated to the
        // header's column count so the renderer can assume a rectangle.
        if starts_table(t, lines.get(i + 1).map(|l| l.trim())) {
            let header: Vec<Vec<Inline>> = table_cells(t).iter().map(|c| inlines(c)).collect();
            let cols = header.len();
            i += 2; // header + delimiter
            let mut rows: Vec<Vec<Vec<Inline>>> = Vec::new();
            while i < lines.len() {
                let rt = lines[i].trim();
                if rt.is_empty() || !rt.contains('|') || starts_block(rt, None) {
                    break;
                }
                let mut cells: Vec<Vec<Inline>> =
                    table_cells(rt).iter().map(|c| inlines(c)).collect();
                cells.resize(cols, Vec::new());
                rows.push(cells);
                i += 1;
            }
            out.push(Block::Table { header, rows });
            continue;
        }
        // List — contiguous bullet lines form one block; an indented
        // non-bullet line flows into the item above it (the hanging-indent
        // wrap style prettier produces).
        if list_item(line).is_some() {
            let mut items: Vec<(u8, bool, String)> = Vec::new();
            while i < lines.len() {
                let raw = lines[i].trim_end();
                if raw.trim_start().starts_with("<!--") {
                    break;
                }
                if let Some((depth, ordered, rest)) = list_item(raw) {
                    items.push((depth, ordered, rest.to_string()));
                    i += 1;
                    continue;
                }
                if raw.starts_with(' ')
                    && !raw.trim().is_empty()
                    && let Some(last) = items.last_mut()
                {
                    last.2.push(' ');
                    last.2.push_str(raw.trim());
                    i += 1;
                    continue;
                }
                break;
            }
            out.push(Block::List(
                items
                    .into_iter()
                    .map(|(depth, ordered, text)| ListItem {
                        depth,
                        ordered,
                        spans: inlines(&text),
                    })
                    .collect(),
            ));
            continue;
        }
        // Paragraph — run until a blank line or the start of another block.
        let mut parts = vec![t];
        i += 1;
        while i < lines.len() {
            let next = lines[i].trim_end().trim_start();
            if next.is_empty() || starts_block(next, lines.get(i + 1).map(|l| l.trim())) {
                break;
            }
            parts.push(next);
            i += 1;
        }
        out.push(Block::Para(inlines(&parts.join(" "))));
    }
    out
}

/// Parse inline markup within one logical line. Unclosed or empty markers
/// degrade to literal text.
pub fn inlines(text: &str) -> Vec<Inline> {
    fn flush(buf: &mut String, out: &mut Vec<Inline>) {
        if !buf.is_empty() {
            out.push(Inline::Text(std::mem::take(buf)));
        }
    }
    fn emphasis_ok(inner: &str) -> bool {
        !inner.is_empty()
            && !inner.starts_with(char::is_whitespace)
            && !inner.ends_with(char::is_whitespace)
    }

    let mut out = Vec::new();
    let mut buf = String::new();
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        // [[page-id]] / [[page-id|label]]
        if let Some(after) = rest.strip_prefix("[[")
            && let Some(end) = after.find("]]")
        {
            let inner = &after[..end];
            let (id, label) = match inner.split_once('|') {
                Some((a, b)) => (a.trim(), b.trim()),
                None => (inner.trim(), inner.trim()),
            };
            if super::frontmatter::valid_id(id) && !label.is_empty() {
                flush(&mut buf, &mut out);
                out.push(Inline::Link {
                    target: LinkTarget::Page(id.to_string()),
                    label: label.to_string(),
                });
                i += 2 + end + 2;
                continue;
            }
        }
        // **bold**
        if let Some(after) = rest.strip_prefix("**")
            && let Some(end) = after.find("**")
        {
            let inner = &after[..end];
            if emphasis_ok(inner) {
                flush(&mut buf, &mut out);
                out.push(Inline::Bold(inner.to_string()));
                i += 2 + end + 2;
                continue;
            }
        }
        // ``code with a ` inside`` — the double-backtick span, the only way to
        // show a backtick key in code. One padding space on either side is
        // dropped, so ``Alt-` `` reads as the chord itself.
        if let Some(after) = rest.strip_prefix("``")
            && !after.starts_with('`')
            && let Some(end) = after.find("``")
        {
            let raw = &after[..end];
            let inner = raw.strip_prefix(' ').unwrap_or(raw);
            let inner = inner.strip_suffix(' ').unwrap_or(inner);
            if !inner.trim().is_empty() {
                flush(&mut buf, &mut out);
                out.push(Inline::Code(inner.to_string()));
                i += 2 + end + 2;
                continue;
            }
        }
        // `code`
        if let Some(after) = rest.strip_prefix('`')
            && let Some(end) = after.find('`')
        {
            let inner = &after[..end];
            if !inner.is_empty() {
                flush(&mut buf, &mut out);
                out.push(Inline::Code(inner.to_string()));
                i += 1 + end + 1;
                continue;
            }
        }
        // [label](url)
        if rest.starts_with('[')
            && !rest.starts_with("[[")
            && let Some(close) = rest.find("](")
        {
            let label = &rest[1..close];
            if let Some(paren) = rest[close + 2..].find(')') {
                let url = &rest[close + 2..close + 2 + paren];
                if !label.is_empty() && !url.is_empty() && !label.contains('[') {
                    flush(&mut buf, &mut out);
                    out.push(Inline::Link {
                        target: LinkTarget::Url(url.to_string()),
                        label: label.to_string(),
                    });
                    i += close + 2 + paren + 1;
                    continue;
                }
            }
        }
        // *italic* (checked after ** so a bold opener never half-matches)
        if rest.starts_with('*')
            && !rest.starts_with("**")
            && let Some(end) = rest[1..].find('*')
        {
            let inner = &rest[1..1 + end];
            if emphasis_ok(inner) {
                flush(&mut buf, &mut out);
                out.push(Inline::Italic(inner.to_string()));
                i += 1 + end + 1;
                continue;
            }
        }
        // _italic_ — only at word boundaries, so `worktrees_dir` stays text:
        // the opener can't follow an alphanumeric, the closer can't precede one.
        if rest.starts_with('_')
            && text[..i]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_alphanumeric())
            && let Some(end) = rest[1..].find('_')
        {
            let inner = &rest[1..1 + end];
            let after = rest[1 + end + 1..].chars().next();
            if emphasis_ok(inner) && after.is_none_or(|c| !c.is_alphanumeric()) {
                flush(&mut buf, &mut out);
                out.push(Inline::Italic(inner.to_string()));
                i += 1 + end + 1;
                continue;
            }
        }
        let ch = rest.chars().next().expect("i is on a char boundary");
        buf.push(ch);
        i += ch.len_utf8();
    }
    flush(&mut buf, &mut out);
    out
}

/// The unstyled text of a span run — search corpus, TOC labels, snippets.
pub fn plain(spans: &[Inline]) -> String {
    spans
        .iter()
        .map(|s| match s {
            Inline::Text(t) | Inline::Bold(t) | Inline::Italic(t) | Inline::Code(t) => t.as_str(),
            Inline::Link { label, .. } => label.as_str(),
        })
        .collect()
}

/// Every link target in a parsed body, in document order (registry
/// validation walks this).
pub fn links(blocks: &[Block]) -> Vec<&LinkTarget> {
    fn from_spans<'a>(spans: &'a [Inline], out: &mut Vec<&'a LinkTarget>) {
        for s in spans {
            if let Inline::Link { target, .. } = s {
                out.push(target);
            }
        }
    }
    let mut out = Vec::new();
    for b in blocks {
        match b {
            Block::Heading { spans, .. } | Block::Para(spans) | Block::Quote(spans) => {
                from_spans(spans, &mut out);
            }
            Block::List(items) => {
                for it in items {
                    from_spans(&it.spans, &mut out);
                }
            }
            Block::Table { header, rows } => {
                for cell in header.iter().chain(rows.iter().flatten()) {
                    from_spans(cell, &mut out);
                }
            }
            Block::Code { .. } | Block::Rule => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> Inline {
        Inline::Text(s.to_string())
    }

    #[test]
    fn headings_clamp_and_parse_inlines() {
        let blocks = parse("# One\n## Two\n### Three\n#### Four\n# **Bold** title\n");
        assert_eq!(blocks.len(), 5);
        for (i, want) in [1u8, 2, 3, 3].iter().enumerate() {
            let Block::Heading { level, .. } = &blocks[i] else {
                panic!("{blocks:?}")
            };
            assert_eq!(level, want);
        }
        let Block::Heading { spans, .. } = &blocks[4] else {
            panic!()
        };
        assert_eq!(spans[0], Inline::Bold("Bold".into()));
    }

    #[test]
    fn hashtag_without_space_is_a_paragraph() {
        let blocks = parse("#nospace\n");
        assert_eq!(blocks, vec![Block::Para(vec![text("#nospace")])]);
    }

    #[test]
    fn paragraphs_join_lines_and_split_on_blanks() {
        let blocks = parse("one\ntwo\n\nthree\n");
        assert_eq!(
            blocks,
            vec![
                Block::Para(vec![text("one two")]),
                Block::Para(vec![text("three")])
            ]
        );
    }

    #[test]
    fn paragraph_ends_where_a_block_starts() {
        let blocks = parse("prose\n- item\n");
        assert_eq!(blocks.len(), 2);
        assert!(matches!(&blocks[1], Block::List(items) if items.len() == 1));
    }

    #[test]
    fn fenced_code_is_verbatim() {
        let blocks = parse("```toml\nkey = 1   \n\n  indented\n```\nafter\n");
        assert_eq!(
            blocks[0],
            Block::Code {
                lang: "toml".into(),
                text: "key = 1\n\n  indented".into()
            }
        );
        assert_eq!(blocks[1], Block::Para(vec![text("after")]));
    }

    #[test]
    fn unclosed_fence_takes_the_rest() {
        let blocks = parse("```\nhello\nworld");
        assert_eq!(
            blocks,
            vec![Block::Code {
                lang: String::new(),
                text: "hello\nworld".into()
            }]
        );
    }

    #[test]
    fn empty_fence() {
        let blocks = parse("```\n```\n");
        assert_eq!(
            blocks,
            vec![Block::Code {
                lang: String::new(),
                text: String::new()
            }]
        );
    }

    #[test]
    fn lists_with_nesting_and_ordering() {
        let blocks = parse("- a\n- b\n  - b1\n1. c\n");
        let Block::List(items) = &blocks[0] else {
            panic!("{blocks:?}")
        };
        assert_eq!(items.len(), 4);
        assert_eq!((items[0].depth, items[0].ordered), (0, false));
        assert_eq!((items[2].depth, items[2].ordered), (1, false));
        assert_eq!((items[3].depth, items[3].ordered), (0, true));
        assert_eq!(plain(&items[2].spans), "b1");
    }

    #[test]
    fn quotes_flow_contiguous_lines() {
        let blocks = parse("> tip: use\n> the queue\nplain\n");
        assert_eq!(blocks[0], Block::Quote(vec![text("tip: use the queue")]));
        assert_eq!(blocks[1], Block::Para(vec![text("plain")]));
    }

    /// The shape the generated Keybindings page emits.
    #[test]
    fn table_parses_header_and_rows() {
        let blocks = parse("| Key | Action |\n| --- | --- |\n| `Alt-n` | Split down |\n");
        let Block::Table { header, rows } = &blocks[0] else {
            panic!("expected a table, got {blocks:?}");
        };
        assert_eq!(header, &vec![vec![text("Key")], vec![text("Action")]]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0], vec![Inline::Code("Alt-n".into())]);
        assert_eq!(rows[0][1], vec![text("Split down")]);
    }

    /// Outer pipes are optional and alignment colons are accepted.
    #[test]
    fn table_accepts_bare_pipes_and_alignment() {
        let blocks = parse("a | b\n:--- | ---:\n1 | 2\n");
        let Block::Table { header, rows } = &blocks[0] else {
            panic!("expected a table, got {blocks:?}");
        };
        assert_eq!(header.len(), 2);
        assert_eq!(rows[0][1], vec![text("2")]);
    }

    /// Ragged rows are padded/truncated to the header's column count so the
    /// renderer can assume a rectangle.
    #[test]
    fn table_rows_are_rectangular() {
        let blocks = parse("| a | b | c |\n| - | - | - |\n| 1 |\n| 1 | 2 | 3 | 4 |\n");
        let Block::Table { header, rows } = &blocks[0] else {
            panic!("expected a table");
        };
        assert_eq!(header.len(), 3);
        assert!(rows.iter().all(|r| r.len() == 3), "{rows:?}");
        assert_eq!(rows[0][1], Vec::<Inline>::new(), "short row padded");
    }

    /// A pipe in prose must never be mistaken for a table — the delimiter row
    /// is what makes it one. Degrading to a paragraph is the total-parser rule.
    #[test]
    fn pipes_without_a_delimiter_row_stay_prose() {
        let blocks = parse("use a | b pipeline\nand more text\n");
        assert_eq!(
            blocks,
            vec![Block::Para(vec![text("use a | b pipeline and more text")])]
        );
        // A header with no following delimiter is also just prose.
        let blocks = parse("| a | b |\nplain\n");
        assert!(matches!(&blocks[0], Block::Para(_)), "{blocks:?}");
    }

    /// `\|` is a literal pipe inside a cell, not a column break.
    #[test]
    fn escaped_pipe_stays_in_the_cell() {
        let blocks = parse("| a | b |\n| - | - |\n| x \\| y | z |\n");
        let Block::Table { rows, .. } = &blocks[0] else {
            panic!("expected a table");
        };
        assert_eq!(rows[0][0], vec![text("x | y")]);
        assert_eq!(rows[0][1], vec![text("z")]);
    }

    #[test]
    fn escaped_final_pipe_and_trailing_backslash_stay_in_the_cell() {
        assert_eq!(
            table_cells("a | b \\"),
            vec!["a".to_string(), "b \\".to_string()]
        );
        assert_eq!(
            table_cells("a | b \\|"),
            vec!["a".to_string(), "b |".to_string()]
        );
        assert_eq!(
            table_cells("| a | b \\|"),
            vec!["a".to_string(), "b |".to_string()]
        );
    }

    #[test]
    fn table_stops_before_another_block_with_a_pipe() {
        let blocks = parse("| a | b |\n| - | - |\n| 1 | 2 |\n> quote | text\n");
        let Block::Table { rows, .. } = &blocks[0] else {
            panic!("expected a table, got {blocks:?}");
        };
        assert_eq!(rows.len(), 1, "{blocks:?}");
        assert_eq!(blocks.len(), 2, "{blocks:?}");
        assert!(matches!(&blocks[1], Block::Quote(spans) if plain(spans) == "quote | text"));
    }

    /// Links in cells are reachable by the registry's validator, so they must
    /// be walked by `links()`.
    #[test]
    fn table_cell_links_are_collected() {
        let blocks = parse("| a | b |\n| - | - |\n| [[sidebar]] | [x](http://e.com) |\n");
        let found: Vec<LinkTarget> = links(&blocks).into_iter().cloned().collect();
        assert_eq!(
            found,
            vec![
                LinkTarget::Page("sidebar".into()),
                LinkTarget::Url("http://e.com".into())
            ]
        );
    }

    #[test]
    fn rule_vs_list_vs_frontmatterish() {
        let blocks = parse("---\n--\n- x\n");
        assert_eq!(blocks[0], Block::Rule);
        // "--" is too short for a rule → paragraph text.
        assert_eq!(blocks[1], Block::Para(vec![text("--")]));
        assert!(matches!(&blocks[2], Block::List(_)));
    }

    #[test]
    fn inline_bold_italic_code() {
        assert_eq!(
            inlines("a **b** *c* `d` e"),
            vec![
                text("a "),
                Inline::Bold("b".into()),
                text(" "),
                Inline::Italic("c".into()),
                text(" "),
                Inline::Code("d".into()),
                text(" e"),
            ]
        );
    }

    #[test]
    fn inline_links() {
        assert_eq!(
            inlines("see [[merge-queue]] and [[sidebar|the tree]] or [docs](https://x.dev)"),
            vec![
                text("see "),
                Inline::Link {
                    target: LinkTarget::Page("merge-queue".into()),
                    label: "merge-queue".into()
                },
                text(" and "),
                Inline::Link {
                    target: LinkTarget::Page("sidebar".into()),
                    label: "the tree".into()
                },
                text(" or "),
                Inline::Link {
                    target: LinkTarget::Url("https://x.dev".into()),
                    label: "docs".into()
                },
            ]
        );
    }

    #[test]
    fn unclosed_markers_degrade_to_text() {
        assert_eq!(inlines("**open"), vec![text("**open")]);
        assert_eq!(inlines("`tick"), vec![text("`tick")]);
        assert_eq!(inlines("[[bad"), vec![text("[[bad")]);
        assert_eq!(inlines("[label](open"), vec![text("[label](open")]);
        assert_eq!(inlines("2 * 3 * 4"), vec![text("2 * 3 * 4")]);
        // Empty emphasis is literal.
        assert_eq!(inlines("****"), vec![text("****")]);
        assert_eq!(inlines("``"), vec![text("``")]);
    }

    /// `quick-reference.md` documents the backtick chord as ``Alt-` ``; a
    /// single-backtick-only parser read it as a stray tick, `Alt-` in code
    /// and two more stray ticks.
    #[test]
    fn double_backtick_span_holds_a_backtick() {
        assert_eq!(
            inlines("press ``Alt-` `` now"),
            vec![text("press "), Inline::Code("Alt-`".into()), text(" now")]
        );
        assert_eq!(inlines("`` ` ``"), vec![Inline::Code("`".into())]);
        assert_eq!(inlines("`` x"), vec![text("`` x")]);
    }

    #[test]
    fn wikilink_with_bad_id_is_literal() {
        assert_eq!(inlines("[[Not An Id]]"), vec![text("[[Not An Id]]")]);
        assert_eq!(inlines("[[x|]]"), vec![text("[[x|]]")]);
    }

    #[test]
    fn backticked_wikilink_stays_code() {
        // config_ref leans on this: `[[actions]]` in prose must not become a link.
        assert_eq!(
            inlines("`[[actions]]`"),
            vec![Inline::Code("[[actions]]".into())]
        );
    }

    #[test]
    fn underscore_italics_only_at_word_boundaries() {
        // prettier rewrites emphasis to underscores; both spellings parse.
        assert_eq!(
            inlines("a _b c_ d"),
            vec![text("a "), Inline::Italic("b c".into()), text(" d")]
        );
        assert_eq!(inlines("_lead_"), vec![Inline::Italic("lead".into())]);
        // Word-internal underscores stay literal.
        assert_eq!(
            inlines("worktrees_dir stays"),
            vec![text("worktrees_dir stays")]
        );
        assert_eq!(inlines("_foo_bar"), vec![text("_foo_bar")]);
        assert_eq!(inlines("x_y_z"), vec![text("x_y_z")]);
    }

    #[test]
    fn list_continuation_lines_flow_into_the_item() {
        let blocks = parse("- first item that\n  wraps onward\n- second\n");
        let Block::List(items) = &blocks[0] else {
            panic!("{blocks:?}")
        };
        assert_eq!(items.len(), 2);
        assert_eq!(plain(&items[0].spans), "first item that wraps onward");
        assert_eq!(plain(&items[1].spans), "second");
        // Nested items are still items, not continuations.
        let blocks = parse("- top\n  - nested\n    nested wrap\n");
        let Block::List(items) = &blocks[0] else {
            panic!("{blocks:?}")
        };
        assert_eq!(items.len(), 2);
        assert_eq!(plain(&items[1].spans), "nested nested wrap");
    }

    #[test]
    fn snake_case_is_untouched() {
        assert_eq!(
            inlines("worktrees_dir and base_branch"),
            vec![text("worktrees_dir and base_branch")]
        );
    }

    #[test]
    fn multibyte_text_survives() {
        let spans = inlines("naïve — **強調** done");
        assert_eq!(
            spans,
            vec![text("naïve — "), Inline::Bold("強調".into()), text(" done")]
        );
        assert_eq!(plain(&spans), "naïve — 強調 done");
    }

    #[test]
    fn links_walks_every_container() {
        let blocks = parse(
            "# see [[a]]\npara [[b]]\n- item [[c]]\n> quote [[d]]\n```\n[[not-a-link]]\n```\n",
        );
        let ids: Vec<String> = links(&blocks)
            .into_iter()
            .map(|t| match t {
                LinkTarget::Page(p) => p.clone(),
                LinkTarget::Url(u) => u.clone(),
            })
            .collect();
        assert_eq!(ids, vec!["a", "b", "c", "d"]);
    }

    #[test]
    fn html_comments_are_dropped() {
        let body = "Intro line.\n<!-- proof: a::b -->\n\n<!--\n  proof: c::d\n-->\n- item\n<!-- unclosed\nnever shown";
        assert_eq!(
            parse(body),
            vec![
                Block::Para(vec![text("Intro line.")]),
                Block::List(vec![ListItem {
                    depth: 0,
                    ordered: false,
                    spans: vec![text("item")],
                }]),
            ]
        );
        // A comment immediately after a table is not a table body row, even
        // though it contains a pipe.
        assert_eq!(
            parse("| a | b |\n| - | - |\n| 1 | 2 |\n<!-- proof: a | b -->"),
            vec![Block::Table {
                header: vec![vec![text("a")], vec![text("b")]],
                rows: vec![vec![vec![text("1")], vec![text("2")]]],
            }]
        );
        // An indented comment immediately after a list item is not list
        // continuation text.
        assert_eq!(
            parse("- item\n  <!-- proof: c -->"),
            vec![Block::List(vec![ListItem {
                depth: 0,
                ordered: false,
                spans: vec![text("item")],
            }])]
        );
        // Inside a fence a comment is code, kept verbatim.
        assert_eq!(
            parse("```\n<!-- kept -->\n```"),
            vec![Block::Code {
                lang: String::new(),
                text: "<!-- kept -->".into(),
            }]
        );
    }

    #[test]
    fn empty_body_parses_to_nothing() {
        assert!(parse("").is_empty());
        assert!(parse("\n\n\n").is_empty());
    }
}
