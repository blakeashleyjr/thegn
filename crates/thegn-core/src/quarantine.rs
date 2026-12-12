//! Pure gates for private-workspace export and explicit sync (THE-794 gate 3).
//!
//! Two decisions live here, both free of I/O so the trusted exporter and the
//! sync applier can share them and tests can drive hostile inputs directly:
//!
//! - `validate_export`: a candidate manifest reported by the sandbox is
//!   admitted to quarantine only if every entry is a bounded regular file or
//!   directory (or a contained relative symlink) with a safe path. Any
//!   rejection rejects the whole export, before a review is presented.
//! - `plan_sync`: the B/S/H three-way decision (baseline, sandbox, host).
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
    /// An entry name is not supported by the destination filesystem policy.
    UnsupportedName(String),
    /// A path has a non-directory ancestor in the candidate tree.
    InvalidParent(String),
    /// A symlink target is empty, malformed, or cannot be resolved safely.
    InvalidLinkTarget(String),
}

fn fold(path: &str) -> String {
    let mut folded = String::new();
    for c in path.nfkc() {
        match c {
            // Unicode default case folding expands these characters; lowercase alone does not.
            '\u{00df}' | '\u{1e9e}' => folded.push_str("ss"),
            '\u{03c2}' => folded.push('\u{03c3}'),
            _ => folded.extend(c.to_lowercase()),
        }
    }
    folded.nfkc().collect()
}

fn supported_component(component: &str) -> bool {
    if component.ends_with('.')
        || component.ends_with(' ')
        || component
            .chars()
            .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        return false;
    }
    let stem = component.split('.').next().unwrap_or_default();
    let upper = stem.to_ascii_uppercase();
    !matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !(upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.as_bytes()[3].is_ascii_digit()
            && upper.as_bytes()[3] != b'0')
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
        if !supported_component(p) {
            return Err(Rejection::UnsupportedName(path.into()));
        }
        // Folded so `.GIT` and Unicode lookalike-normalised forms match too.
        let f = fold(p);
        if f == ".git" || f.trim_end_matches(['.', ' ']) == ".git" {
            return Err(Rejection::GitComponent(path.into()));
        }
    }
    Ok(parts.iter().map(|s| (*s).to_string()).collect())
}

type CandidateTree = BTreeMap<String, (String, EntryKind)>;

fn path_key(parts: &[String]) -> String {
    parts.iter().map(|p| fold(p)).collect::<Vec<_>>().join("/")
}

fn resolve_link_target(
    link_path: &[String],
    target: &str,
    tree: &CandidateTree,
    max_path_bytes: usize,
    max_depth: usize,
    hops: usize,
) -> Result<Vec<String>, ()> {
    if target.is_empty()
        || target.len() > max_path_bytes
        || target.starts_with('/')
        || target.contains('\\')
        || target.as_bytes().get(1) == Some(&b':')
        || target.chars().any(char::is_control)
        || target
            .split('/')
            .any(|part| !supported_component(part) && part != ".." && part != ".")
        || hops > max_depth
    {
        return Err(());
    }
    let mut resolved = link_path[..link_path.len() - 1].to_vec();
    for part in target.split('/') {
        match part {
            "" => return Err(()),
            "." => {}
            ".." => {
                if resolved.pop().is_none() {
                    return Err(());
                }
            }
            name => {
                if !supported_component(name) {
                    return Err(());
                }
                resolved.push(name.to_string());
                let key = path_key(&resolved);
                if let Some((actual_path, EntryKind::Symlink(next_target))) = tree.get(&key) {
                    let actual_parts: Vec<String> =
                        actual_path.split('/').map(str::to_string).collect();
                    resolved = resolve_link_target(
                        &actual_parts,
                        next_target,
                        tree,
                        max_path_bytes,
                        max_depth,
                        hops + 1,
                    )?;
                }
                if resolved.len() > max_depth {
                    return Err(());
                }
            }
        }
    }
    Ok(resolved)
}

fn ratio_exceeded(total: u64, archive_bytes: u64, max_expansion: u64) -> bool {
    if archive_bytes == 0 {
        return total != 0;
    }
    let whole = total / archive_bytes;
    whole > max_expansion || (whole == max_expansion && total % archive_bytes != 0)
}

fn is_hex_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Admit or refuse a whole manifest. `archive_bytes` is the transported size
/// used for the expansion check. Returns `Ok(())` on success.
pub fn validate_export(
    entries: &[ExportEntry],
    archive_bytes: u64,
    l: &ExportLimits,
) -> Result<(), Rejection> {
    if entries.len() > l.max_entries {
        return Err(Rejection::TooManyEntries);
    }
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    let mut siblings: BTreeMap<(String, String), String> = BTreeMap::new();
    let mut tree: CandidateTree = BTreeMap::new();
    let mut total: u64 = 0;
    for e in entries {
        let parts = check_path(&e.path, l)?;
        let full_key = path_key(&parts);
        if let Some(prev) = seen.insert(full_key.clone(), e.path.clone()) {
            return Err(Rejection::Alias(prev, e.path.clone()));
        }
        let mut parent = Vec::new();
        for (index, part) in parts.iter().enumerate() {
            let component_key = fold(part);
            let parent_key = path_key(&parent);
            if let Some(previous) =
                siblings.insert((parent_key.clone(), component_key.clone()), part.clone())
            {
                if previous.as_str() != part.as_str() {
                    return Err(Rejection::Alias(previous, e.path.clone()));
                }
            }
            parent.push(part.clone());
            let key = path_key(&parent);
            let is_leaf = index + 1 == parts.len();
            let wanted = if is_leaf {
                e.kind.clone()
            } else {
                EntryKind::Dir
            };
            match tree.get(&key) {
                Some((_, existing)) if !matches!(existing, EntryKind::Dir) => {
                    return if matches!(existing, EntryKind::Symlink(_)) {
                        Err(Rejection::SymlinkedAncestor(e.path.clone()))
                    } else {
                        Err(Rejection::InvalidParent(e.path.clone()))
                    };
                }
                Some((_, EntryKind::Dir)) if is_leaf && !matches!(&wanted, EntryKind::Dir) => {
                    return Err(Rejection::InvalidParent(e.path.clone()));
                }
                _ => {
                    tree.entry(key)
                        .or_insert_with(|| (parent.join("/"), wanted));
                }
            }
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
                total = total.checked_add(e.size).ok_or(Rejection::TotalTooLarge)?;
            }
            EntryKind::Dir => {}
            EntryKind::Symlink(t) => {
                if t.is_empty() || t.len() > l.max_path_bytes || t.contains('\0') {
                    return Err(Rejection::InvalidLinkTarget(e.path.clone()));
                }
            }
            EntryKind::Device | EntryKind::Fifo | EntryKind::Socket => {
                return Err(Rejection::SpecialFile(e.path.clone()));
            }
        }
    }
    if total > l.max_total_bytes {
        return Err(Rejection::TotalTooLarge);
    }
    if ratio_exceeded(total, archive_bytes, l.max_expansion) {
        return Err(Rejection::Expansion);
    }
    // Resolve each link through the candidate tree, following other links with bounded hops.
    for e in entries {
        let parts: Vec<String> = e.path.split('/').map(str::to_string).collect();
        for depth in 1..parts.len() {
            let prefix = &parts[..depth];
            let key = path_key(prefix);
            if let Some((actual_path, EntryKind::Symlink(target))) = tree.get(&key) {
                let actual_parts: Vec<String> =
                    actual_path.split('/').map(str::to_string).collect();
                let resolved = resolve_link_target(
                    &actual_parts,
                    target,
                    &tree,
                    l.max_path_bytes,
                    l.max_depth,
                    0,
                )
                .map_err(|()| Rejection::EscapingLink(actual_path.clone()))?;
                let resolved_key = path_key(&resolved);
                if tree
                    .get(&resolved_key)
                    .is_some_and(|(_, kind)| !matches!(kind, EntryKind::Dir))
                {
                    return Err(Rejection::InvalidParent(e.path.clone()));
                }
                return Err(Rejection::SymlinkedAncestor(e.path.clone()));
            }
        }
    }
    for e in entries {
        if let EntryKind::Symlink(target) = &e.kind {
            let parts: Vec<String> = e.path.split('/').map(str::to_string).collect();
            resolve_link_target(&parts, target, &tree, l.max_path_bytes, l.max_depth, 0)
                .map_err(|()| Rejection::EscapingLink(e.path.clone()))?;
        }
    }
    Ok(())
}

/// Snapshot identity includes every property that can change host behavior.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotIdentity {
    /// The path does not exist.
    Absent,
    /// A regular file, including executable mode and the broker-owned blob hash.
    File { executable: bool, blob_hash: String },
    /// A symbolic link and its literal target bytes.
    Symlink { target: String },
    /// A directory.
    Directory,
}

/// Durable proof that a prior sync committed these postimages.
///
/// The fields are private so callers cannot use candidate state alone as retry proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncReceipt {
    applied: BTreeMap<String, SnapshotIdentity>,
}

/// Per-path outcome of the three-way decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathOutcome {
    /// Sandbox did not change the path.
    Unchanged,
    /// Host still equals baseline: safe to apply the sandbox version.
    Apply,
    /// A durable receipt proves the host already holds the sandbox version.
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
///
/// A host postimage counts as a retry only when `receipt` proves the prior
/// transaction committed that postimage. A fresh sync always requires `H == B`.
pub fn plan_sync(
    base: &BTreeMap<String, SnapshotIdentity>,
    sandbox: &BTreeMap<String, SnapshotIdentity>,
    host: &BTreeMap<String, SnapshotIdentity>,
    receipt: Option<&SyncReceipt>,
) -> SyncPlan {
    let all: BTreeSet<&String> = base
        .keys()
        .chain(sandbox.keys())
        .chain(host.keys())
        .collect();
    let mut paths = BTreeMap::new();
    for p in all {
        let absent = SnapshotIdentity::Absent;
        let (b, s, h) = (
            base.get(p).unwrap_or(&absent),
            sandbox.get(p).unwrap_or(&absent),
            host.get(p).unwrap_or(&absent),
        );
        let o = if s == b {
            PathOutcome::Unchanged
        } else if receipt
            .and_then(|r| r.applied.get(p))
            .is_some_and(|postimage| postimage == h && postimage == s)
        {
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
            other("here", EntryKind::Symlink(".".into())),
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
            "CON.txt",
            "dir/name?",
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
        assert!(matches!(
            check(&[
                other("a", EntryKind::Symlink("b".into())),
                other("b", EntryKind::Symlink("../../outside".into())),
            ]),
            Err(Rejection::EscapingLink(_))
        ));
        for target in ["", "a\0b", "a\nb"] {
            assert!(check(&[other("l", EntryKind::Symlink(target.into()))]).is_err());
        }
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
            check(&[file("Straße"), file("STRASSE")]),
            Err(Rejection::Alias(..))
        ));
        assert!(matches!(
            check(&[file("a"), file("a")]),
            Err(Rejection::Alias(..))
        ));
        assert!(matches!(
            check(&[file("Parent/one"), file("parent/two")]),
            Err(Rejection::Alias(..))
        ));
        assert!(matches!(
            check(&[
                other("Alias", EntryKind::Symlink("real".into())),
                file("real/child"),
                file("alias/child"),
            ]),
            Err(Rejection::Alias(..))
        ));
        assert!(matches!(
            check(&[file("parent"), file("parent/child")]),
            Err(Rejection::InvalidParent(_))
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
        assert_eq!(
            validate_export(&[file("a")], 9, &l),
            Err(Rejection::Expansion)
        );
        assert_eq!(validate_export(&[file("a")], 10, &l), Ok(()));
        assert_eq!(
            validate_export(&[file("a")], 0, &l),
            Err(Rejection::Expansion)
        );
    }

    fn file_id(hash: &str, executable: bool) -> SnapshotIdentity {
        SnapshotIdentity::File {
            executable,
            blob_hash: hash.into(),
        }
    }

    fn m(kv: &[(&str, SnapshotIdentity)]) -> BTreeMap<String, SnapshotIdentity> {
        kv.iter()
            .map(|(k, v)| ((*k).into(), (*v).clone()))
            .collect()
    }

    #[test]
    fn sync_applies_only_when_host_equals_baseline() {
        let b = m(&[("a", file_id("1", false)), ("b", file_id("1", false))]);
        let s = m(&[
            ("a", file_id("2", false)),
            ("b", file_id("1", false)),
            ("c", file_id("9", false)),
        ]);
        let p = plan_sync(&b, &s, &b, None);
        assert_eq!(p.to_apply(), vec!["a", "c"]);
        assert!(p.conflicts().is_empty());
    }

    #[test]
    fn sync_conflict_applies_nothing() {
        let b = m(&[("a", file_id("1", false)), ("b", file_id("1", false))]);
        let s = m(&[("a", file_id("2", false)), ("b", file_id("2", false))]);
        let h = m(&[("a", file_id("1", false)), ("b", file_id("3", false))]);
        let p = plan_sync(&b, &s, &h, None);
        assert_eq!(p.conflicts(), vec!["b"]);
        assert!(p.to_apply().is_empty());
    }

    #[test]
    fn sync_retry_requires_receipt_and_handles_delete_and_create_races() {
        let b = m(&[("a", file_id("1", false))]);
        let s = m(&[("a", file_id("2", false))]);
        let no_receipt = plan_sync(&b, &s, &s, None);
        assert_eq!(no_receipt.conflicts(), vec!["a"]);
        let receipt = SyncReceipt {
            applied: m(&[("a", file_id("2", false))]),
        };
        let p = plan_sync(&b, &s, &s, Some(&receipt));
        assert_eq!(p.paths["a"], PathOutcome::AlreadyApplied);
        assert!(p.to_apply().is_empty() && p.conflicts().is_empty());
        // Sandbox deletes, host edited: conflict. Both create differently: conflict.
        assert_eq!(
            plan_sync(&b, &m(&[]), &m(&[("a", file_id("5", false))]), None).conflicts(),
            vec!["a"]
        );
        assert_eq!(
            plan_sync(
                &m(&[]),
                &m(&[("n", file_id("1", false))]),
                &m(&[("n", file_id("2", false))]),
                None,
            )
            .conflicts(),
            vec!["n"]
        );
        assert_eq!(plan_sync(&b, &m(&[]), &b, None).to_apply(), vec!["a"]);
    }

    #[test]
    fn snapshot_identity_conflicts_on_mode_and_type_changes() {
        let base = m(&[("path", file_id("same", false))]);
        let sandbox = m(&[("path", file_id("same", true))]);
        assert_eq!(
            plan_sync(&base, &sandbox, &base, None).to_apply(),
            vec!["path"]
        );

        let host = m(&[(
            "path",
            SnapshotIdentity::Symlink {
                target: "elsewhere".into(),
            },
        )]);
        assert_eq!(
            plan_sync(&base, &sandbox, &host, None).conflicts(),
            vec!["path"]
        );
    }

    #[test]
    fn receipt_retry_is_all_or_nothing_when_another_path_diverged() {
        let base = m(&[("a", file_id("1", false)), ("b", file_id("1", false))]);
        let sandbox = m(&[("a", file_id("2", false)), ("b", file_id("2", false))]);
        let host = m(&[("a", file_id("2", false)), ("b", file_id("3", false))]);
        let receipt = SyncReceipt {
            applied: m(&[("a", file_id("2", false))]),
        };
        let plan = plan_sync(&base, &sandbox, &host, Some(&receipt));
        assert_eq!(plan.conflicts(), vec!["b"]);
        assert!(plan.to_apply().is_empty());
    }
}
