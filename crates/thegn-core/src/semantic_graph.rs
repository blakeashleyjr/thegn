//! Semantic blast-radius (items 313 / 316): the *inter-entity* impact graph.
//!
//! Where [`crate::semantic`] answers "what did this diff change?" (the entities
//! *within* the patch), this module answers the question that makes a review
//! actionable: "**who depends on what I changed, and is any of it untested?**"
//!
//! Edges are `caller → callee` relationships sourced from the language server's
//! `textDocument/references` (never hand-rolled name resolution) — but that I/O
//! lives in the host. This module is the **pure** half: a stable entity join
//! key, the location→entity mapper, a path/name test-coverage classifier, a
//! total risk score, and the [`BlastRadius`] summary the footer and MCP tool
//! render. All of it takes owned data and returns owned data — no LSP, no DB, no
//! clock — so it is unit-tested under the 95% core coverage gate.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::semantic::{Entity, EntityKind, Touch};

/// A stable, content-free join key for an entity across parses. Two parses of an
/// unchanged entity yield the same id; changing the repo, file, name, or kind
/// yields a different id. Fields are separated so `("ab","c")` cannot collide
/// with `("a","bc")`.
pub fn entity_id(repo: &str, file: &str, qualified_name: &str, kind: EntityKind) -> String {
    stable_entity_id(&[repo, file, qualified_name, kind.as_db_str()])
}

/// A stable join key for an entity when the parser's name is not unique in its
/// file. The 1-based start line distinguishes same-named methods or functions.
pub fn entity_id_at(
    repo: &str,
    file: &str,
    qualified_name: &str,
    kind: EntityKind,
    start_line: u32,
) -> String {
    let line = start_line.to_string();
    stable_entity_id(&[repo, file, qualified_name, kind.as_db_str(), &line])
}

fn stable_entity_id(parts: &[&str]) -> String {
    // Fixed FNV-1a 64-bit: unlike DefaultHasher, the algorithm is part of this
    // implementation and remains stable across Rust toolchain upgrades.
    let mut hash = 0xcbf29ce484222325u64;
    for part in parts {
        for byte in part.as_bytes().iter().copied().chain([0]) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    format!("{hash:016x}")
}

/// A caller reference location: a 1-based line in a file. LSP 0-based positions
/// are normalized to this shape at the host I/O edge before reaching the mapper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefLoc {
    pub file: String,
    /// 1-based line number.
    pub line: u32,
}

/// A reference location resolved to the entity that encloses it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRef {
    pub file: String,
    pub entity: Entity,
}

/// Resolve each caller location to the entity that encloses it, using
/// [`Entity::contains`]. When spans nest, the innermost (narrowest span, the same
/// rule [`crate::semantic::entities_for_diff`] uses) wins. Locations that fall in
/// no entity (module-level, comments) or in an unknown file are dropped.
pub fn map_reference_to_entity(
    refs: &[RefLoc],
    entities_by_file: &BTreeMap<String, Vec<Entity>>,
) -> Vec<ResolvedRef> {
    let mut out = Vec::new();
    for r in refs {
        let Some(entities) = entities_by_file.get(&r.file) else {
            continue;
        };
        if let Some(i) = crate::semantic::innermost_containing(entities, r.line) {
            out.push(ResolvedRef {
                file: r.file.clone(),
                entity: entities[i].clone(),
            });
        }
    }
    out
}

/// Whether an entity is a test, from a pure path/name heuristic (no grammar
/// changes; refinable later). A test *caller* marks its callee covered.
pub fn is_test_entity(file: &str, name: &str) -> bool {
    let f = file.replace('\\', "/");
    let base = f.rsplit('/').next().unwrap_or(f.as_str());
    let path_test = f.contains("/tests/")
        || f.split('/').next() == Some("tests")
        || base.ends_with("_test.rs")
        || base.ends_with("_test.go")
        || base.ends_with("_test.py")
        || (base.starts_with("test_") && base.ends_with(".py"))
        || base.ends_with(".test.ts")
        || base.ends_with(".test.tsx")
        || base.ends_with(".test.js")
        || base.ends_with(".test.jsx")
        || base.ends_with(".spec.ts")
        || base.ends_with(".spec.tsx")
        || base.ends_with(".spec.js")
        || base.ends_with(".spec.jsx");
    let name_test = name.starts_with("test_")
        || matches!(name, "it" | "describe" | "test")
        || (base.ends_with(".go") && is_go_test_name(name));
    path_test || name_test
}

/// Go test/bench/example convention: `TestXxx`/`BenchmarkXxx`/`ExampleXxx` where
/// the suffix begins with a non-lowercase rune (so `Test_login` is a test, but
/// `Testable` is not).
fn is_go_test_name(name: &str) -> bool {
    for prefix in ["Test", "Benchmark", "Example"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            match rest.chars().next() {
                Some(c) if !is_go_lowercase(c) => return true,
                _ => {}
            }
        }
    }
    false
}

/// Match Go's Unicode `Lower` table (general category `Ll`). Rust's derived
/// `Lowercase` property is `Ll` plus `Other_Lowercase`: modifier letters such
/// as U+02B0, the ordinal indicators `ª`/`º`, small roman numerals, circled
/// letters and the like, none of which Go classifies as lowercase for this
/// naming rule. The ranges below are Unicode 15's `Other_Lowercase` set.
fn is_go_lowercase(c: char) -> bool {
    c.is_lowercase()
        && !matches!(
            c,
            '\u{00AA}'
                | '\u{00BA}'
                | '\u{02B0}'..='\u{02B8}'
                | '\u{02C0}'..='\u{02C1}'
                | '\u{02E0}'..='\u{02E4}'
                | '\u{0345}'
                | '\u{037A}'
                | '\u{10FC}'
                | '\u{1D2C}'..='\u{1D6A}'
                | '\u{1D78}'
                | '\u{1D9B}'..='\u{1DBF}'
                | '\u{2071}'
                | '\u{207F}'
                | '\u{2090}'..='\u{209C}'
                | '\u{2170}'..='\u{217F}'
                | '\u{24D0}'..='\u{24E9}'
                | '\u{2C7C}'..='\u{2C7D}'
                | '\u{A69C}'..='\u{A69D}'
                | '\u{A770}'
                | '\u{A7F2}'..='\u{A7F4}'
                | '\u{A7F8}'..='\u{A7F9}'
                | '\u{AB5C}'..='\u{AB5F}'
                | '\u{AB69}'
                | '\u{10780}'
                | '\u{10783}'..='\u{10785}'
                | '\u{10787}'..='\u{107B0}'
                | '\u{107B2}'..='\u{107BA}'
                | '\u{1E030}'..='\u{1E06D}'
        )
}

/// Only callable entities are eligible to be flagged "untested" — flagging a
/// changed `struct`/`const`/`mod` with no test caller would be noise.
fn kind_is_testable(kind: EntityKind) -> bool {
    matches!(kind, EntityKind::Function | EntityKind::Method)
}

/// A changed entity (a callee) from the current diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedEntity {
    pub id: String,
    pub name: String,
    pub kind: EntityKind,
    pub touch: Touch,
}

/// A caller of a changed entity, resolved back to its enclosing entity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallerRef {
    pub id: String,
    pub file: String,
    pub name: String,
    pub kind: EntityKind,
}

/// Coverage classification: which changed entities are covered by a test caller
/// and which callable ones are untested.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Coverage {
    pub covered: Vec<String>,
    pub untested: Vec<String>,
}

/// Classify each changed entity: a caller for which [`is_test_entity`] holds
/// marks its callee *covered*; a changed **callable** entity with zero test
/// callers is *untested*. Non-callable kinds are neither.
pub fn classify_coverage(
    changed: &[ChangedEntity],
    callers_by_changed: &BTreeMap<String, Vec<CallerRef>>,
) -> Coverage {
    let mut cov = Coverage::default();
    for c in changed {
        let has_test = callers_by_changed
            .get(&c.id)
            .into_iter()
            .flatten()
            .any(|cr| is_test_entity(&cr.file, &cr.name));
        if has_test {
            cov.covered.push(c.id.clone());
        } else if kind_is_testable(c.kind) {
            cov.untested.push(c.id.clone());
        }
    }
    cov
}

/// A risk band. Total and deterministic — the same inputs always yield the same
/// band, so tests can pin the thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Risk {
    Low,
    Medium,
    High,
}

impl Risk {
    pub fn as_str(self) -> &'static str {
        match self {
            Risk::Low => "low",
            Risk::Medium => "medium",
            Risk::High => "high",
        }
    }
}

/// Fold fan-out breadth, untested count, removed-entity severity, and change
/// breadth into a `low|medium|high` band. Monotonic in every input (holding the
/// others fixed) and total, so the threshold bands are pinnable by tests.
pub fn risk_score(
    changed: usize,
    callers: usize,
    files: usize,
    untested: usize,
    has_removed: bool,
) -> Risk {
    let mut score = 0u32;
    // Fan-out breadth.
    if callers >= 10 || files >= 5 {
        score += 2;
    } else if callers >= 3 || files >= 2 {
        score += 1;
    }
    // Untested surface.
    if untested >= 3 {
        score += 2;
    } else if untested >= 1 {
        score += 1;
    }
    // A removed entity is potentially breaking for every caller.
    if has_removed {
        score += 1;
    }
    // Sheer breadth of the change.
    if changed >= 5 {
        score += 1;
    }
    if score >= 4 {
        Risk::High
    } else if score >= 2 {
        Risk::Medium
    } else {
        Risk::Low
    }
}

/// The blast-radius summary the footer and MCP tool render: how many entities
/// changed, how many distinct callers reach them across how many files, how many
/// are untested, and the overall risk band.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlastRadius {
    pub changed: usize,
    pub callers: usize,
    pub files: usize,
    pub untested: usize,
    pub risk: Risk,
}

impl BlastRadius {
    /// The one-line footer/tool render, e.g.
    /// "3 changed · 14 callers/6 files · 2 untested · risk:high".
    pub fn render(&self) -> String {
        format!(
            "{} changed · {} callers/{} files · {} untested · risk:{}",
            self.changed,
            self.callers,
            self.files,
            self.untested,
            self.risk.as_str()
        )
    }
}

/// Compose the pure classification + risk into a [`BlastRadius`] from the changed
/// (callee) set and each changed entity's resolved callers. Distinct callers and
/// files are counted across the whole change.
pub fn compute_blast_radius(
    changed: &[ChangedEntity],
    callers_by_changed: &BTreeMap<String, Vec<CallerRef>>,
) -> BlastRadius {
    let cov = classify_coverage(changed, callers_by_changed);
    let has_removed = changed.iter().any(|c| c.touch == Touch::Removed);
    let mut caller_ids: BTreeSet<&str> = BTreeSet::new();
    let mut files: BTreeSet<&str> = BTreeSet::new();
    for callers in callers_by_changed.values() {
        for cr in callers {
            caller_ids.insert(cr.id.as_str());
            files.insert(cr.file.as_str());
        }
    }
    let risk = risk_score(
        changed.len(),
        caller_ids.len(),
        files.len(),
        cov.untested.len(),
        has_removed,
    );
    BlastRadius {
        changed: changed.len(),
        callers: caller_ids.len(),
        files: files.len(),
        untested: cov.untested.len(),
        risk,
    }
}

/// A caller of a changed entity in the serializable [`BlastReport`]. `kind` is
/// the stable [`EntityKind::label`] string (the enum itself is not `Serialize`).
/// Serialize-only — the `&'static str` labels are an output projection, never
/// deserialized back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CallerInfo {
    pub file: String,
    pub name: String,
    pub kind: &'static str,
}

/// One changed entity in the [`BlastReport`]: what it is, how the diff touched
/// it, whether a test caller covers it, and its callers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChangedEntityReport {
    pub name: String,
    pub kind: &'static str,
    /// `"added" | "removed" | "modified"`.
    pub touch: &'static str,
    pub tested: bool,
    pub callers: Vec<CallerInfo>,
}

/// The full, serializable blast-radius report an external consumer (the
/// `semantic.blast_radius` MCP tool) receives: the aggregate [`BlastRadius`]
/// summary plus the per-entity detail (changed entities with their callers and
/// coverage). Pure — built from owned data, unit-tested to the core gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlastReport {
    pub summary: BlastRadius,
    pub changed: Vec<ChangedEntityReport>,
}

/// The `"added" | "removed" | "modified"` label for a [`Touch`].
fn touch_label(touch: Touch) -> &'static str {
    match touch {
        Touch::Added => "added",
        Touch::Removed => "removed",
        Touch::Modified => "modified",
    }
}

/// Compose the detailed, serializable [`BlastReport`] from the changed (callee)
/// set and each changed entity's resolved callers. Shares the pure
/// classification + summary with [`compute_blast_radius`], so the aggregate
/// counts in `summary` always agree with the per-entity `changed` detail.
pub fn compute_blast_report(
    changed: &[ChangedEntity],
    callers_by_changed: &BTreeMap<String, Vec<CallerRef>>,
) -> BlastReport {
    let summary = compute_blast_radius(changed, callers_by_changed);
    let changed_detail = changed
        .iter()
        .map(|c| {
            let callers = callers_by_changed.get(&c.id).cloned().unwrap_or_default();
            let tested = callers.iter().any(|cr| is_test_entity(&cr.file, &cr.name));
            ChangedEntityReport {
                name: c.name.clone(),
                kind: c.kind.label(),
                touch: touch_label(c.touch),
                tested,
                callers: callers
                    .into_iter()
                    .map(|cr| CallerInfo {
                        file: cr.file,
                        name: cr.name,
                        kind: cr.kind.label(),
                    })
                    .collect(),
            }
        })
        .collect();
    BlastReport {
        summary,
        changed: changed_detail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic::{Lang, parse_entities};

    fn ent(kind: EntityKind, name: &str, start: u32, end: u32) -> Entity {
        Entity {
            kind,
            name: name.to_string(),
            start_line: start,
            end_line: end,
        }
    }

    // ─── entity_id ──────────────────────────────────────────────────────────

    #[test]
    fn entity_id_is_stable_and_discriminating() {
        let a = entity_id("repo", "src/a.rs", "foo", EntityKind::Function);
        assert_eq!(
            a,
            entity_id("repo", "src/a.rs", "foo", EntityKind::Function)
        );
        // Any field change → different id.
        assert_ne!(
            a,
            entity_id("repo2", "src/a.rs", "foo", EntityKind::Function)
        );
        assert_ne!(
            a,
            entity_id("repo", "src/b.rs", "foo", EntityKind::Function)
        );
        assert_ne!(
            a,
            entity_id("repo", "src/a.rs", "bar", EntityKind::Function)
        );
        assert_ne!(a, entity_id("repo", "src/a.rs", "foo", EntityKind::Method));
    }

    #[test]
    fn entity_id_field_boundaries_do_not_collide() {
        // "ab"+"c" must not hash the same as "a"+"bc".
        assert_ne!(
            entity_id("ab", "c", "n", EntityKind::Const),
            entity_id("a", "bc", "n", EntityKind::Const)
        );
    }

    #[test]
    fn entity_id_at_distinguishes_same_named_entities_in_one_file() {
        let first = entity_id_at("repo", "src/a.rs", "new", EntityKind::Method, 4);
        let second = entity_id_at("repo", "src/a.rs", "new", EntityKind::Method, 18);

        assert_ne!(first, second);
        assert_eq!(
            first,
            entity_id_at("repo", "src/a.rs", "new", EntityKind::Method, 4)
        );
    }

    #[test]
    fn same_named_members_in_distinct_impl_blocks_have_distinct_ids() {
        let source = "impl First { fn new() {} }\nimpl Second { fn new() {} }\n";
        let entities = parse_entities(source, Lang::Rust);
        let methods: Vec<_> = entities
            .iter()
            .filter(|entity| entity.kind == EntityKind::Function && entity.name == "new")
            .collect();

        assert_eq!(methods.len(), 2);
        assert_ne!(
            entity_id_at(
                "repo",
                "src/a.rs",
                &methods[0].name,
                methods[0].kind,
                methods[0].start_line
            ),
            entity_id_at(
                "repo",
                "src/a.rs",
                &methods[1].name,
                methods[1].kind,
                methods[1].start_line
            )
        );
    }

    #[test]
    fn entity_id_uses_a_pinned_stable_hash() {
        assert_eq!(
            entity_id("repo", "src/a.rs", "foo", EntityKind::Function),
            "9d1b5e4ecf1b95b8"
        );
    }

    #[test]
    fn go_test_name_accepts_non_lowercase_suffix_runes() {
        assert!(is_go_test_name("Test_login"));
        assert!(is_go_test_name("Benchmark9"));
        assert!(!is_go_test_name("Test"));
        assert!(!is_go_test_name("Testable"));
        assert!(is_go_test_name("Testʰ"));
        assert!(is_test_entity("pkg/example.go", "Test_login"));
        assert!(!is_test_entity("pkg/example.ts", "Test_login"));
        assert!(!is_test_entity("pkg/example.ts", "Testʰ"));
        assert!(is_test_entity("pkg/example.go", "Testʰ"));
        assert!(!is_test_entity("pkg/example.go", "Test"));
    }

    #[test]
    fn go_test_name_treats_every_other_lowercase_rune_as_non_lowercase() {
        // Go's `unicode.IsLower` is category Ll only: ordinal indicators,
        // modifier letters beyond U+02B0, small roman numerals and circled
        // letters are not lowercase, so these are Go test names.
        for suffix in ['ª', 'º', 'ʱ', 'ˠ', 'ⁱ', 'ⅰ', 'ⓐ', 'ᴬ'] {
            let name = format!("Test{suffix}");
            assert!(is_go_test_name(&name), "{name}");
            assert!(is_test_entity("pkg/example.go", &name), "{name}");
        }
        // Real Ll runes still disqualify the name, including ones with no
        // simple uppercase mapping.
        for suffix in ['a', 'ß', 'ĸ', 'ɐ', 'ω'] {
            let name = format!("Test{suffix}");
            assert!(!is_go_test_name(&name), "{name}");
        }
    }

    // ─── map_reference_to_entity ──────────────────────────────────────────────

    #[test]
    fn reference_inside_entity_resolves() {
        let mut by_file = BTreeMap::new();
        by_file.insert(
            "src/a.rs".to_string(),
            vec![ent(EntityKind::Function, "outer", 1, 20)],
        );
        let refs = vec![RefLoc {
            file: "src/a.rs".to_string(),
            line: 5,
        }];
        let got = map_reference_to_entity(&refs, &by_file);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].entity.name, "outer");
    }

    #[test]
    fn module_level_and_unknown_file_refs_are_dropped() {
        let mut by_file = BTreeMap::new();
        by_file.insert(
            "src/a.rs".to_string(),
            vec![ent(EntityKind::Function, "f", 10, 20)],
        );
        // line 2 is outside the entity; other.rs is unknown.
        let refs = vec![
            RefLoc {
                file: "src/a.rs".to_string(),
                line: 2,
            },
            RefLoc {
                file: "src/other.rs".to_string(),
                line: 15,
            },
        ];
        assert!(map_reference_to_entity(&refs, &by_file).is_empty());
    }

    #[test]
    fn nested_spans_pick_innermost() {
        let mut by_file = BTreeMap::new();
        by_file.insert(
            "src/a.rs".to_string(),
            // sorted by (start, end) as parse_entities yields; inner method nested.
            vec![
                ent(EntityKind::Impl, "impl Foo", 1, 30),
                ent(EntityKind::Method, "bar", 5, 10),
            ],
        );
        let refs = vec![RefLoc {
            file: "src/a.rs".to_string(),
            line: 7,
        }];
        let got = map_reference_to_entity(&refs, &by_file);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].entity.name, "bar");
    }

    #[test]
    fn nested_spans_sharing_a_start_line_pick_innermost() {
        // parse_entities sorts by (start, end), so a method opened on its
        // class's first line sorts before the class.
        let mut by_file = BTreeMap::new();
        by_file.insert(
            "app/w.js".to_string(),
            vec![
                ent(EntityKind::Method, "render", 1, 3),
                ent(EntityKind::Class, "Widget", 1, 9),
            ],
        );
        let refs = vec![RefLoc {
            file: "app/w.js".to_string(),
            line: 2,
        }];
        let got = map_reference_to_entity(&refs, &by_file);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].entity.name, "render");
    }

    // ─── is_test_entity ───────────────────────────────────────────────────────

    #[test]
    fn test_detection_by_path() {
        assert!(is_test_entity("crates/foo/tests/it.rs", "run"));
        assert!(is_test_entity("tests/e2e.rs", "run"));
        assert!(is_test_entity("pkg/foo_test.go", "Helper"));
        assert!(is_test_entity("app/login.test.ts", "helper"));
        assert!(is_test_entity("app/login.spec.tsx", "helper"));
        assert!(is_test_entity("suite/test_login.py", "helper"));
        assert!(is_test_entity("suite/login_test.py", "helper"));
        assert!(!is_test_entity("src/login.rs", "login"));
    }

    #[test]
    fn test_detection_by_name() {
        assert!(is_test_entity("src/a.rs", "test_login"));
        assert!(is_test_entity("src/a_test.go", "TestLogin"));
        assert!(is_test_entity("app/x.ts", "it"));
        assert!(is_test_entity("app/x.ts", "describe"));
        // Go convention needs an uppercase suffix: "Testable" is not a test.
        assert!(!is_test_entity("src/a.rs", "Testable"));
        assert!(!is_test_entity("src/a.rs", "Test"));
    }

    // ─── classify_coverage ────────────────────────────────────────────────────

    fn changed(id: &str, kind: EntityKind) -> ChangedEntity {
        ChangedEntity {
            id: id.to_string(),
            name: id.to_string(),
            kind,
            touch: Touch::Modified,
        }
    }
    fn caller(id: &str, file: &str, name: &str) -> CallerRef {
        CallerRef {
            id: id.to_string(),
            file: file.to_string(),
            name: name.to_string(),
            kind: EntityKind::Function,
        }
    }

    #[test]
    fn untested_when_no_test_caller() {
        let ch = vec![changed("c1", EntityKind::Function)];
        let mut map = BTreeMap::new();
        map.insert(
            "c1".to_string(),
            vec![caller("p1", "src/prod.rs", "use_it")],
        );
        let cov = classify_coverage(&ch, &map);
        assert_eq!(cov.untested, vec!["c1".to_string()]);
        assert!(cov.covered.is_empty());
    }

    #[test]
    fn covered_when_test_caller_present() {
        let ch = vec![changed("c1", EntityKind::Function)];
        let mut map = BTreeMap::new();
        map.insert(
            "c1".to_string(),
            vec![
                caller("p1", "src/prod.rs", "use_it"),
                caller("t1", "tests/it.rs", "test_use"),
            ],
        );
        let cov = classify_coverage(&ch, &map);
        assert_eq!(cov.covered, vec!["c1".to_string()]);
        assert!(cov.untested.is_empty());
    }

    #[test]
    fn non_callable_kinds_are_not_flagged_untested() {
        let ch = vec![changed("s1", EntityKind::Struct)];
        let cov = classify_coverage(&ch, &BTreeMap::new());
        assert!(cov.untested.is_empty());
        assert!(cov.covered.is_empty());
    }

    // ─── risk_score ─────────────────────────────────────────────────────────

    #[test]
    fn risk_bands_are_pinned() {
        // Nothing → low.
        assert_eq!(risk_score(1, 0, 0, 0, false), Risk::Low);
        // A little fan-out + one untested → medium.
        assert_eq!(risk_score(1, 3, 2, 1, false), Risk::Medium);
        // Wide fan-out + several untested → high.
        assert_eq!(risk_score(5, 12, 6, 3, true), Risk::High);
    }

    #[test]
    fn risk_is_monotonic_in_untested() {
        let base = risk_score(1, 0, 0, 0, false);
        let more = risk_score(1, 0, 0, 3, false);
        assert!(matches!(base, Risk::Low));
        assert!(matches!(more, Risk::Medium | Risk::High));
    }

    #[test]
    fn risk_is_deterministic() {
        assert_eq!(risk_score(3, 5, 2, 1, true), risk_score(3, 5, 2, 1, true));
    }

    // ─── compute_blast_radius + render ────────────────────────────────────────

    #[test]
    fn blast_radius_counts_distinct_callers_and_files() {
        let ch = vec![
            changed("c1", EntityKind::Function),
            changed("c2", EntityKind::Function),
        ];
        let mut map = BTreeMap::new();
        map.insert(
            "c1".to_string(),
            vec![
                caller("p1", "src/a.rs", "u1"),
                caller("p2", "src/b.rs", "u2"),
            ],
        );
        // c2 shares caller p1 (same file) and gets a test caller.
        map.insert(
            "c2".to_string(),
            vec![
                caller("p1", "src/a.rs", "u1"),
                caller("t1", "tests/it.rs", "test_x"),
            ],
        );
        let br = compute_blast_radius(&ch, &map);
        assert_eq!(br.changed, 2);
        assert_eq!(br.callers, 3); // p1, p2, t1 distinct
        assert_eq!(br.files, 3); // src/a.rs, src/b.rs, tests/it.rs
        assert_eq!(br.untested, 1); // c1 untested, c2 covered
        assert_eq!(
            br.render(),
            "2 changed · 3 callers/3 files · 1 untested · risk:medium"
        );
    }

    #[test]
    fn empty_blast_radius_is_low_risk() {
        let br = compute_blast_radius(&[], &BTreeMap::new());
        assert_eq!(br.changed, 0);
        assert_eq!(br.callers, 0);
        assert_eq!(br.risk, Risk::Low);
    }

    // ─── compute_blast_report (serializable detail) ───────────────────────────

    #[test]
    fn blast_report_carries_per_entity_detail_agreeing_with_summary() {
        let mut ch = vec![changed("c1", EntityKind::Function)];
        ch[0].touch = Touch::Removed;
        let mut map = BTreeMap::new();
        map.insert(
            "c1".to_string(),
            vec![
                caller("p1", "src/prod.rs", "use_it"),
                caller("t1", "tests/it.rs", "test_use"),
            ],
        );
        let report = compute_blast_report(&ch, &map);
        // Summary agrees with the standalone computation.
        assert_eq!(report.summary, compute_blast_radius(&ch, &map));
        assert_eq!(report.changed.len(), 1);
        let d = &report.changed[0];
        assert_eq!(d.name, "c1");
        assert_eq!(d.kind, "fn");
        assert_eq!(d.touch, "removed");
        assert!(d.tested, "a test caller marks it covered");
        assert_eq!(d.callers.len(), 2);
        // Serializes cleanly for the MCP result.
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["summary"]["risk"], "medium");
        assert_eq!(json["changed"][0]["touch"], "removed");
        assert_eq!(json["changed"][0]["callers"][0]["kind"], "fn");
    }

    #[test]
    fn blast_report_marks_untested_entity() {
        let ch = vec![changed("c1", EntityKind::Function)];
        let mut map = BTreeMap::new();
        map.insert(
            "c1".to_string(),
            vec![caller("p1", "src/prod.rs", "use_it")],
        );
        let report = compute_blast_report(&ch, &map);
        assert!(!report.changed[0].tested);
        assert_eq!(report.summary.untested, 1);
        // A modified entity's touch label round-trips.
        assert_eq!(report.changed[0].touch, "modified");
    }
}
