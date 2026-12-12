//! Pure gates for private-workspace export and explicit sync (THE-794 gate 3).
//!
//! Two decisions live here, both free of I/O so the trusted exporter and the
//! sync applier can share them and tests can drive hostile inputs directly:
//!
//! - [`validate_export`]: a candidate manifest reported by the sandbox is
//!   admitted to quarantine only if every entry is a bounded regular file or
//!   directory (or a contained relative symlink) with a safe path. Any
//!   rejection rejects the whole export, before a review is presented.
//! - [`plan_sync`]: the B/S/H three-way decision (baseline, sandbox, host).
//!   Every touched path needs `H == B`; any conflict applies nothing.
//!
//! The durable apply/journal/recovery half is not in this module.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use unicode_normalization::UnicodeNormalization;

/// Bounds on one export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportLimits {
    /// Largest single file, in bytes.
    pub max_file_bytes: u64,
    /// Sum of all file sizes, in bytes.
    pub max_total_bytes: u64,
    /// Entry count.
    pub max_entries: usize,
    /// Longest accepted path, in bytes.
    pub max_path_bytes: usize,
    /// Most components in a path.
    pub max_depth: usize,
    /// Largest `total_bytes / archive_bytes` ratio (zip-bomb guard).
    pub max_expansion: u64,
}

impl Default for ExportLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: 64 * 1024 * 1024,
            max_total_bytes: 512 * 1024 * 1024,
            max_entries: 20_000,
            max_path_bytes: 1024,
            max_depth: 64,
            max_expansion: 100,
        }
    }
}

/// What the sandbox claims an entry is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryKind {
    /// Regular file.
    File,
    /// Directory.
    Dir,
    /// Symbolic link with its raw target.
    Symlink(String),
    /// Block or character device.
    Device,
    /// Named pipe.
    Fifo,
    /// Unix socket.
    Socket,
}

/// One manifest entry as reported by the sandbox side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportEntry {
    /// Path relative to the workspace root, `/`-separated.
    pub path: String,
    /// Entry type.
    pub kind: EntryKind,
    /// Content size for files.
    pub size: u64,
    /// Hard-link count for files.
    pub nlink: u64,
    /// Lowercase hex sha256 for files.
    pub sha256: Option<String>,
}

/// Why an export (or one entry) is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejection {
    /// Absolute path, drive prefix or backslash.
    AbsolutePath(String),
    /// Empty, `.` or `..` component, or NUL/control character.
    BadComponent(String),
    /// A `.git` component (any case or Unicode form).
    GitComponent(String),
    /// Path or depth over the limit.
    PathTooLong(String),
    /// An ancestor of this path is a symlink entry.
    SymlinkedAncestor(String),
    /// Symlink target is absolute or leaves the workspace.
    EscapingLink(String),
    /// Device, FIFO or socket.
    SpecialFile(String),
    /// File with more than one hard link.
    Hardlink(String),
    /// File missing a valid sha256.
    BadHash(String),
    /// Two paths collide after Unicode normalisation and case folding.
    Alias(String, String),
    /// One file over `max_file_bytes`.
    FileTooLarge(String),
    /// Aggregate size over `max_total_bytes`.
    TotalTooLarge,
    /// Too many entries.
    TooManyEntries,
    /// Expansion ratio over `max_expansion`.
    Expansion,
}

fn fold(path: &str) -> String {
    path.nfc()
        .collect::<String>()
        .to_lowercase()
        .nfc()
        .collect()
}

fn check_path(path: &str, l: &ExportLimits) -> Result<Vec<String>, Rejection> {
    if path.starts_with('/') || path.contains('\\') || path.as_bytes().get(1) == Some(&b':') {
        return Err(Rejection::AbsolutePath(path.into()));
    }
    if path.len() > l.max_path_bytes {
        return Err(Rejection::PathTooLong(path.into()));
    }
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() > l.max_depth {
        return Err(Rejection::PathTooLong(path.into()));
    }
    for p in &parts {
        if p.is_empty() || *p == "." || *p == ".." || p.chars().any(char::is_control) {
            return Err(Rejection::BadComponent(path.into()));
        }
        // Folded so `.GIT` and Unicode lookalike-normalised forms match too.
        let f = fold(p);
        if f == ".git" || f.trim_end_matches(['.', ' ']) == ".git" {
            return Err(Rejection::GitComponent(path.into()));
        }
    }
    Ok(parts.iter().map(|s| (*s).to_string()).collect())
}

/// A relative link target stays inside the root when its `..` never exceeds
/// the depth of the directory holding the link.
fn link_contained(dir_depth: usize, target: &str) -> bool {
    if target.starts_with('/') || target.contains('\\') || target.as_bytes().get(1) == Some(&b':') {
        return false;
    }
    let mut depth = dir_depth as i64;
    for c in target.split('/') {
        match c {
            "" | "." => {}
            ".." => depth -= 1,
            _ => depth += 1,
        }
        if depth < 0 {
            return false;
        }
    }
    true
}

fn is_hex_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Admit or refuse a whole manifest. `archive_bytes` is the transported size
/// used for the expansion check. Returns the entries unchanged on success.
pub fn validate_export(
    entries: &[ExportEntry],
    archive_bytes: u64,
    l: &ExportLimits,
) -> Result<(), Rejection> {
    if entries.len() > l.max_entries {
        return Err(Rejection::TooManyEntries);
    }
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    let mut links: BTreeSet<&str> = BTreeSet::new();
    let mut total: u64 = 0;
    for e in entries {
        let parts = check_path(&e.path, l)?;
        if let Some(prev) = seen.insert(fold(&e.path), e.path.clone()) {
            return Err(Rejection::Alias(prev, e.path.clone()));
        }
        match &e.kind {
            EntryKind::File => {
                if e.nlink > 1 {
                    return Err(Rejection::Hardlink(e.path.clone()));
                }
                if !e.sha256.as_deref().is_some_and(is_hex_sha256) {
                    return Err(Rejection::BadHash(e.path.clone()));
                }
                if e.size > l.max_file_bytes {
                    return Err(Rejection::FileTooLarge(e.path.clone()));
                }
                total = total.saturating_add(e.size);
            }
            EntryKind::Dir => {}
            EntryKind::Symlink(t) => {
                if !link_contained(parts.len() - 1, t) {
                    return Err(Rejection::EscapingLink(e.path.clone()));
                }
                links.insert(&e.path);
            }
            EntryKind::Device | EntryKind::Fifo | EntryKind::Socket => {
                return Err(Rejection::SpecialFile(e.path.clone()));
            }
        }
    }
    if total > l.max_total_bytes {
        return Err(Rejection::TotalTooLarge);
    }
    if archive_bytes > 0 && total / archive_bytes > l.max_expansion {
        return Err(Rejection::Expansion);
    }
    // Ancestors that are links make every descendant an escape route.
    for e in entries {
        let mut prefix = String::new();
        let parts: Vec<&str> = e.path.split('/').collect();
        for p in &parts[..parts.len() - 1] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(p);
            if links.contains(prefix.as_str()) {
                return Err(Rejection::SymlinkedAncestor(e.path.clone()));
            }
        }
    }
    Ok(())
}

/// Content identity of a path: its hash, or `None` when absent.
pub type Version = Option<String>;

/// Per-path outcome of the three-way decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathOutcome {
    /// Sandbox did not change the path.
    Unchanged,
    /// Host still equals baseline: safe to apply the sandbox version.
    Apply,
    /// Host already holds the sandbox version (idempotent repeat).
    AlreadyApplied,
    /// Host diverged from baseline: keep both, apply nothing.
    Conflict,
}

/// The whole sync decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncPlan {
    /// Outcome per touched path.
    pub paths: BTreeMap<String, PathOutcome>,
}

impl SyncPlan {
    /// Paths that conflict.
    pub fn conflicts(&self) -> Vec<&str> {
        self.paths
            .iter()
            .filter(|(_, o)| **o == PathOutcome::Conflict)
            .map(|(p, _)| p.as_str())
            .collect()
    }

    /// Paths to write. Empty whenever any path conflicts: all or nothing.
    pub fn to_apply(&self) -> Vec<&str> {
        if !self.conflicts().is_empty() {
            return Vec::new();
        }
        self.paths
            .iter()
            .filter(|(_, o)| **o == PathOutcome::Apply)
            .map(|(p, _)| p.as_str())
            .collect()
    }
}

/// B/S/H decision over every path present in any of the three maps.
pub fn plan_sync(
    base: &BTreeMap<String, String>,
    sandbox: &BTreeMap<String, String>,
    host: &BTreeMap<String, String>,
) -> SyncPlan {
    let all: BTreeSet<&String> = base
        .keys()
        .chain(sandbox.keys())
        .chain(host.keys())
        .collect();
    let mut paths = BTreeMap::new();
    for p in all {
        let (b, s, h) = (base.get(p), sandbox.get(p), host.get(p));
        let o = if s == b {
            PathOutcome::Unchanged
        } else if h == s {
            PathOutcome::AlreadyApplied
        } else if h == b {
            PathOutcome::Apply
        } else {
            PathOutcome::Conflict
        };
        if o != PathOutcome::Unchanged {
            paths.insert(p.clone(), o);
        }
    }
    SyncPlan { paths }
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn file(p: &str) -> ExportEntry {
        ExportEntry {
            path: p.into(),
            kind: EntryKind::File,
            size: 10,
            nlink: 1,
            sha256: Some(H.into()),
        }
    }
    fn other(p: &str, kind: EntryKind) -> ExportEntry {
        ExportEntry { kind, ..file(p) }
    }
    fn check(es: &[ExportEntry]) -> Result<(), Rejection> {
        validate_export(es, 10, &ExportLimits::default())
    }

    #[test]
    fn accepts_plain_tree() {
        let es = [
            other("src", EntryKind::Dir),
            file("src/a.rs"),
            other("l", EntryKind::Symlink("src/a.rs".into())),
        ];
        assert_eq!(check(&es), Ok(()));
    }

    #[test]
    fn rejects_hostile_paths() {
        for p in [
            "/etc/passwd",
            "../x",
            "a/../b",
            "a//b",
            ".git/config",
            "a/.GIT/hooks",
            "a/.git ",
            "C:/x",
            "a\\b",
            "a/\u{1}b",
            "./a",
        ] {
            assert!(check(&[file(p)]).is_err(), "{p:?} accepted");
        }
    }

    #[test]
    fn rejects_links_and_special_files() {
        assert!(matches!(
            check(&[other("l", EntryKind::Symlink("/etc".into()))]),
            Err(Rejection::EscapingLink(_))
        ));
        assert!(matches!(
            check(&[other("d/l", EntryKind::Symlink("../../x".into()))]),
            Err(Rejection::EscapingLink(_))
        ));
        assert!(check(&[other("d", EntryKind::Symlink("..".into())), file("d/x")]).is_err());
        assert!(matches!(
            check(&[other("l", EntryKind::Symlink("a".into())), file("l/x")]),
            Err(Rejection::SymlinkedAncestor(_))
        ));
        for k in [EntryKind::Device, EntryKind::Fifo, EntryKind::Socket] {
            assert!(matches!(
                check(&[other("s", k)]),
                Err(Rejection::SpecialFile(_))
            ));
        }
        let mut h = file("h");
        h.nlink = 2;
        assert!(matches!(check(&[h]), Err(Rejection::Hardlink(_))));
    }

    #[test]
    fn rejects_case_and_unicode_aliases() {
        assert!(matches!(
            check(&[file("README"), file("readme")]),
            Err(Rejection::Alias(..))
        ));
        assert!(matches!(
            check(&[file("caf\u{e9}"), file("cafe\u{301}")]),
            Err(Rejection::Alias(..))
        ));
        assert!(matches!(
            check(&[file("a"), file("a")]),
            Err(Rejection::Alias(..))
        ));
    }

    #[test]
    fn rejects_bad_hash_and_limits() {
        let mut f = file("a");
        f.sha256 = Some("XYZ".into());
        assert!(matches!(check(&[f]), Err(Rejection::BadHash(_))));
        let l = ExportLimits {
            max_file_bytes: 5,
            ..Default::default()
        };
        assert!(matches!(
            validate_export(&[file("a")], 10, &l),
            Err(Rejection::FileTooLarge(_))
        ));
        let l = ExportLimits {
            max_total_bytes: 15,
            ..Default::default()
        };
        assert_eq!(
            validate_export(&[file("a"), file("b")], 10, &l),
            Err(Rejection::TotalTooLarge)
        );
        let l = ExportLimits {
            max_entries: 1,
            ..Default::default()
        };
        assert_eq!(
            validate_export(&[file("a"), file("b")], 10, &l),
            Err(Rejection::TooManyEntries)
        );
        let l = ExportLimits {
            max_expansion: 1,
            ..Default::default()
        };
        assert_eq!(
            validate_export(&[file("a"), file("b")], 5, &l),
            Err(Rejection::Expansion)
        );
    }

    fn m(kv: &[(&str, &str)]) -> BTreeMap<String, String> {
        kv.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect()
    }

    #[test]
    fn sync_applies_only_when_host_equals_baseline() {
        let b = m(&[("a", "1"), ("b", "1")]);
        let s = m(&[("a", "2"), ("b", "1"), ("c", "9")]);
        let p = plan_sync(&b, &s, &b);
        assert_eq!(p.to_apply(), vec!["a", "c"]);
        assert!(p.conflicts().is_empty());
    }

    #[test]
    fn sync_conflict_applies_nothing() {
        let b = m(&[("a", "1"), ("b", "1")]);
        let s = m(&[("a", "2"), ("b", "2")]);
        let h = m(&[("a", "1"), ("b", "3")]);
        let p = plan_sync(&b, &s, &h);
        assert_eq!(p.conflicts(), vec!["b"]);
        assert!(p.to_apply().is_empty());
    }

    #[test]
    fn sync_is_idempotent_and_handles_delete_and_create_races() {
        let b = m(&[("a", "1")]);
        let s = m(&[("a", "2")]);
        let p = plan_sync(&b, &s, &s);
        assert_eq!(p.paths["a"], PathOutcome::AlreadyApplied);
        assert!(p.to_apply().is_empty() && p.conflicts().is_empty());
        // Sandbox deletes, host edited: conflict. Both create differently: conflict.
        assert_eq!(
            plan_sync(&b, &m(&[]), &m(&[("a", "5")])).conflicts(),
            vec!["a"]
        );
        assert_eq!(
            plan_sync(&m(&[]), &m(&[("n", "1")]), &m(&[("n", "2")])).conflicts(),
            vec!["n"]
        );
        assert_eq!(plan_sync(&b, &m(&[]), &b).to_apply(), vec!["a"]);
    }
}
