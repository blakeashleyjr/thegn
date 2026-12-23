//! Semantic git layer (items 309–317): make git operations *entity-aware* —
//! by function / type / class rather than just lines.
//!
//! This module is the analytical core: it parses source into named code
//! **entities** (via tree-sitter), attributes a diff's churn to the entities it
//! touches, groups blame by entity, summarizes a change's impact, and derives a
//! structural commit message — all pure, no I/O, so it's unit-tested and lives
//! under the 95% core coverage gate. The host fetches inputs off-thread and
//! renders the results.
//!
//! We replicate the capability of the (license-encumbered) `sem`/`weave` tools
//! ourselves on the permissive `tree-sitter` ecosystem.

use std::fmt::Write as _;
use std::sync::LazyLock;

use tree_sitter::{Language, Parser, Query, QueryCursor, StreamingIterator};

use crate::blame::BlameRow;
use crate::patch::{LineKind, PatchHunk};

/// A source language we can parse entities for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lang {
    Rust,
    TypeScript,
    Tsx,
    JavaScript,
    Python,
    Go,
}

impl Lang {
    /// Infer the language from a file path's extension (`None` = unsupported).
    pub fn from_path(path: &str) -> Option<Lang> {
        // Only the final path component can carry an extension, and it needs a
        // dot: an extensionless file named `go` or `rs` is not source.
        let base = path.rsplit(['/', '\\']).next()?;
        let (_, ext) = base.rsplit_once('.')?;
        let ext = ext.to_ascii_lowercase();
        Some(match ext.as_str() {
            "rs" => Lang::Rust,
            "ts" | "mts" | "cts" => Lang::TypeScript,
            "tsx" => Lang::Tsx,
            "js" | "mjs" | "cjs" | "jsx" => Lang::JavaScript,
            "py" | "pyi" => Lang::Python,
            "go" => Lang::Go,
            _ => return None,
        })
    }

    /// The tree-sitter grammar for a registry key, when one exists. This is the
    /// adapter that keeps `Lang` as the **tree-sitter tier**: an LSP registry
    /// key (any string) links to a grammar only for the six built-in languages;
    /// a registry-only key (e.g. `zig`) has no grammar and returns `None`, so
    /// its consumers take the LSP path with no tree-sitter fallback. Inverse of
    /// [`Lang::key`].
    pub fn from_key(key: &str) -> Option<Lang> {
        Some(match key {
            "rust" => Lang::Rust,
            "typescript" => Lang::TypeScript,
            "tsx" => Lang::Tsx,
            "javascript" => Lang::JavaScript,
            "python" => Lang::Python,
            "go" => Lang::Go,
            _ => return None,
        })
    }

    /// The canonical registry key for this language (inverse of
    /// [`Lang::from_key`]).
    pub fn key(self) -> &'static str {
        match self {
            Lang::Rust => "rust",
            Lang::TypeScript => "typescript",
            Lang::Tsx => "tsx",
            Lang::JavaScript => "javascript",
            Lang::Python => "python",
            Lang::Go => "go",
        }
    }
}

/// The kind of a code entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntityKind {
    Function,
    Method,
    Struct,
    Enum,
    Trait,
    Impl,
    Class,
    Interface,
    TypeAlias,
    Const,
    Module,
}

impl EntityKind {
    /// A short label for UI ("fn", "struct", …).
    pub fn label(self) -> &'static str {
        match self {
            EntityKind::Function => "fn",
            EntityKind::Method => "method",
            EntityKind::Struct => "struct",
            EntityKind::Enum => "enum",
            EntityKind::Trait => "trait",
            EntityKind::Impl => "impl",
            EntityKind::Class => "class",
            EntityKind::Interface => "interface",
            EntityKind::TypeAlias => "type",
            EntityKind::Const => "const",
            EntityKind::Module => "mod",
        }
    }

    /// A stable, round-trippable key for persistence (distinct from [`label`],
    /// which is UI text and may change). Inverse of [`from_db_str`].
    ///
    /// [`label`]: EntityKind::label
    /// [`from_db_str`]: EntityKind::from_db_str
    pub fn as_db_str(self) -> &'static str {
        match self {
            EntityKind::Function => "function",
            EntityKind::Method => "method",
            EntityKind::Struct => "struct",
            EntityKind::Enum => "enum",
            EntityKind::Trait => "trait",
            EntityKind::Impl => "impl",
            EntityKind::Class => "class",
            EntityKind::Interface => "interface",
            EntityKind::TypeAlias => "type_alias",
            EntityKind::Const => "const",
            EntityKind::Module => "module",
        }
    }

    /// Parse a persisted kind key. `None` for an unrecognized string (a
    /// stale/newer-schema row — safe to drop, the graph is derived state).
    pub fn from_db_str(s: &str) -> Option<EntityKind> {
        Some(match s {
            "function" => EntityKind::Function,
            "method" => EntityKind::Method,
            "struct" => EntityKind::Struct,
            "enum" => EntityKind::Enum,
            "trait" => EntityKind::Trait,
            "impl" => EntityKind::Impl,
            "class" => EntityKind::Class,
            "interface" => EntityKind::Interface,
            "type_alias" => EntityKind::TypeAlias,
            "const" => EntityKind::Const,
            "module" => EntityKind::Module,
            _ => return None,
        })
    }

    /// Map a tree-sitter node kind (the def node's grammar type) to an
    /// `EntityKind`. `None` for node kinds we don't surface.
    fn from_node_kind(kind: &str) -> Option<EntityKind> {
        Some(match kind {
            "function_item" | "function_declaration" | "function_definition" | "arrow_function" => {
                EntityKind::Function
            }
            "method_declaration" | "method_definition" => EntityKind::Method,
            "struct_item" | "type_declaration" | "type_spec" => EntityKind::Struct,
            "enum_item" | "enum_declaration" => EntityKind::Enum,
            "trait_item" => EntityKind::Trait,
            "impl_item" => EntityKind::Impl,
            "class_definition" | "class_declaration" => EntityKind::Class,
            "interface_declaration" => EntityKind::Interface,
            "type_item" | "type_alias_declaration" => EntityKind::TypeAlias,
            "const_item" | "static_item" => EntityKind::Const,
            "mod_item" => EntityKind::Module,
            _ => return None,
        })
    }
}

/// A named code entity with a 1-based, inclusive line span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entity {
    pub kind: EntityKind,
    pub name: String,
    pub start_line: u32,
    pub end_line: u32,
}

impl Entity {
    /// Whether a 1-based line number falls within this entity.
    pub fn contains(&self, line: u32) -> bool {
        line >= self.start_line && line <= self.end_line
    }
}

/// The index of the innermost entity containing a 1-based `line`: the one with
/// the latest start line, then the earliest end line. The start-line rule keeps
/// adjacent entities sharing a boundary line attributed to the entity that
/// starts there; the end-line rule picks the inner entity when spans share a
/// start (such as a method opened on its class's first line).
pub(crate) fn innermost_containing(entities: &[Entity], line: u32) -> Option<usize> {
    entities
        .iter()
        .enumerate()
        .filter(|(_, e)| e.contains(line))
        .max_by_key(|(_, e)| (e.start_line, std::cmp::Reverse(e.end_line)))
        .map(|(i, _)| i)
}

// ─── tree-sitter grammars + entity queries ──────────────────────────────────

/// A compiled grammar: its `Language` plus the entity-extraction query. Each
/// query captures `@def` (the entity node, whose grammar kind names the
/// `EntityKind`) and `@name` (its identifier).
struct Grammar {
    language: Language,
    query: Query,
}

fn build(language: Language, src: &str) -> Grammar {
    // A malformed query is a programming error (bad node-type for the grammar
    // version) caught by the unit tests; expect with a clear message.
    let query = Query::new(&language, src).expect("entity query compiles");
    Grammar { language, query }
}

static RUST: LazyLock<Grammar> = LazyLock::new(|| {
    build(
        tree_sitter_rust::LANGUAGE.into(),
        r#"
        (function_item name: (identifier) @name) @def
        (struct_item name: (type_identifier) @name) @def
        (enum_item name: (type_identifier) @name) @def
        (trait_item name: (type_identifier) @name) @def
        (mod_item name: (identifier) @name) @def
        (const_item name: (identifier) @name) @def
        (static_item name: (identifier) @name) @def
        (type_item name: (type_identifier) @name) @def
        (impl_item type: (type_identifier) @name) @def
        "#,
    )
});

static TYPESCRIPT: LazyLock<Grammar> =
    LazyLock::new(|| build(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(), TS_QUERY));
static TSX: LazyLock<Grammar> =
    LazyLock::new(|| build(tree_sitter_typescript::LANGUAGE_TSX.into(), TS_QUERY));

const TS_QUERY: &str = r#"
    (function_declaration name: (identifier) @name) @def
    (class_declaration name: (type_identifier) @name) @def
    (interface_declaration name: (type_identifier) @name) @def
    (enum_declaration name: (identifier) @name) @def
    (type_alias_declaration name: (type_identifier) @name) @def
    (method_definition name: (property_identifier) @name) @def
    (variable_declarator name: (identifier) @name value: (arrow_function) @def)
"#;

static JAVASCRIPT: LazyLock<Grammar> = LazyLock::new(|| {
    build(
        tree_sitter_javascript::LANGUAGE.into(),
        r#"
        (function_declaration name: (identifier) @name) @def
        (class_declaration name: (identifier) @name) @def
        (method_definition name: (property_identifier) @name) @def
        (variable_declarator name: (identifier) @name value: (arrow_function) @def)
        "#,
    )
});

static PYTHON: LazyLock<Grammar> = LazyLock::new(|| {
    build(
        tree_sitter_python::LANGUAGE.into(),
        r#"
        (function_definition name: (identifier) @name) @def
        (class_definition name: (identifier) @name) @def
        "#,
    )
});

static GO: LazyLock<Grammar> = LazyLock::new(|| {
    build(
        tree_sitter_go::LANGUAGE.into(),
        r#"
        (function_declaration name: (identifier) @name) @def
        (method_declaration name: (field_identifier) @name) @def
        (type_declaration (type_spec name: (type_identifier) @name) @def)
        "#,
    )
});

fn grammar(lang: Lang) -> &'static Grammar {
    match lang {
        Lang::Rust => &RUST,
        Lang::TypeScript => &TYPESCRIPT,
        Lang::Tsx => &TSX,
        Lang::JavaScript => &JAVASCRIPT,
        Lang::Python => &PYTHON,
        Lang::Go => &GO,
    }
}

/// Parse `source` into its named entities, sorted by start line. Best-effort:
/// a parse failure (or an unparseable region) yields whatever entities matched;
/// never panics.
pub fn parse_entities(source: &str, lang: Lang) -> Vec<Entity> {
    let g = grammar(lang);
    let mut parser = Parser::new();
    if parser.set_language(&g.language).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };
    let bytes = source.as_bytes();
    // The capture indices for @def and @name within the query.
    let def_idx = g.query.capture_index_for_name("def");
    let name_idx = g.query.capture_index_for_name("name");
    let (Some(def_idx), Some(name_idx)) = (def_idx, name_idx) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(&g.query, tree.root_node(), bytes);
    while let Some(m) = matches.next() {
        let def = m.captures().iter().find(|c| c.index == def_idx);
        let name = m.captures().iter().find(|c| c.index == name_idx);
        let (Some(def), Some(name)) = (def, name) else {
            continue;
        };
        let Some(kind) = EntityKind::from_node_kind(def.node.kind()) else {
            continue;
        };
        let Ok(name_text) = name.node.utf8_text(bytes) else {
            continue;
        };
        out.push(Entity {
            kind,
            name: name_text.to_string(),
            // tree-sitter rows are 0-based; entity spans are 1-based inclusive.
            start_line: def.node.start_position().row as u32 + 1,
            end_line: def.node.end_position().row as u32 + 1,
        });
    }
    out.sort_by_key(|e| (e.start_line, e.end_line));
    out
}

// ─── Entity ↔ diff mapping (items 311 / 313) ────────────────────────────────

/// How a diff touched an entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Touch {
    /// The entity is new (all of its lines were added).
    Added,
    /// The entity's lines were all removed.
    Removed,
    /// The entity was edited in place.
    Modified,
}

/// Per-entity churn attributed from a file's diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityChange {
    pub kind: EntityKind,
    pub name: String,
    pub added: u32,
    pub deleted: u32,
    pub touch: Touch,
    /// 1-based start line of the entity in the *new* file — the jump target for
    /// the panel's semantic drill-in.
    pub start_line: u32,
}

/// How many entity rows the panel renders (and offers as jump targets) per file
/// in the expanded semantic breakdown before collapsing the rest into a
/// "… +N more" summary. Shared by the renderer and [`EntitySummary::entity_targets`]
/// so the on-screen order and the jump-target index can never drift.
pub const ENTITY_ROW_CAP: usize = 8;

/// Attribute a file diff's added/deleted lines to the entities they fall in,
/// using the *new* file source for entity spans. Added lines map to their
/// new-file line number; deleted lines are attributed to the entity at the
/// hunk's position. Churn outside any entity is dropped (file-level noise like
/// imports); the impact view counts entities, not raw lines.
pub fn entities_for_diff(new_source: &str, lang: Lang, hunks: &[PatchHunk]) -> Vec<EntityChange> {
    entities_for_diff_in(&parse_entities(new_source, lang), hunks)
}

/// [`entities_for_diff`] over entities the caller already parsed from the *new*
/// file source with [`parse_entities`]. A caller that needs the file's entity
/// list as well as the diff attribution uses this so the source is parsed once,
/// not twice: tree-sitter parsing is the dominant cost for a large file.
pub fn entities_for_diff_in(entities: &[Entity], hunks: &[PatchHunk]) -> Vec<EntityChange> {
    if entities.is_empty() {
        return Vec::new();
    }
    // Accumulate (added, deleted) per entity index.
    let mut acc: Vec<(u32, u32)> = vec![(0, 0); entities.len()];
    // Every added new-file line, so `Touch::Added` can require that an entity's
    // whole span is new (a nested entity's lines count toward its parent here,
    // unlike the innermost attribution of the churn counters).
    let mut added_lines = std::collections::BTreeSet::new();
    // Find the entity owning a 1-based new-file line (innermost = narrowest).
    let owner = |line: u32| innermost_containing(entities, line);

    for h in hunks {
        // Walk the hunk body tracking the new-file line number. Context and Add
        // lines advance it; a Del line is attributed to the current new line
        // (the edit site) without advancing.
        let mut new_line = h.new_start;
        for l in &h.lines {
            match l.kind {
                LineKind::Context => new_line += 1,
                LineKind::Add => {
                    if let Some(i) = owner(new_line) {
                        acc[i].0 += 1;
                    }
                    added_lines.insert(new_line);
                    new_line += 1;
                }
                LineKind::Del => {
                    // Attribute to the entity at the current new-line position
                    // (clamped to the line before, since a deletion sits between
                    // surrounding context).
                    let probe = new_line.max(1);
                    if let Some(i) = owner(probe).or_else(|| owner(probe.saturating_sub(1))) {
                        acc[i].1 += 1;
                    }
                }
                LineKind::NoNewlineOld | LineKind::NoNewlineNew => {}
            }
        }
    }

    entities
        .iter()
        .zip(acc)
        .filter(|(_, (a, d))| *a > 0 || *d > 0)
        .map(|(e, (added, deleted))| {
            // Touch heuristic: every line of the entity added (and nothing
            // deleted) ⇒ Added; only-deletes ⇒ Removed; anything else, such as
            // a line inserted into an existing body, ⇒ Modified.
            let fully_added = (e.start_line..=e.end_line).all(|l| added_lines.contains(&l));
            let touch = match (added > 0, deleted > 0) {
                (true, false) if fully_added => Touch::Added,
                (false, true) => Touch::Removed,
                _ => Touch::Modified,
            };
            EntityChange {
                kind: e.kind,
                name: e.name.clone(),
                added,
                deleted,
                touch,
                start_line: e.start_line,
            }
        })
        .collect()
}

/// A change's impact: the entities it touched, with a one-line summary. No
/// cross-file reference resolution (changed-entities set only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImpactSummary {
    pub entities: usize,
    pub files: usize,
    pub summary: String,
}

/// The entity-level view of a worktree's pending changes, carried on the panel
/// model: per-file entity churn + the aggregate impact. Built off-thread by the
/// host hydration from `git diff HEAD`; read instantly to render the impact line
/// and to prefill the commit message.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EntitySummary {
    pub per_file: Vec<(String, Vec<EntityChange>)>,
    pub impact: Option<ImpactSummary>,
    /// Inter-entity blast-radius (items 313/316), set off-thread by the host
    /// graph builder when an entity graph exists for the diff's language. `None`
    /// when the LSP is off / no server / an unserved language — the footer then
    /// falls back to the intra-diff `impact` summary. See
    /// [`crate::semantic_graph`].
    pub blast: Option<crate::semantic_graph::BlastRadius>,
}

impl EntitySummary {
    /// Build from per-file entity changes (drops files with no entity churn).
    pub fn new(per_file: Vec<(String, Vec<EntityChange>)>) -> Self {
        let per_file: Vec<_> = per_file
            .into_iter()
            .filter(|(_, c)| !c.is_empty())
            .collect();
        let impact = (!per_file.is_empty()).then(|| impact_summary(&per_file));
        EntitySummary {
            per_file,
            impact,
            blast: None,
        }
    }

    /// The flat `(path, 1-based start line)` jump targets for the expanded
    /// breakdown, in *exactly* the order the panel renders entity rows — per
    /// file (skipping files with no churn), capped at [`ENTITY_ROW_CAP`] rows.
    /// The panel's semantic drill-in indexes this list by the row's ordinal, so
    /// this order must mirror the renderer's `.take(ENTITY_ROW_CAP)`.
    pub fn entity_targets(&self) -> Vec<(String, u32)> {
        let mut out = Vec::new();
        for (path, changes) in &self.per_file {
            if changes.is_empty() {
                continue;
            }
            for c in changes.iter().take(ENTITY_ROW_CAP) {
                out.push((path.clone(), c.start_line));
            }
        }
        out
    }
}

/// Aggregate per-file entity changes into an impact summary.
pub fn impact_summary(per_file: &[(String, Vec<EntityChange>)]) -> ImpactSummary {
    let files = per_file.iter().filter(|(_, c)| !c.is_empty()).count();
    // Count entities by kind for the summary line.
    let mut by_kind: Vec<(EntityKind, usize)> = Vec::new();
    let mut total = 0usize;
    for (_, changes) in per_file {
        for c in changes {
            total += 1;
            match by_kind.iter_mut().find(|(k, _)| *k == c.kind) {
                Some((_, n)) => *n += 1,
                None => by_kind.push((c.kind, 1)),
            }
        }
    }
    let parts: Vec<String> = by_kind
        .iter()
        .map(|(k, n)| format!("{n} {}{}", k.label(), if *n == 1 { "" } else { "s" }))
        .collect();
    let summary = if total == 0 {
        "no entity-level changes".to_string()
    } else {
        format!(
            "{} across {} file{}",
            parts.join(", "),
            files,
            if files == 1 { "" } else { "s" }
        )
    };
    ImpactSummary {
        entities: total,
        files,
        summary,
    }
}

// ─── Entity-derived commit messages (item 317) ──────────────────────────────

/// Compose a structural commit message from per-file entity changes — NO AI.
/// The subject states the dominant action over the top entities ("add `Bar`,
/// update `foo`"); the body lists each file and its entity changes. Returns an
/// empty string when there are no entity-level changes (caller leaves the
/// commit box blank for the user to fill).
pub fn derive_commit_message(per_file: &[(String, Vec<EntityChange>)]) -> String {
    let verb = |t: Touch| match t {
        Touch::Added => "add",
        Touch::Removed => "remove",
        Touch::Modified => "update",
    };
    // Flatten for the subject, ranked by churn (added+deleted) descending.
    let mut flat: Vec<&EntityChange> = per_file.iter().flat_map(|(_, c)| c.iter()).collect();
    if flat.is_empty() {
        return String::new();
    }
    flat.sort_by_key(|c| std::cmp::Reverse(c.added + c.deleted));
    let subject_parts: Vec<String> = flat
        .iter()
        .take(3)
        .map(|c| format!("{} `{}`", verb(c.touch), c.name))
        .collect();
    let mut subject = subject_parts.join(", ");
    if flat.len() > 3 {
        write!(subject, ", +{} more", flat.len() - 3).expect("writing to String cannot fail");
    }

    // Body: one section per file with entity bullets.
    let mut body = String::new();
    for (file, changes) in per_file {
        if changes.is_empty() {
            continue;
        }
        write!(body, "\n\n{file}:").expect("writing to String cannot fail");
        for c in changes {
            write!(
                body,
                "\n  - {} {} `{}` (+{} -{})",
                verb(c.touch),
                c.kind.label(),
                c.name,
                c.added,
                c.deleted
            )
            .expect("writing to String cannot fail");
        }
    }
    format!("{subject}{body}")
}

// ─── Entity-level blame (item 312) ──────────────────────────────────────────

/// Blame rolled up to an entity: its most-recent touching commit + how many
/// distinct commits its lines come from (churn/ownership signal).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityBlame {
    pub kind: EntityKind,
    pub name: String,
    pub last_sha: String,
    pub last_author: String,
    pub last_date: i64,
    pub commit_count: usize,
}

/// Group blame rows by the entity whose span their `lineno` falls in. Per
/// entity: the most-recent commit (max `date`) and the count of distinct
/// commits across its lines. Entities with no blame lines are omitted.
pub fn blame_entities(entities: &[Entity], blame: &[BlameRow]) -> Vec<EntityBlame> {
    entities
        .iter()
        .filter_map(|e| {
            let rows: Vec<&BlameRow> = blame
                .iter()
                .filter(|b| e.contains(b.lineno as u32))
                .collect();
            let last = rows.iter().max_by_key(|b| b.date)?;
            let mut shas: Vec<&str> = rows.iter().map(|b| b.sha.as_str()).collect();
            shas.sort_unstable();
            shas.dedup();
            Some(EntityBlame {
                kind: e.kind,
                name: e.name.clone(),
                last_sha: last.sha.clone(),
                last_author: last.author.clone(),
                last_date: last.date,
                commit_count: shas.len(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::patch::parse_patch;

    fn names(ents: &[Entity]) -> Vec<&str> {
        ents.iter().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn lang_from_path() {
        assert_eq!(Lang::from_path("src/main.rs"), Some(Lang::Rust));
        assert_eq!(Lang::from_path("a/b.tsx"), Some(Lang::Tsx));
        assert_eq!(Lang::from_path("x.ts"), Some(Lang::TypeScript));
        assert_eq!(Lang::from_path("x.py"), Some(Lang::Python));
        assert_eq!(Lang::from_path("x.go"), Some(Lang::Go));
        assert_eq!(Lang::from_path("README.md"), None);
        assert_eq!(Lang::from_path("noext"), None);
    }

    #[test]
    fn lang_from_path_ignores_extensionless_names_that_spell_an_extension() {
        // A root-level `go` wrapper script or a file named `rs` is not source.
        for path in ["go", "rs", "py", "ts", "dir/go", "a.d/go", "a.d\\rs"] {
            assert_eq!(Lang::from_path(path), None, "{path}");
        }
        assert_eq!(Lang::from_path("a.d/main.go"), Some(Lang::Go));
        assert_eq!(Lang::from_path("SRC/LIB.RS"), Some(Lang::Rust));
    }

    #[test]
    fn entities_for_diff_attributes_to_method_opened_on_class_line() {
        // `render` starts on the class's own first line, so both spans begin at
        // line 1; an edit inside `render` belongs to it, not to `Widget`.
        let new_source = "\
class Widget { render() {
    return 2;
  }
}
";
        let diff = "\
diff --git a/x.js b/x.js
--- a/x.js
+++ b/x.js
@@ -1,3 +1,3 @@
 class Widget { render() {
-    return 1;
+    return 2;
   }
";
        let files = parse_patch(diff);
        let changes = entities_for_diff(new_source, Lang::JavaScript, &files[0].hunks);
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!(changes[0].name, "render");
        assert_eq!((changes[0].added, changes[0].deleted), (1, 1));
    }

    #[test]
    fn entities_for_diff_attributes_shared_boundary_to_entity_starting_there() {
        // Line 2 closes `short` and starts `longer`; edits on that boundary
        // belong to the latter even though its span is wider.
        let new_source = "\
function short() {
  return 2; } function longer() {
  return 3;
  return 4;
}
";
        let diff = "\
diff --git a/x.js b/x.js
--- a/x.js
+++ b/x.js
@@ -1,2 +1,2 @@
 function short() {
-  return 1; } function longer() {
+  return 2; } function longer() {
";
        let files = parse_patch(diff);
        let changes = entities_for_diff(new_source, Lang::JavaScript, &files[0].hunks);
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!(changes[0].name, "longer");
        assert_eq!((changes[0].added, changes[0].deleted), (1, 1));
    }

    #[test]
    fn lang_key_round_trips_the_six_grammars() {
        for lang in [
            Lang::Rust,
            Lang::TypeScript,
            Lang::Tsx,
            Lang::JavaScript,
            Lang::Python,
            Lang::Go,
        ] {
            assert_eq!(Lang::from_key(lang.key()), Some(lang), "{}", lang.key());
        }
        assert_eq!(Lang::from_key("typescriptreact"), None);
        // A registry-only key has no tree-sitter grammar.
        assert_eq!(Lang::from_key("zig"), None);
        assert_eq!(Lang::from_key(""), None);
    }

    #[test]
    fn parse_rust_entities() {
        let src = "\
struct Point { x: i32 }

impl Point {
    fn norm(&self) -> i32 { self.x }
}

fn free() -> u8 { 0 }

const K: u8 = 3;
";
        let ents = parse_entities(src, Lang::Rust);
        let got = names(&ents);
        assert!(got.contains(&"Point"), "{got:?}");
        assert!(got.contains(&"norm"), "{got:?}");
        assert!(got.contains(&"free"), "{got:?}");
        assert!(got.contains(&"K"), "{got:?}");
        // The struct entity spans its single line.
        let pt = ents.iter().find(|e| e.name == "Point").unwrap();
        assert_eq!(pt.kind, EntityKind::Struct);
        assert_eq!(pt.start_line, 1);
    }

    #[test]
    fn parse_typescript_entities() {
        let src = "\
export function greet(n: string) { return n; }
class Box { area() { return 1; } }
interface Shape { sides: number; }
const add = (a: number, b: number) => a + b;
";
        let ts_ents = parse_entities(src, Lang::TypeScript);
        let got = names(&ts_ents);
        assert!(got.contains(&"greet"), "{got:?}");
        assert!(got.contains(&"Box"), "{got:?}");
        assert!(got.contains(&"area"), "{got:?}");
        assert!(got.contains(&"Shape"), "{got:?}");
        assert!(got.contains(&"add"), "{got:?}");
    }

    #[test]
    fn parse_python_and_go_entities() {
        let py = "\
def top():
    pass

class C:
    def method(self):
        pass
";
        let py_ents = parse_entities(py, Lang::Python);
        let got = names(&py_ents);
        assert!(
            got.contains(&"top") && got.contains(&"C") && got.contains(&"method"),
            "{got:?}"
        );

        let go = "\
package main

func Free() {}

type T struct { x int }

func (t T) Method() {}
";
        let go_ents = parse_entities(go, Lang::Go);
        let got = names(&go_ents);
        assert!(
            got.contains(&"Free") && got.contains(&"T") && got.contains(&"Method"),
            "{got:?}"
        );
    }

    #[test]
    fn parse_javascript_and_tsx_entities() {
        let js = "\
function f() {}
class Widget { render() { return 0; } }
const g = () => 1;
";
        let js_ents = parse_entities(js, Lang::JavaScript);
        let got = names(&js_ents);
        assert!(
            got.contains(&"f") && got.contains(&"Widget") && got.contains(&"g"),
            "{got:?}"
        );

        let tsx = "\
export function View() { return null; }
const Btn = () => null;
";
        let tsx_ents = parse_entities(tsx, Lang::Tsx);
        let got = names(&tsx_ents);
        assert!(got.contains(&"View") && got.contains(&"Btn"), "{got:?}");
    }

    #[test]
    fn entities_for_diff_added_and_removed_touch() {
        // A brand-new function (all adds) → Touch::Added.
        let new_source = "\
fn keep() {}

fn fresh() -> i32 {
    7
}
";
        let added = "\
diff --git a/x.rs b/x.rs
--- a/x.rs
+++ b/x.rs
@@ -2,0 +3,4 @@
+fn fresh() -> i32 {
+    7
+}
+
";
        let f = parse_patch(added);
        let ch = entities_for_diff(new_source, Lang::Rust, &f[0].hunks);
        let fresh = ch.iter().find(|c| c.name == "fresh").unwrap();
        assert_eq!(fresh.touch, Touch::Added);
        assert!(fresh.added > 0 && fresh.deleted == 0);

        // A hunk that only deletes lines inside `keep` → Touch::Removed.
        let removed = "\
diff --git a/x.rs b/x.rs
--- a/x.rs
+++ b/x.rs
@@ -1,2 +1,1 @@
 fn keep() {}
-    stale
";
        let f = parse_patch(removed);
        let ch = entities_for_diff(new_source, Lang::Rust, &f[0].hunks);
        if let Some(keep) = ch.iter().find(|c| c.name == "keep") {
            assert_eq!(keep.touch, Touch::Removed);
            assert!(keep.deleted > 0 && keep.added == 0);
        }
    }

    #[test]
    fn entities_for_diff_insert_into_existing_body_is_modified_not_added() {
        // One line inserted into a function that already existed: the entity
        // is edited, not new, so it must not read as "add `grow`".
        let new_source = "\
fn grow() -> i32 {
    let x = 1;
    let y = 2;
    x + y
}
";
        let diff = "\
diff --git a/x.rs b/x.rs
--- a/x.rs
+++ b/x.rs
@@ -1,4 +1,5 @@
 fn grow() -> i32 {
     let x = 1;
+    let y = 2;
     x + y
 }
";
        let files = parse_patch(diff);
        let changes = entities_for_diff(new_source, Lang::Rust, &files[0].hunks);
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!(changes[0].name, "grow");
        assert_eq!((changes[0].added, changes[0].deleted), (1, 0));
        assert_eq!(changes[0].touch, Touch::Modified);
    }

    #[test]
    fn entities_for_diff_new_class_with_methods_is_added() {
        // A wholly new class is Added even though its method lines are
        // attributed to the (also new) method.
        let new_source = "\
class Widget {
  render() {
    return 1;
  }
}
";
        let diff = "\
diff --git a/x.js b/x.js
--- a/x.js
+++ b/x.js
@@ -0,0 +1,5 @@
+class Widget {
+  render() {
+    return 1;
+  }
+}
";
        let files = parse_patch(diff);
        let changes = entities_for_diff(new_source, Lang::JavaScript, &files[0].hunks);
        assert_eq!(changes.len(), 2, "{changes:?}");
        assert!(
            changes.iter().all(|c| c.touch == Touch::Added),
            "{changes:?}"
        );
    }

    #[test]
    fn go_grouped_type_declaration_gives_each_type_its_own_span() {
        let src = "\
package main

type (
\tA struct {
\t\tx int
\t}
\tB struct {
\t\ty int
\t}
)
";
        let ents = parse_entities(src, Lang::Go);
        let a = ents.iter().find(|e| e.name == "A").unwrap();
        let b = ents.iter().find(|e| e.name == "B").unwrap();
        assert_eq!((a.start_line, a.end_line), (4, 6), "{ents:?}");
        assert_eq!((b.start_line, b.end_line), (7, 9), "{ents:?}");
        assert_eq!(a.kind, EntityKind::Struct);

        // An edit inside `A` belongs to `A`, not to the group's last type.
        let diff = "\
diff --git a/x.go b/x.go
--- a/x.go
+++ b/x.go
@@ -4,3 +4,3 @@ type (
 \tA struct {
-\t\tz int
+\t\tx int
 \t}
";
        let files = parse_patch(diff);
        let changes = entities_for_diff(src, Lang::Go, &files[0].hunks);
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!(changes[0].name, "A");
    }

    #[test]
    fn entities_for_diff_empty_when_no_entities() {
        // A file with no recognized entities yields no entity changes.
        let diff = "\
diff --git a/x.rs b/x.rs
--- a/x.rs
+++ b/x.rs
@@ -1,1 +1,1 @@
-use a;
+use b;
";
        let f = parse_patch(diff);
        assert!(entities_for_diff("use b;\n", Lang::Rust, &f[0].hunks).is_empty());
    }

    #[test]
    fn malformed_source_never_panics() {
        let _ = parse_entities("fn fn fn (((", Lang::Rust); // best-effort: test smoke: this path must not panic
        let _ = parse_entities("", Lang::Python); // best-effort: test smoke: this path must not panic
    }

    #[test]
    fn entities_for_diff_attributes_churn() {
        // New file: two functions; a hunk edits the body of `b`.
        let new_source = "\
fn a() -> i32 {
    1
}

fn b() -> i32 {
    42
}
";
        let diff = "\
diff --git a/x.rs b/x.rs
--- a/x.rs
+++ b/x.rs
@@ -5,3 +5,3 @@ fn b() -> i32 {
 fn b() -> i32 {
-    2
+    42
 }
";
        let files = parse_patch(diff);
        assert_eq!(files.len(), 1, "{files:?}");
        let changes = entities_for_diff(new_source, Lang::Rust, &files[0].hunks);
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!(changes[0].name, "b");
        assert_eq!(changes[0].added, 1);
        assert_eq!(changes[0].deleted, 1);
        assert_eq!(changes[0].touch, Touch::Modified);
        // `fn b` starts on line 5 of the new source — the jump target.
        assert_eq!(changes[0].start_line, 5);
    }

    #[test]
    fn impact_summary_counts_kinds_and_files() {
        let per_file = vec![
            (
                "a.rs".to_string(),
                vec![
                    EntityChange {
                        kind: EntityKind::Function,
                        name: "a".into(),
                        added: 2,
                        deleted: 0,
                        touch: Touch::Added,
                        start_line: 1,
                    },
                    EntityChange {
                        kind: EntityKind::Function,
                        name: "b".into(),
                        added: 1,
                        deleted: 1,
                        touch: Touch::Modified,
                        start_line: 1,
                    },
                ],
            ),
            (
                "b.rs".to_string(),
                vec![EntityChange {
                    kind: EntityKind::Struct,
                    name: "S".into(),
                    added: 0,
                    deleted: 3,
                    touch: Touch::Removed,
                    start_line: 1,
                }],
            ),
        ];
        let s = impact_summary(&per_file);
        assert_eq!(s.entities, 3);
        assert_eq!(s.files, 2);
        assert!(s.summary.contains("2 fns"), "{}", s.summary);
        assert!(s.summary.contains("1 struct"), "{}", s.summary);
        assert!(s.summary.contains("across 2 files"), "{}", s.summary);
    }

    #[test]
    fn impact_summary_empty() {
        assert_eq!(impact_summary(&[]).summary, "no entity-level changes");
    }

    #[test]
    fn entity_targets_mirrors_render_order_and_cap() {
        let ec = |name: &str, line: u32| EntityChange {
            kind: EntityKind::Function,
            name: name.into(),
            added: 1,
            deleted: 0,
            touch: Touch::Added,
            start_line: line,
        };
        // File with more than the cap; an empty file dropped by `new`; and a
        // second real file after it. Targets must follow that render order.
        let over_cap: Vec<EntityChange> = (0..ENTITY_ROW_CAP as u32 + 3)
            .map(|i| ec(&format!("f{i}"), 100 + i))
            .collect();
        let sum = EntitySummary::new(vec![
            ("a.rs".into(), over_cap),
            ("empty.rs".into(), vec![]),
            ("b.rs".into(), vec![ec("g", 7)]),
        ]);
        let targets = sum.entity_targets();
        // a.rs contributes exactly ENTITY_ROW_CAP rows, then b.rs one.
        assert_eq!(targets.len(), ENTITY_ROW_CAP + 1);
        assert_eq!(targets[0], ("a.rs".to_string(), 100));
        assert_eq!(
            targets[ENTITY_ROW_CAP - 1],
            ("a.rs".to_string(), 100 + ENTITY_ROW_CAP as u32 - 1)
        );
        // The dropped empty file leaves no gap; b.rs's entity is last.
        assert_eq!(targets[ENTITY_ROW_CAP], ("b.rs".to_string(), 7));
    }

    #[test]
    fn derive_commit_message_structures_subject_and_body() {
        let per_file = vec![
            (
                "src/a.rs".to_string(),
                vec![EntityChange {
                    kind: EntityKind::Struct,
                    name: "Bar".into(),
                    added: 10,
                    deleted: 0,
                    touch: Touch::Added,
                    start_line: 1,
                }],
            ),
            (
                "src/b.rs".to_string(),
                vec![EntityChange {
                    kind: EntityKind::Function,
                    name: "foo".into(),
                    added: 1,
                    deleted: 1,
                    touch: Touch::Modified,
                    start_line: 1,
                }],
            ),
        ];
        let msg = derive_commit_message(&per_file);
        let subject = msg.lines().next().unwrap();
        // Highest churn (Bar, +10) leads the subject.
        assert!(subject.starts_with("add `Bar`"), "{subject}");
        assert!(subject.contains("update `foo`"), "{subject}");
        // Body lists files + entity bullets.
        assert!(msg.contains("src/a.rs:"));
        assert!(msg.contains("- add struct `Bar` (+10 -0)"));
        assert!(msg.contains("- update fn `foo` (+1 -1)"));
        // Empty input → empty message.
        assert_eq!(derive_commit_message(&[]), "");
    }

    #[test]
    fn derive_commit_message_truncates_long_subjects() {
        let changes: Vec<EntityChange> = (0..5)
            .map(|i| EntityChange {
                kind: EntityKind::Function,
                name: format!("f{i}"),
                added: 5 - i,
                deleted: 0,
                touch: Touch::Added,
                start_line: 1,
            })
            .collect();
        let msg = derive_commit_message(&[("x.rs".into(), changes)]);
        let subject = msg.lines().next().unwrap();
        assert!(subject.contains("+2 more"), "{subject}");
    }

    #[test]
    fn blame_entities_groups_by_span() {
        let entities = vec![
            Entity {
                kind: EntityKind::Function,
                name: "a".into(),
                start_line: 1,
                end_line: 3,
            },
            Entity {
                kind: EntityKind::Function,
                name: "b".into(),
                start_line: 5,
                end_line: 8,
            },
        ];
        let row = |sha: &str, date: i64, lineno: usize| BlameRow {
            sha: sha.into(),
            author: format!("auth-{sha}"),
            date,
            lineno,
            content: String::new(),
        };
        let blame = vec![
            row("aaa1111", 100, 1),
            row("aaa1111", 100, 2),
            row("bbb2222", 300, 6), // newer, in b
            row("ccc3333", 200, 7), // older, in b
        ];
        let out = blame_entities(&entities, &blame);
        let a = out.iter().find(|e| e.name == "a").unwrap();
        assert_eq!(a.last_sha, "aaa1111");
        assert_eq!(a.commit_count, 1);
        let b = out.iter().find(|e| e.name == "b").unwrap();
        assert_eq!(b.last_sha, "bbb2222", "newest commit wins");
        assert_eq!(b.last_date, 300);
        assert_eq!(b.commit_count, 2, "two distinct commits in b");
        // An entity with no blame lines is omitted.
        let none = blame_entities(
            &[Entity {
                kind: EntityKind::Struct,
                name: "Z".into(),
                start_line: 50,
                end_line: 60,
            }],
            &blame,
        );
        assert!(none.is_empty());
    }

    #[test]
    fn entity_kind_label_for_every_variant() {
        let pairs = [
            (EntityKind::Function, "fn"),
            (EntityKind::Method, "method"),
            (EntityKind::Struct, "struct"),
            (EntityKind::Enum, "enum"),
            (EntityKind::Trait, "trait"),
            (EntityKind::Impl, "impl"),
            (EntityKind::Class, "class"),
            (EntityKind::Interface, "interface"),
            (EntityKind::TypeAlias, "type"),
            (EntityKind::Const, "const"),
            (EntityKind::Module, "mod"),
        ];
        for (kind, label) in pairs {
            assert_eq!(kind.label(), label, "{kind:?}");
        }
    }

    #[test]
    fn entity_kind_from_node_kind_maps_and_rejects() {
        // A representative node kind for each grammar family.
        assert_eq!(
            EntityKind::from_node_kind("method_declaration"),
            Some(EntityKind::Method)
        );
        assert_eq!(
            EntityKind::from_node_kind("interface_declaration"),
            Some(EntityKind::Interface)
        );
        assert_eq!(
            EntityKind::from_node_kind("class_definition"),
            Some(EntityKind::Class)
        );
        assert_eq!(
            EntityKind::from_node_kind("type_alias_declaration"),
            Some(EntityKind::TypeAlias)
        );
        assert_eq!(
            EntityKind::from_node_kind("static_item"),
            Some(EntityKind::Const)
        );
        assert_eq!(
            EntityKind::from_node_kind("mod_item"),
            Some(EntityKind::Module)
        );
        // An unsurfaced node kind → None.
        assert_eq!(EntityKind::from_node_kind("comment"), None);
    }

    #[test]
    fn entity_contains_boundaries() {
        let e = Entity {
            kind: EntityKind::Function,
            name: "f".into(),
            start_line: 3,
            end_line: 5,
        };
        assert!(!e.contains(2));
        assert!(e.contains(3));
        assert!(e.contains(4));
        assert!(e.contains(5));
        assert!(!e.contains(6));
    }

    #[test]
    fn entity_summary_new_filters_empty_files_and_builds_impact() {
        let per_file = vec![
            (
                "a.rs".to_string(),
                vec![EntityChange {
                    kind: EntityKind::Function,
                    name: "f".into(),
                    added: 1,
                    deleted: 0,
                    touch: Touch::Added,
                    start_line: 1,
                }],
            ),
            // This file has no entity churn and must be dropped.
            ("empty.rs".to_string(), Vec::new()),
        ];
        let s = EntitySummary::new(per_file);
        assert_eq!(s.per_file.len(), 1);
        assert_eq!(s.per_file[0].0, "a.rs");
        let impact = s.impact.expect("impact present when churn exists");
        assert_eq!(impact.entities, 1);
        assert_eq!(impact.files, 1);
    }

    #[test]
    fn entity_summary_new_empty_has_no_impact() {
        let s = EntitySummary::new(Vec::new());
        assert!(s.per_file.is_empty());
        assert!(s.impact.is_none());
        // Default is equivalent to an empty summary.
        assert_eq!(EntitySummary::default(), s);
    }

    #[test]
    fn impact_summary_singular_grammar_one_file_one_entity() {
        let per_file = vec![(
            "only.rs".to_string(),
            vec![EntityChange {
                kind: EntityKind::Struct,
                name: "S".into(),
                added: 1,
                deleted: 0,
                touch: Touch::Added,
                start_line: 1,
            }],
        )];
        let s = impact_summary(&per_file);
        // Singular: "1 struct across 1 file" (no trailing 's').
        assert!(s.summary.contains("1 struct"), "{}", s.summary);
        assert!(s.summary.contains("across 1 file"), "{}", s.summary);
        assert!(!s.summary.contains("files"), "{}", s.summary);
    }

    #[test]
    fn derive_commit_message_skips_empty_file_sections() {
        let per_file = vec![
            (
                "kept.rs".to_string(),
                vec![EntityChange {
                    kind: EntityKind::Function,
                    name: "g".into(),
                    added: 2,
                    deleted: 1,
                    touch: Touch::Modified,
                    start_line: 1,
                }],
            ),
            // Empty section must be skipped in the body.
            ("skipped.rs".to_string(), Vec::new()),
        ];
        let msg = derive_commit_message(&per_file);
        assert!(msg.contains("kept.rs:"));
        assert!(!msg.contains("skipped.rs"));
        assert!(msg.starts_with("update `g`"));
    }

    #[test]
    fn entities_for_diff_in_reuses_parsed_entities() {
        // A caller holding the parsed entity list attributes the diff without a
        // second parse, and gets exactly what the parsing entry point returns.
        let new_source = "\
fn a() -> i32 {
    1
}

fn b() -> i32 {
    42
}
";
        let diff = "\
diff --git a/x.rs b/x.rs
--- a/x.rs
+++ b/x.rs
@@ -5,3 +5,3 @@ fn b() -> i32 {
 fn b() -> i32 {
-    2
+    42
 }
";
        let files = parse_patch(diff);
        let entities = parse_entities(new_source, Lang::Rust);
        let reused = entities_for_diff_in(&entities, &files[0].hunks);
        assert_eq!(
            reused,
            entities_for_diff(new_source, Lang::Rust, &files[0].hunks)
        );
        assert_eq!(reused.len(), 1, "{reused:?}");
        assert_eq!(reused[0].name, "b");
        // The attribution reads only the spans it is given: a hand-built list
        // (no source at all) attributes the same hunk.
        let spans = vec![Entity {
            kind: EntityKind::Function,
            name: "b".into(),
            start_line: 5,
            end_line: 7,
        }];
        let by_span = entities_for_diff_in(&spans, &files[0].hunks);
        assert_eq!(by_span.len(), 1);
        assert_eq!((by_span[0].added, by_span[0].deleted), (1, 1));
        assert!(entities_for_diff_in(&[], &files[0].hunks).is_empty());
    }

    #[test]
    fn entities_for_diff_drops_churn_outside_any_entity() {
        // Imports (outside any function) churn but are not attributed.
        let new_source = "\
use std::io;

fn inside() -> i32 {
    1
}
";
        let diff = "\
diff --git a/x.rs b/x.rs
--- a/x.rs
+++ b/x.rs
@@ -1,1 +1,1 @@
-use std::fmt;
+use std::io;
";
        let files = parse_patch(diff);
        let changes = entities_for_diff(new_source, Lang::Rust, &files[0].hunks);
        // The import edit lands outside `inside`, so no entity change recorded.
        assert!(changes.is_empty(), "{changes:?}");
    }
}
