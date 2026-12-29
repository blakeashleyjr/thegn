//! The generated config-reference help page.
//!
//! `config/config.toml.example` documents every key inline and is already
//! embedded in the binary; regenerating the reference from it at runtime
//! means the help page *cannot* drift from the shipped example. The
//! transform is structural, not semantic: each `[table]` becomes a section
//! whose prose is the comment block immediately above the header, and the
//! table's keys (with their inline comments) become a fenced `toml` block.

use std::fmt::Write as _;
/// The page id the generated reference is registered under.
pub const PAGE_ID: &str = "config-reference";

struct Section {
    /// `[table]` header line, or "General" for pre-table top-level keys.
    title: String,
    /// Comment block above the header, `#`-stripped.
    prose: Vec<String>,
    /// Verbatim TOML (keys + their comments) for the fence.
    body: Vec<String>,
}

/// Wrap `[[...]]` occurrences in backticks so prose that *mentions* an
/// array-of-tables header doesn't parse as an internal help link. A mention
/// already inside a code span is left alone (re-wrapping it would render
/// stray backticks around the code).
pub(crate) fn escape_wikilinks(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    let mut offset = 0;
    while let Some(start) = rest.find("[[") {
        if let Some(end) = rest[start..].find("]]") {
            let before = &rest[..start];
            let mention = &rest[start..start + end + 2];
            out.push_str(before);
            if is_page_link_at(line, offset + start, offset + start + end + 2) {
                out.push('`');
                out.push_str(mention);
                out.push('`');
            } else {
                out.push_str(mention);
            }
            let consumed = start + end + 2;
            rest = &rest[consumed..];
            offset += consumed;
        } else {
            break;
        }
    }
    out.push_str(rest);
    out
}

/// Ask the Markdown parser whether this occurrence becomes an internal link.
/// This follows its marker precedence, unlike counting every backtick (some
/// backticks are consumed as part of bold or link markup before code parsing).
fn is_page_link_at(line: &str, start: usize, end: usize) -> bool {
    const PROBE_ID: &str = "thegn-wikilink-probe";
    let mut probe = String::with_capacity(line.len());
    probe.push_str(&line[..start]);
    probe.push_str("[[");
    probe.push_str(PROBE_ID);
    probe.push_str("]]");
    probe.push_str(&line[end..]);
    crate::help::markdown::inlines(&probe).iter().any(|inline| {
        matches!(
            inline,
            crate::help::Inline::Link {
                target: crate::help::LinkTarget::Page(id),
                ..
            } if id.as_str() == PROBE_ID
        )
    })
}

fn strip_hash(line: &str) -> &str {
    let t = line.trim_start().trim_start_matches('#');
    t.strip_prefix(' ').unwrap_or(t)
}

/// The header text when `line` is a TOML table header: an unindented
/// `[name]` / `[[name]]` with an optional trailing comment, where `name` is a
/// dotted key (bare or quoted parts). Array context is tracked by the page
/// renderer, so array values that look like headers are not section breaks.
fn table_header(line: &str) -> Option<&str> {
    let (open, close) = if line.starts_with("[[") {
        ("[[", "]]")
    } else if line.starts_with('[') {
        ("[", "]")
    } else {
        return None;
    };
    let inner_start = open.len();
    // Find the closing bracket outside quotes.
    let bytes = line.as_bytes();
    let mut quote: Option<u8> = None;
    let mut end = None;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate().skip(inner_start) {
        match quote {
            Some(b'"') if escaped => escaped = false,
            Some(b'"') if b == b'\\' => escaped = true,
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b']' => {
                end = Some(i);
                break;
            }
            None => {}
        }
    }
    let end = end?;
    if !line[end..].starts_with(close) {
        return None;
    }
    let rest = line[end + close.len()..].trim_start();
    if !(rest.is_empty() || rest.starts_with('#')) {
        return None;
    }
    let name = line[inner_start..end].trim();
    dotted_key(name).then_some(line)
}

/// Whether `name` is a dotted TOML key (`a`, `a.b`, `a."b c"`, or `"c"`).
fn dotted_key(name: &str) -> bool {
    let mut rest = name;
    loop {
        rest = rest.trim_start();
        if let Some(q @ ('"' | '\'')) = rest.chars().next() {
            let mut escaped = false;
            let mut close = None;
            for (index, ch) in rest.char_indices().skip(1) {
                if q == '"' && escaped {
                    escaped = false;
                    continue;
                }
                if q == '"' && ch == '\\' {
                    escaped = true;
                    continue;
                }
                if ch == q {
                    close = Some(index);
                    break;
                }
            }
            let Some(close) = close else {
                return false;
            };
            rest = &rest[close + q.len_utf8()..];
        } else {
            let len = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-')))
                .unwrap_or(rest.len());
            if len == 0 {
                return false;
            }
            rest = &rest[len..];
        }
        rest = rest.trim_start();
        match rest.strip_prefix('.') {
            Some(r) => rest = r,
            None => return rest.is_empty(),
        }
    }
}

/// Update the open TOML array depth for a non-header line. Quoted strings and
/// comments do not contribute brackets; quoted-key escapes are handled too.
fn update_array_depth(line: &str, depth: &mut usize, multiline_quote: &mut Option<u8>) {
    let bytes = line.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if let Some(q) = *multiline_quote {
            if q == b'"' && bytes[index] == b'\\' {
                index += 2;
            } else if bytes[index..].starts_with(&[q, q, q]) {
                *multiline_quote = None;
                index += 3;
            } else {
                index += 1;
            }
            continue;
        }
        match bytes[index] {
            b'#' => break,
            q @ (b'"' | b'\'') if bytes[index..].starts_with(&[q, q, q]) => {
                *multiline_quote = Some(q);
                index += 3;
            }
            q @ (b'"' | b'\'') => {
                index += 1;
                while index < bytes.len() {
                    if q == b'"' && bytes[index] == b'\\' {
                        index += 2;
                    } else if bytes[index] == q {
                        index += 1;
                        break;
                    } else {
                        index += 1;
                    }
                }
            }
            b'[' => {
                *depth += 1;
                index += 1;
            }
            b']' => {
                *depth = depth.saturating_sub(1);
                index += 1;
            }
            _ => index += 1,
        }
    }
}

fn push_body_blank(body: &mut Vec<String>) {
    if body.last().is_some_and(|l| !l.is_empty()) {
        body.push(String::new());
    }
}

/// Generate the full page source (frontmatter + markdown) from the example
/// config. The output parses cleanly through this module's own frontmatter
/// and markdown parsers — the host's ratchet test asserts that.
pub fn page(example: &str) -> String {
    let mut lines = example.lines().map(str::trim_end).peekable();

    // The file's leading comment block (up to the first blank) is the intro.
    let mut intro: Vec<String> = Vec::new();
    while let Some(&line) = lines.peek() {
        if line.trim_start().starts_with('#') {
            // `#:schema …` is an editor directive, not prose.
            if !line.starts_with("#:") {
                intro.push(strip_hash(line).to_string());
            }
            lines.next();
        } else {
            break;
        }
    }

    let mut sections = vec![Section {
        title: "General".to_string(),
        prose: Vec::new(),
        body: Vec::new(),
    }];
    let mut pending: Vec<String> = Vec::new();
    let mut array_depth = 0;
    let mut multiline_quote = None;

    for line in lines {
        let t = line.trim_start();
        if multiline_quote.is_none() && t.starts_with('#') {
            pending.push(line.to_string());
            continue;
        }
        if array_depth == 0 && multiline_quote.is_none() && table_header(line).is_some() {
            // A comment block directly above a table header is its prose.
            let prose = pending
                .drain(..)
                .map(|c| strip_hash(&c).to_string())
                .collect();
            sections.push(Section {
                title: t.to_string(),
                prose,
                body: vec![line.to_string()],
            });
            continue;
        }
        let cur = sections.last_mut().expect("sections starts non-empty");
        if t.is_empty() {
            // Blank: any pending comments belong to the fence, verbatim.
            cur.body.append(&mut pending);
            push_body_blank(&mut cur.body);
            continue;
        }
        update_array_depth(line, &mut array_depth, &mut multiline_quote);
        // A key line: preceding comments document it — keep them in the fence.
        cur.body.append(&mut pending);
        cur.body.push(line.to_string());
    }
    if let Some(cur) = sections.last_mut() {
        cur.body.append(&mut pending);
    }

    let mut out = String::new();
    out.push_str("---\n");
    writeln!(out, "id: {PAGE_ID}").expect("writing to String cannot fail");
    out.push_str("title: Config reference\n");
    out.push_str("parent: configuration\n");
    out.push_str("order: 99\n");
    out.push_str("generated: true\n");
    out.push_str("---\n\n# Config reference\n\n");
    out.push_str(
        "Generated from the built-in `config.toml.example` — every documented key with its \
         example value and inline documentation. Copy only the keys you change into \
         `~/.config/thegn/config.toml`.\n\n",
    );
    for line in &intro {
        out.push_str(&escape_wikilinks(line));
        out.push('\n');
    }

    for section in &sections {
        // Trim edge blanks from the fence body.
        let mut body: Vec<&str> = section.body.iter().map(String::as_str).collect();
        while body.first().is_some_and(|l| l.is_empty()) {
            body.remove(0);
        }
        while body.last().is_some_and(|l| l.is_empty()) {
            body.pop();
        }
        if body.is_empty() {
            continue;
        }
        write!(out, "\n## `{}`\n\n", section.title).expect("writing to String cannot fail");
        for line in &section.prose {
            out.push_str(&escape_wikilinks(line));
            out.push('\n');
        }
        if !section.prose.is_empty() {
            out.push('\n');
        }
        out.push_str("```toml\n");
        for line in body {
            out.push_str(line);
            out.push('\n');
        }
        out.push_str("```\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::help::{Block, frontmatter, markdown};
    use serde_json::Value;
    use std::collections::BTreeSet;

    const EXAMPLE: &str = "\
# thegn config — copy and edit.
# All keys are optional.

# Where worktrees live.
worktrees_dir = \"~/.thegn/worktrees\"
picker = \"auto\"

# Visual tuning. The accent recolors
# every surface.
[theme]
# Named palette preset.
preset = \"prism\"

[ui]
language = \"auto\"

# Custom actions, e.g. [[actions]] entries.
[[actions]]
name = \"x\"
";

    #[test]
    fn generates_a_parseable_page() {
        let src = page(EXAMPLE);
        let (meta, body) = frontmatter::parse(&src).expect("generated page must parse");
        assert_eq!(meta.id, PAGE_ID);
        assert!(meta.generated);
        assert_eq!(meta.parent.as_deref(), Some("configuration"));
        let blocks = markdown::parse(body);
        assert!(matches!(&blocks[0], Block::Heading { level: 1, .. }));
        // No internal links may leak out of prose (they'd be dangling).
        assert!(
            markdown::links(&blocks)
                .iter()
                .all(|t| !matches!(t, crate::help::LinkTarget::Page(_)))
        );
    }

    #[test]
    fn intro_and_sections_are_extracted() {
        let src = page(EXAMPLE);
        assert!(src.contains("thegn config — copy and edit."), "{src}");
        assert!(src.contains("## `General`"));
        assert!(src.contains("## `[theme]`"));
        assert!(src.contains("## `[ui]`"));
        assert!(src.contains("## `[[actions]]`"));
    }

    #[test]
    fn table_prose_is_the_block_above_the_header() {
        let src = page(EXAMPLE);
        let theme = src.split("## `[theme]`").nth(1).unwrap();
        let theme = theme.split("```toml").next().unwrap();
        assert!(
            theme.contains("Visual tuning. The accent recolors"),
            "{theme}"
        );
        assert!(theme.contains("every surface."));
        // The key's own comment stays inside the fence, not the prose.
        assert!(!theme.contains("Named palette preset"));
    }

    #[test]
    fn key_comments_stay_in_the_fence() {
        let src = page(EXAMPLE);
        let theme_fence = src
            .split("## `[theme]`")
            .nth(1)
            .unwrap()
            .split("```toml\n")
            .nth(1)
            .unwrap()
            .split("```")
            .next()
            .unwrap();
        assert!(theme_fence.contains("[theme]"));
        assert!(theme_fence.contains("# Named palette preset."));
        assert!(theme_fence.contains("preset = \"prism\""));
    }

    #[test]
    fn general_section_holds_top_level_keys() {
        let src = page(EXAMPLE);
        let general = src
            .split("## `General`")
            .nth(1)
            .unwrap()
            .split("##")
            .next()
            .unwrap();
        assert!(general.contains("worktrees_dir"));
        assert!(general.contains("# Where worktrees live."));
        assert!(general.contains("picker = \"auto\""));
    }

    #[test]
    fn nested_array_lines_are_not_table_headers() {
        let example = "\
[agents]
# Argument pairs, one per line.
pairs = [
  [\"a\", \"b\"],
[1]
]
message = \"\"\"
[1]
\"\"\"
after = 1

[ui] # trailing comment
language = \"auto\"
";
        let src = page(example);
        let headers: Vec<&str> = src.lines().filter(|l| l.starts_with("## ")).collect();
        assert_eq!(
            headers,
            vec!["## `[agents]`", "## `[ui] # trailing comment`"],
            "{src}"
        );
        let agents_fence = src
            .split("## `[agents]`")
            .nth(1)
            .unwrap()
            .split("```toml\n")
            .nth(1)
            .unwrap()
            .split("```")
            .next()
            .unwrap();
        // The whole multi-line value, and its comment, stay in one fence.
        assert!(agents_fence.contains("# Argument pairs, one per line."));
        assert!(agents_fence.contains("pairs = ["));
        assert!(agents_fence.contains("  [\"a\", \"b\"],"));
        assert!(agents_fence.contains("[1]"));
        assert!(agents_fence.contains("message = \"\"\"\n[1]\n\"\"\""));
        assert!(agents_fence.contains("after = 1"));
    }

    #[test]
    fn quoted_table_headers_keep_their_own_sections() {
        let example = "\
[\"agent settings\"]
enabled = true

[\"agent \\\"settings\\\"\"]
mode = \"safe\"

[[\"named agents\"]]
name = \"worker\"
";
        let src = page(example);
        let headers: Vec<&str> = src.lines().filter(|l| l.starts_with("## ")).collect();
        assert_eq!(
            headers,
            vec![
                "## `[\"agent settings\"]`",
                "## `[\"agent \\\"settings\\\"\"]`",
                "## `[[\"named agents\"]]`",
            ],
            "{src}"
        );
        assert!(src.contains("enabled = true"));
        assert!(src.contains("mode = \"safe\""));
        assert!(src.contains("name = \"worker\""));
    }

    #[test]
    fn table_header_shapes() {
        assert_eq!(table_header("[theme]"), Some("[theme]"));
        assert_eq!(table_header("[[actions]]"), Some("[[actions]]"));
        assert_eq!(
            table_header("[a.\"b c\"] # note"),
            Some("[a.\"b c\"] # note")
        );
        assert_eq!(table_header("  [theme]"), None, "indented");
        assert_eq!(table_header("[\"a\", \"b\"],"), None, "array value");
        assert_eq!(table_header("[\"c\"]"), Some("[\"c\"]"));
        assert_eq!(
            table_header("[\"agent \\\"settings\\\"\"]"),
            Some("[\"agent \\\"settings\\\"\"]"),
            "escaped quote in quoted table name"
        );
        assert_eq!(
            table_header("[[\"named agents\"]]"),
            Some("[[\"named agents\"]]"),
            "quoted array-of-tables name"
        );
        assert_eq!(table_header("[1, 2]"), None);
        assert_eq!(table_header("[]"), None);
        assert_eq!(table_header("[theme] x"), None, "trailing junk");
    }

    #[test]
    fn wikilink_mentions_in_prose_are_escaped() {
        let src = page(EXAMPLE);
        assert!(src.contains("`[[actions]]` entries"), "{src}");
    }

    #[test]
    fn escape_wikilinks_edges() {
        assert_eq!(escape_wikilinks("no links"), "no links");
        assert_eq!(escape_wikilinks("a [[b]] c [[d]]"), "a `[[b]]` c `[[d]]`");
        assert_eq!(escape_wikilinks("unclosed [[b"), "unclosed [[b");
    }

    /// Prose that already code-spans a header (`config.toml.example` does,
    /// e.g. "NO `[[agents]]` are configured") must stay one clean code span.
    /// Before the fix it became ``[[agents]]`` and rendered stray backticks.
    #[test]
    fn escape_wikilinks_leaves_code_spans_alone() {
        assert_eq!(
            escape_wikilinks("only when NO `[[agents]]` are configured"),
            "only when NO `[[agents]]` are configured"
        );
        assert_eq!(
            escape_wikilinks("`x` then [[a]] and `[[b]].forge` and [[c]]"),
            "`x` then `[[a]]` and `[[b]].forge` and `[[c]]`"
        );
        let spans = markdown::inlines(&escape_wikilinks("NO `[[agents]]` set"));
        assert_eq!(
            spans,
            vec![
                crate::help::Inline::Text("NO ".into()),
                crate::help::Inline::Code("[[agents]]".into()),
                crate::help::Inline::Text(" set".into()),
            ]
        );
    }

    #[test]
    fn generated_page_escapes_mentions_after_backticks_consumed_by_bold() {
        let src = page("# **a literal `** before [[actions]]`\n");
        let (_, body) = frontmatter::parse(&src).expect("generated page must parse");
        let blocks = markdown::parse(body);
        assert!(
            blocks.iter().any(|block| matches!(
                block,
                Block::Para(inlines)
                    if inlines.iter().any(|inline| matches!(
                        inline,
                        crate::help::Inline::Code(text) if text == "[[actions]]"
                    ))
            )),
            "the mention should render as a literal code span: {blocks:?}"
        );
        assert!(
            markdown::links(&blocks)
                .iter()
                .all(|target| !matches!(target, crate::help::LinkTarget::Page(_))),
            "the generated page must not contain an internal page link: {blocks:?}"
        );
    }

    #[test]
    fn empty_example_yields_a_valid_page() {
        let src = page("");
        let (meta, body) = frontmatter::parse(&src).unwrap();
        assert_eq!(meta.id, PAGE_ID);
        assert!(!markdown::parse(body).is_empty());
    }

    #[test]
    fn real_example_config_generates_cleanly() {
        // The actual shipped example — the strongest guard against drift.
        let example = include_str!("../../../../config/config.toml.example");
        let src = page(example);
        let (meta, body) = frontmatter::parse(&src).expect("real example must generate a page");
        assert_eq!(meta.id, PAGE_ID);
        assert!(example.contains("#:schema "));
        assert!(!body.contains(":schema "), "editor directive leaked");
        let blocks = markdown::parse(body);
        assert!(
            blocks
                .iter()
                .filter(|b| matches!(b, Block::Code { .. }))
                .count()
                > 5,
            "expected many toml sections"
        );
        assert!(
            markdown::links(&blocks)
                .iter()
                .all(|t| !matches!(t, crate::help::LinkTarget::Page(_)))
        );
    }

    fn resolve<'a>(defs: &'a serde_json::Map<String, Value>, mut value: &'a Value) -> &'a Value {
        loop {
            if let Some(reference) = value.get("$ref").and_then(Value::as_str) {
                let name = reference.rsplit('/').next().unwrap_or_default();
                let Some(next) = defs.get(name) else {
                    return value;
                };
                value = next;
                continue;
            }
            if let Some(all) = value.get("allOf").and_then(Value::as_array)
                && all.len() == 1
            {
                value = &all[0];
                continue;
            }
            if let Some(any) = value.get("anyOf").and_then(Value::as_array) {
                let non_null: Vec<&Value> = any
                    .iter()
                    .filter(|v| v.get("type").and_then(Value::as_str) != Some("null"))
                    .collect();
                if non_null.len() == 1 {
                    value = non_null[0];
                    continue;
                }
            }
            return value;
        }
    }

    fn table_like(defs: &serde_json::Map<String, Value>, value: &Value) -> bool {
        let value = resolve(defs, value);
        value
            .get("properties")
            .and_then(Value::as_object)
            .is_some_and(|properties| !properties.is_empty())
            || value
                .get("additionalProperties")
                .is_some_and(Value::is_object)
            || value
                .get("items")
                .is_some_and(|items| table_like(defs, items))
    }

    fn schema_leaf_names(
        defs: &serde_json::Map<String, Value>,
        value: &Value,
        out: &mut BTreeSet<String>,
    ) {
        schema_leaf_names_inner(defs, value, out, &mut BTreeSet::new());
    }

    /// Track active schema objects so recursive definitions terminate while
    /// still allowing a shared definition to be visited from another branch.
    fn schema_leaf_names_inner(
        defs: &serde_json::Map<String, Value>,
        value: &Value,
        out: &mut BTreeSet<String>,
        active: &mut BTreeSet<usize>,
    ) {
        let value = resolve(defs, value);
        let identity = value as *const Value as usize;
        if !active.insert(identity) {
            return;
        }
        if let Some(properties) = value.get("properties").and_then(Value::as_object) {
            for (name, child) in properties {
                if table_like(defs, child) {
                    if references_active(defs, child, active, &mut BTreeSet::new()) {
                        out.insert(name.clone());
                    } else {
                        schema_leaf_names_inner(defs, child, out, active);
                    }
                } else {
                    out.insert(name.clone());
                }
            }
        }
        if let Some(additional) = value.get("additionalProperties") {
            schema_leaf_names_inner(defs, additional, out, active);
        }
        if let Some(items) = value.get("items") {
            schema_leaf_names_inner(defs, items, out, active);
        }
        active.remove(&identity);
    }

    fn references_active(
        defs: &serde_json::Map<String, Value>,
        schema: &Value,
        active: &BTreeSet<usize>,
        seen: &mut BTreeSet<usize>,
    ) -> bool {
        let schema = resolve(defs, schema);
        let identity = schema as *const Value as usize;
        if active.contains(&identity) {
            return true;
        }
        if !seen.insert(identity) {
            return false;
        }
        ["items", "additionalProperties"]
            .iter()
            .filter_map(|key| schema.get(*key))
            .any(|child| references_active(defs, child, active, seen))
            || schema
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(|properties| {
                    properties
                        .values()
                        .any(|child| references_active(defs, child, active, seen))
                })
    }

    fn generated_key_names(source: &str) -> BTreeSet<String> {
        let mut keys = BTreeSet::new();
        for line in source.lines() {
            let line = line.trim_start().trim_start_matches('#').trim_start();
            let Some((key, _)) = line.split_once('=') else {
                continue;
            };
            if key
                .trim()
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            {
                keys.insert(key.trim().to_string());
            }
        }
        keys
    }

    #[test]
    fn generated_reference_covers_schema_key_set() {
        let example = include_str!("../../../../config/config.toml.example");
        let source = page(example);
        assert!(source.contains("example value"));
        let schema = schemars::schema_for!(crate::config::Config);
        let root = serde_json::to_value(&schema).expect("schema serializes");
        let defs = root
            .get("$defs")
            .and_then(Value::as_object)
            .expect("schema definitions");
        let mut schema_keys = BTreeSet::new();
        schema_leaf_names(defs, &root, &mut schema_keys);
        let example_keys = generated_key_names(&format!("```toml\n{example}\n```"));
        let expected: BTreeSet<String> = schema_keys.intersection(&example_keys).cloned().collect();
        let generated = generated_key_names(&source);
        let missing: Vec<&String> = expected.difference(&generated).collect();
        assert!(expected.len() > 100, "schema/example key walk looks broken");
        assert!(
            missing.is_empty(),
            "generated reference dropped keys: {missing:?}"
        );
    }

    #[test]
    fn schema_leaf_walker_keeps_recursive_keys_without_unbounded_descent() {
        // A self-referential table (`Rule.all: Vec<Rule>`, `Rule.not: Rule`),
        // shaped like schemars output for a recursive config type.
        let root = serde_json::json!({
            "type": "object",
            "properties": { "when": { "$ref": "#/$defs/Rule" } },
            "$defs": {
                "Rule": {
                    "type": "object",
                    "properties": {
                        "label": { "type": "string" },
                        "all": { "type": "array", "items": { "$ref": "#/$defs/Rule" } },
                        "not": { "$ref": "#/$defs/Rule" },
                    },
                },
            },
        });
        let defs = root
            .get("$defs")
            .and_then(Value::as_object)
            .expect("schema definitions");
        let mut keys = BTreeSet::new();
        schema_leaf_names(defs, &root, &mut keys);
        for key in ["label", "all", "not"] {
            assert!(keys.contains(key), "recursive schema key {key:?} was lost");
        }
    }
}
