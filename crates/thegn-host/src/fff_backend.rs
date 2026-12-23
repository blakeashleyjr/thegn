//! Host-side file search and in-process content grep. Synchronous operations
//! are intended to run from `spawn_blocking`; nothing touches the event loop.
//!
//! Design notes tying into thegn's invariants:
//!
//! * **Watcher-less (0%-idle).** `rebuild` performs a synchronous walk and
//!   retains only paths; no filesystem watcher or worker thread survives.
//! * **Frecency is a cache.** SQLite tracking is best-effort. Store failures
//!   only remove ranking boosts.
//! * **Substrate boundary.** Search remains in the host. The substrate-free
//!   core uses `neo_frizbee` directly for in-memory list fuzzing.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use thegn_core::store::WorkspaceStore;

const MAX_ROOTS: usize = 64;
const MAX_PATHS_PER_ROOT: usize = 50_000;

/// One cached relative path: the exact OS path (what gets opened) and its lossy,
/// forward-slashed text (what gets shown and fuzzy-matched). A non-UTF-8 name
/// keeps its real bytes in `rel` while `display` carries U+FFFD.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CachedPath {
    rel: PathBuf,
    display: String,
}

impl CachedPath {
    fn new(rel: PathBuf) -> Self {
        let display = rel.to_string_lossy().replace('\\', "/");
        Self { rel, display }
    }
}

type PathList = Arc<Vec<CachedPath>>;

/// Per-root cache bounded at `MAX_ROOTS` that evicts the least recently used
/// root: every hit and insert stamps the entry from a monotonic counter.
struct RootCache {
    entries: HashMap<PathBuf, (u64, PathList)>,
    clock: u64,
}

impl RootCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            clock: 0,
        }
    }

    fn tick(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    /// The cached list for `root`, marking it most recently used.
    fn get(&mut self, root: &Path) -> Option<PathList> {
        let stamp = self.tick();
        let (used, value) = self.entries.get_mut(root)?;
        *used = stamp;
        Some(value.clone())
    }

    /// Cache `value` for `root`, evicting the least recently used root when a
    /// new root would exceed `MAX_ROOTS`.
    fn insert(&mut self, root: &Path, value: PathList) {
        if !self.entries.contains_key(root)
            && self.entries.len() >= MAX_ROOTS
            && let Some(lru) = self
                .entries
                .iter()
                .min_by_key(|(_, (used, _))| *used)
                .map(|(key, _)| key.clone())
        {
            self.entries.remove(&lru);
        }
        let stamp = self.tick();
        self.entries.insert(root.to_path_buf(), (stamp, value));
    }
}

// ── Global state: per-root path caches ───────────────────────────────────────

fn registry() -> &'static Mutex<RootCache> {
    static REGISTRY: OnceLock<Mutex<RootCache>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(RootCache::new()))
}

/// Per-root cache of git-ignored relative paths (pass two of [`file_search`]).
/// Ignored files are gathered separately (once per `rebuild`) and fuzzy-ranked
/// in memory per keystroke.
fn ignored_registry() -> &'static Mutex<RootCache> {
    static IGNORED: OnceLock<Mutex<RootCache>> = OnceLock::new();
    IGNORED.get_or_init(|| Mutex::new(RootCache::new()))
}

/// Cap on cached ignored paths per root — a heavy `node_modules`/`target` tree
/// can hold hundreds of thousands; bound memory and per-keystroke fuzzing cost.
const MAX_IGNORED: usize = 50_000;

/// List the paths git ignores under `root` (relative), bounded at
/// `MAX_IGNORED`. Empty off a git repo or on any error. Blocking.
fn compute_ignored(root: &Path) -> Vec<CachedPath> {
    // `--others --ignored --exclude-standard` = files present but git-ignored;
    // `-z` = NUL-separated so paths with odd bytes survive. This is the precise
    // complement of the non-ignored set.
    #[expect(clippy::disallowed_methods)] // blocking git; called from spawn_blocking
    let out = thegn_core::util::git_cmd(root)
        .args([
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "-z",
        ])
        .output();
    let Ok(out) = out else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    out.stdout
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        // Keep the raw bytes as the path; a name the OS cannot represent is
        // skipped rather than replaced by a lossy one that does not exist.
        .filter_map(|s| crate::platform::path_from_git_bytes(s).ok())
        .take(MAX_IGNORED)
        .map(CachedPath::new)
        .collect()
}

/// Cached ignored-path list for `root`, computing (and caching) it on first use.
/// Blocking on first use per root.
fn ignored_for(root: &Path) -> PathList {
    if let Ok(mut reg) = ignored_registry().lock()
        && let Some(v) = reg.get(root)
    {
        return v;
    }
    let v = Arc::new(compute_ignored(root));
    if let Ok(mut reg) = ignored_registry().lock() {
        reg.insert(root, v.clone());
    }
    v
}

fn walk_paths(root: &Path) -> Vec<CachedPath> {
    let mut builder = ignore::WalkBuilder::new(root);
    builder
        .hidden(false)
        .follow_links(false)
        .require_git(false)
        .sort_by_file_name(|left, right| left.cmp(right))
        .filter_entry(|entry| entry.file_name() != std::ffi::OsStr::new(".git"));
    builder
        .build()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
        .filter_map(|entry| {
            entry
                .path()
                .strip_prefix(root)
                .ok()
                .map(|path| CachedPath::new(path.to_path_buf()))
        })
        .take(MAX_PATHS_PER_ROOT)
        .collect()
}

/// Force a fresh synchronous, watcher-free scan of `root`. Blocking.
pub fn rebuild(root: &Path) {
    refresh(root);
}

/// Re-walk `root` and re-list its git-ignored paths, caching both and
/// returning the walked list. Blocking.
fn refresh(root: &Path) -> PathList {
    let handle = Arc::new(walk_paths(root));
    if let Ok(mut reg) = registry().lock() {
        reg.insert(root, handle.clone());
    }
    // Refresh the git-ignored set (pass two of `file_search`) on the same beat.
    let ignored = Arc::new(compute_ignored(root));
    if let Ok(mut reg) = ignored_registry().lock() {
        reg.insert(root, ignored);
    }
    handle
}

/// Get the cached paths for `root`, building (and caching) them if absent.
/// Blocking on first use per root.
fn paths_for(root: &Path) -> PathList {
    if let Ok(mut reg) = registry().lock()
        && let Some(handle) = reg.get(root)
    {
        return handle;
    }
    refresh(root)
}

// ── Searches (all blocking; call from spawn_blocking) ─────────────────────────

/// A fuzzy path match: the relative path as display text (lossy for a
/// non-UTF-8 name), the exact relative path to open, and a display-order score
/// (higher first).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathHit {
    pub path: String,
    pub rel_path: PathBuf,
    pub score: u32,
}

/// Fuzzy file-path search over `root`: non-ignored files rank before ignored
/// files, with best-effort SQLite frecency and query completion boosts.
pub fn file_search(root: &Path, query: &str, limit: usize) -> Vec<PathHit> {
    if limit == 0 {
        return Vec::new();
    }
    let (frecency, combo) = ranking_boosts(root, query);
    let pass1 = file_search_paths(root, query, false, limit, &frecency, &combo);
    // Empty query shows the tracked list only — ignored files would flood it.
    let pass2 = if query.is_empty() {
        Vec::new()
    } else {
        file_search_paths(root, query, true, MAX_IGNORED, &frecency, &combo)
    };
    merge_two_pass(pass1, pass2, limit)
}

/// Concatenate the tracked pass ahead of the ignored pass: dedup ignored entries
/// already present in the tracked pass (tracked wins), cap at `limit`, then
/// re-stamp strictly-decreasing scores so every tracked hit outranks every
/// ignored hit — including at an equal fuzzy score — under any stable re-sort.
/// Pure over its inputs (unit-tested); each pass arrives already best-first.
pub fn merge_two_pass(pass1: Vec<PathHit>, pass2: Vec<PathHit>, limit: usize) -> Vec<PathHit> {
    let seen: HashSet<&Path> = pass1.iter().map(|h| h.rel_path.as_path()).collect();
    let mut out = pass1.clone();
    for h in pass2 {
        if !seen.contains(h.rel_path.as_path()) {
            out.push(h);
        }
    }
    out.truncate(limit);
    let n = out.len();
    for (i, h) in out.iter_mut().enumerate() {
        h.score = (n - i) as u32;
    }
    out
}

/// Fuzzy-rank cached paths, optionally restricting to git-ignored paths.
fn file_search_paths(
    root: &Path,
    query: &str,
    only_ignored: bool,
    limit: usize,
    frecency: &HashMap<PathBuf, u32>,
    combo: &HashMap<String, u32>,
) -> Vec<PathHit> {
    let paths = paths_for(root);
    let ignored_paths = ignored_for(root);
    // Membership by exact OS path: two distinct non-UTF-8 names can share one
    // lossy display string.
    let ignored: HashSet<&Path> = ignored_paths.iter().map(|p| p.rel.as_path()).collect();
    let source = if only_ignored {
        ignored_paths.as_ref()
    } else {
        paths.as_ref()
    };
    let refs: Vec<&str> = source.iter().map(|p| p.display.as_str()).collect();
    let mut hits: Vec<PathHit> = fuzzy_rank(query, &refs)
        .into_iter()
        .filter(|(index, _)| only_ignored || !ignored.contains(source[*index].rel.as_path()))
        .map(|(index, score)| {
            let entry = &source[index];
            let abs = root.join(&entry.rel);
            let boost = frecency
                .get(&abs)
                .copied()
                .unwrap_or(0)
                .saturating_add(combo.get(&path_identity(&entry.rel)).copied().unwrap_or(0));
            PathHit {
                path: entry.display.clone(),
                rel_path: entry.rel.clone(),
                score: u32::from(score).saturating_add(boost),
            }
        })
        .collect();
    hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.path.cmp(&b.path)));
    hits.truncate(limit);
    hits
}

fn ranking_boosts(root: &Path, query: &str) -> (HashMap<PathBuf, u32>, HashMap<String, u32>) {
    let Ok(db) = thegn_core::db::Db::open() else {
        return (HashMap::new(), HashMap::new());
    };
    let Ok(usage) = db.palette_usage() else {
        return (HashMap::new(), HashMap::new());
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let root_key = root.to_string_lossy();
    let path_prefix = format!("file-search:path:{root_key}:");
    let query_prefix = format!("file-search:query:{root_key}:{query}:");
    let mut frecency = HashMap::new();
    let mut combo = HashMap::new();
    for (key, count, last_used) in usage {
        let score = thegn_core::frecency::score(count, last_used, now);
        if let Some(path) = key.strip_prefix(&path_prefix) {
            if let Some(path) = path_from_identity(path) {
                frecency.insert(root.join(path), (score * 20.0).min(20_000.0) as u32);
            }
        } else if let Some(path) = key.strip_prefix(&query_prefix) {
            combo.insert(path.to_string(), (score * 1000.0).min(100_000.0) as u32);
        }
    }
    (frecency, combo)
}

/// A content (grep) match, in thegn's shape.
#[derive(Clone)]
pub struct ContentHit {
    pub path: String,
    pub rel_path: PathBuf,
    pub line_no: u64,
    pub line_text: String,
}

/// Literal-substring content search over `root` (smart-case).
///
/// `include_hidden` is `[palette] content_search_hidden`: dotfiles are walked
/// only when it is set (gitignored paths and `.git` are always skipped).
/// `is_cancelled` is polled before each file so a superseded keystroke's grep
/// stops early instead of walking the whole tree on the blocking pool; a
/// cancelled search returns what it had collected so far.
#[cfg_attr(not(test), allow(dead_code))]
pub fn content_search(
    root: &Path,
    query: &str,
    limit: usize,
    include_hidden: bool,
    is_cancelled: &dyn Fn() -> bool,
) -> Vec<ContentHit> {
    content_search_with_batches(root, query, limit, include_hidden, is_cancelled, |_| {})
}

/// Content search with each full result batch published before the walk ends.
pub fn content_search_with_batches(
    root: &Path,
    query: &str,
    limit: usize,
    include_hidden: bool,
    is_cancelled: &dyn Fn() -> bool,
    on_batch: impl FnMut(Vec<ContentHit>),
) -> Vec<ContentHit> {
    let Some(matcher) = plain_text_matcher(query) else {
        return Vec::new();
    };
    let walk = GrepWalk {
        include_hidden,
        is_cancelled,
        accept: None,
    };
    grep_collect(
        root,
        &matcher,
        limit,
        &walk,
        20,
        on_batch,
        |entry, line_no, line_text| ContentHit {
            path: entry.display.clone(),
            rel_path: entry.rel.clone(),
            line_no,
            line_text,
        },
    )
}

/// Walk options for `grep_collect`.
struct GrepWalk<'a> {
    /// Walk dotfiles and dot-directories (`.git` is skipped regardless).
    include_hidden: bool,
    /// Polled before each file; `true` stops the walk.
    is_cancelled: &'a dyn Fn() -> bool,
    /// When set, only files whose relative path it accepts are read, so the
    /// match limit counts only lines from accepted files.
    accept: Option<&'a dyn Fn(&str) -> bool>,
}

/// The walk every non-palette grep uses: dotfiles included, never cancelled.
const FULL_WALK: GrepWalk<'static> = GrepWalk {
    include_hidden: true,
    is_cancelled: &|| false,
    accept: None,
};

/// Matches the 2 MiB text-preview cap in `preview_pane.rs`.
const GREP_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

fn plain_text_matcher(query: &str) -> Option<regex::Regex> {
    if query.is_empty() {
        return None;
    }
    regex::RegexBuilder::new(&regex::escape(query))
        .case_insensitive(!query.chars().any(char::is_uppercase))
        .build()
        .ok()
}

fn regex_matcher(pattern: &str) -> Option<regex::Regex> {
    regex::Regex::new(pattern).ok()
}

/// Walk `root` in sorted, gitignore-aware order and map each matching line.
fn grep_collect<T>(
    root: &Path,
    matcher: &regex::Regex,
    limit: usize,
    walk: &GrepWalk<'_>,
    batch_size: usize,
    mut on_batch: impl FnMut(Vec<T>),
    mut f: impl FnMut(&CachedPath, u64, String) -> T,
) -> Vec<T>
where
    T: Clone,
{
    if limit == 0 {
        return Vec::new();
    }

    let mut builder = ignore::WalkBuilder::new(root);
    let include_hidden = walk.include_hidden;
    builder
        .hidden(!include_hidden)
        .follow_links(false)
        .git_ignore(true)
        .git_exclude(true)
        .git_global(false)
        .ignore(true)
        .parents(false)
        .require_git(false)
        .sort_by_file_name(|left, right| left.cmp(right))
        .filter_entry(move |entry| {
            let name = entry.file_name();
            name != std::ffi::OsStr::new(".git")
                && (include_hidden || !name.to_string_lossy().starts_with('.'))
        });

    let mut hits = Vec::new();
    for entry in builder.build() {
        if (walk.is_cancelled)() {
            return hits;
        }
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let path = entry.path();
        let Ok(relative_path) = path.strip_prefix(root) else {
            continue;
        };
        if let Some(accept) = walk.accept
            && !accept(&relative_path.to_string_lossy())
        {
            continue;
        }
        let Ok(file) = crate::platform::open_read_nonblocking_nofollow(path) else {
            continue;
        };
        let Ok(bytes) = crate::rasterize::read_open_regular_capped(file, GREP_MAX_FILE_BYTES)
        else {
            continue;
        };
        if bytes.contains(&0) {
            continue;
        }

        let mut relative = None;
        if !bytes.is_empty() {
            let body = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
            for (index, raw_line) in body.split(|byte| *byte == b'\n').enumerate() {
                let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
                let text = String::from_utf8_lossy(line);
                if matcher.is_match(&text) {
                    let relative = relative
                        .get_or_insert_with(|| CachedPath::new(relative_path.to_path_buf()));
                    hits.push(f(relative, index as u64 + 1, text.into_owned()));
                    if batch_size > 0 && hits.len() % batch_size == 0 {
                        on_batch(hits[hits.len() - batch_size..].to_vec());
                    }
                    if hits.len() >= limit {
                        return hits;
                    }
                }
            }
        }
    }
    hits
}

/// Regex grep over `root`, mapping each match to `(relative_path, line, line_text)`.
/// Used by the symbol sweep (the caller supplies the symbol regex).
pub fn regex_grep(root: &Path, pattern: &str, limit: usize) -> Vec<(String, u64, String)> {
    let Some(matcher) = regex_matcher(pattern) else {
        return Vec::new();
    };
    grep_collect(
        root,
        &matcher,
        limit,
        &FULL_WALK,
        0,
        |_| {},
        |entry, line, text| (entry.display.clone(), line, text),
    )
}

/// Best-effort locate: return the first `(relative_path, 1-based line)` matching
/// any of `patterns` (regex). Replaces the old `rg`/`grep` subprocess.
pub fn locate(root: &Path, patterns: impl IntoIterator<Item = String>) -> Option<(String, usize)> {
    for pat in patterns {
        let hits = regex_grep(root, &pat, 1);
        if let Some((path, line, _)) = hits.into_iter().next() {
            return Some((path, line as usize));
        }
    }
    None
}

/// Source scan for test discovery: regex-grep `patterns` over `root`, keep only
/// files whose name matches one of `globs`, and emit rg-style `path:line:text`
/// lines (the format `task::parse_scan_output` consumes). Local worktrees only
/// — replaces the `rg`/`grep` discovery subprocess. Blocking.
pub fn scan(root: &Path, globs: &[&str], patterns: &[&str], limit: usize) -> String {
    // Filter by file name before grepping (like `rg -g`), so lines in files
    // the globs reject never consume the match limit.
    let accept = |rel: &str| globs.is_empty() || globs.iter().any(|g| glob_match(g, rel));
    let walk = GrepWalk {
        include_hidden: true,
        is_cancelled: &|| false,
        accept: Some(&accept),
    };
    let mut out = String::new();
    let mut count = 0usize;
    for pat in patterns {
        let Some(matcher) = regex_matcher(pat) else {
            continue;
        };
        let hits = grep_collect(
            root,
            &matcher,
            limit.saturating_sub(count),
            &walk,
            0,
            |_| {},
            |entry, line, text| (entry.display.clone(), line, text),
        );
        for (rel, line_no, line) in hits {
            out.push_str(&rel);
            out.push(':');
            out.push_str(&line_no.to_string());
            out.push(':');
            out.push_str(&line);
            out.push('\n');
            count += 1;
            if count >= limit {
                return out;
            }
        }
    }
    out
}

/// Match a path's file name against a simple glob (`*` wildcard only — the test
/// discovery rulesets are all `*<suffix>` shapes). Anchors the non-`*` prefix
/// and suffix, requiring interior segments in order.
fn glob_match(glob: &str, path: &str) -> bool {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let segs: Vec<&str> = glob.split('*').collect();
    if segs.len() == 1 {
        return glob == name;
    }
    let Some(rest) = name.strip_prefix(segs[0]) else {
        return false;
    };
    let last = segs[segs.len() - 1];
    let Some(mut mid) = rest.strip_suffix(last) else {
        return false;
    };
    for seg in &segs[1..segs.len() - 1] {
        if seg.is_empty() {
            continue;
        }
        match mid.find(seg) {
            Some(i) => mid = &mid[i + seg.len()..],
            None => return false,
        }
    }
    true
}

// ── Frecency recording ────────────────────────────────────────────────────────

/// Record that `rel_path` (relative to `root`) was opened for `query`.
/// Best-effort; never fails the open.
pub fn record_open(root: &Path, query: &str, rel_path: &Path) {
    let Ok(db) = thegn_core::db::Db::open() else {
        return;
    };
    let root_key = root.to_string_lossy();
    let identity = path_identity(rel_path);
    let path_key = format!("file-search:path:{root_key}:{identity}");
    let query_key = format!("file-search:query:{root_key}:{query}:{identity}");
    let _ = db.bump_palette_usage(&path_key);
    let _ = db.bump_palette_usage(&query_key);
}

/// Preserve distinct OS paths in frecency keys. New UTF-8 keys are tagged so
/// they cannot collide with the non-UTF-8 byte encoding.
fn path_identity(path: &Path) -> String {
    if let Some(path) = path.to_str() {
        return format!("@utf8:{path}");
    }
    #[cfg(unix)]
    {
        use std::fmt::Write as _;
        use std::os::unix::ffi::OsStrExt;
        let mut encoded = String::from("@raw:");
        for byte in path.as_os_str().as_bytes() {
            write!(encoded, "{byte:02x}").expect("writing to String cannot fail");
        }
        encoded
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().into_owned()
    }
}

fn path_from_identity(identity: &str) -> Option<PathBuf> {
    if let Some(path) = identity.strip_prefix("@utf8:") {
        return Some(PathBuf::from(path));
    }
    if let Some(hex) = identity.strip_prefix("@raw:") {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let encoded = hex.as_bytes();
            if encoded.len() % 2 != 0 {
                return None;
            }
            let bytes = encoded
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| {
                    let pair = std::str::from_utf8(pair).ok()?;
                    u8::from_str_radix(pair, 16).ok()
                })
                .collect::<Option<Vec<_>>>()?;
            return Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)));
        }
        #[cfg(not(unix))]
        {
            let _ = hex;
            return None;
        }
    }
    Some(PathBuf::from(identity))
}

// ── In-memory list fuzzing (nucleo replacement, via neo_frizbee) ──────────────

/// Rank `haystacks` against `needle`, returning `(original_index, score)` pairs
/// best-first. Non-matching entries are dropped. Empty `needle` returns every
/// index in input order with score 0 (so callers can show the full list).
pub fn fuzzy_rank(needle: &str, haystacks: &[&str]) -> Vec<(usize, u16)> {
    if needle.is_empty() {
        return (0..haystacks.len()).map(|i| (i, 0)).collect();
    }
    let mut matcher = neo_frizbee::Matcher::new(needle, &neo_frizbee::Config::default());
    let mut matches = matcher.match_list(haystacks);
    // `Match: Ord` is (score desc, index asc) — best-first.
    matches.sort_unstable();
    matches
        .into_iter()
        .map(|m| (m.index as usize, m.score))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_walk_includes_dotfiles_and_skips_git_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::write(root.join(".hidden"), "hidden").unwrap();
        std::fs::write(root.join(".git/config"), "metadata").unwrap();

        let walked = walk_paths(root);
        assert_eq!(
            walked
                .iter()
                .map(|p| p.display.as_str())
                .collect::<Vec<_>>(),
            vec![".hidden"]
        );
    }

    /// THE-3460: a non-UTF-8 file name stays its real OS path in the path
    /// cache (lossy `caf\u{FFFD}.txt` only for display and matching), so the
    /// file search hit's `rel_path` names a file that exists.
    #[test]
    #[expect(clippy::disallowed_methods, reason = "test fixture command")]
    fn non_utf8_file_names_keep_their_exact_path_in_the_path_cache() {
        let Some(name) = crate::platform::test_non_utf8_file_name() else {
            return; // the OS cannot represent a non-UTF-8 file name
        };
        // `file_search` opens the frecency database; keep it off real state.
        let _state = crate::testenv::IsolatedState::new();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        assert!(
            thegn_core::util::git_cmd(root)
                .args(["init", "--quiet"])
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(root.join(".gitignore"), b"caf\xe9.txt\n").unwrap();
        if let Err(error) = std::fs::write(root.join(&name), "needle\n") {
            if matches!(
                error.kind(),
                std::io::ErrorKind::InvalidInput | std::io::ErrorKind::Unsupported
            ) {
                return; // this filesystem rejects invalid UTF-8 names
            }
            panic!("writing non-UTF-8 fixture failed: {error}");
        }
        let colliding = PathBuf::from("caf\u{FFFD}.txt");
        std::fs::write(root.join(&colliding), "needle\n").unwrap();

        let walked = walk_paths(root);
        assert!(walked.iter().any(|path| path.rel == colliding));
        assert!(
            walked
                .iter()
                .any(|path| path.rel == std::path::Path::new(&name))
        );

        rebuild(root);
        let hits = file_search(root, "caf", 10);
        assert_eq!(
            hits.len(),
            2,
            "ignored and colliding paths both searchable: {hits:?}"
        );
        assert!(hits.iter().all(|hit| hit.path == "caf\u{FFFD}.txt"));
        assert!(hits.iter().all(|hit| root.join(&hit.rel_path).is_file()));
        assert!(
            hits.iter()
                .any(|hit| hit.rel_path == std::path::Path::new(&name))
        );
        assert!(hits.iter().any(|hit| hit.rel_path == colliding));
        assert_eq!(
            hits.last().map(|hit| &hit.rel_path),
            Some(&PathBuf::from(&name))
        );

        // Files search above proves the ignored pass retained the exact name.
        // Remove the ignore rule so the content walker can return both labels.
        std::fs::write(root.join(".gitignore"), b"").unwrap();
        let grep = content_search(root, "needle", 10, false, &|| false);
        assert_eq!(grep.len(), 2);
        assert!(grep.iter().all(|hit| hit.path == "caf\u{FFFD}.txt"));
        assert!(
            grep.iter()
                .any(|hit| hit.rel_path == std::path::Path::new(&name))
        );

        let exact_identity = path_identity(&PathBuf::from(&name));
        assert_ne!(exact_identity, path_identity(&colliding));
        assert_eq!(
            path_from_identity(&exact_identity),
            Some(PathBuf::from(&name))
        );
    }

    /// THE-3460: a full root cache evicts the least recently used root, so a
    /// root that is still being searched survives the insert of a new one.
    #[test]
    fn root_cache_evicts_the_least_recently_used_root() {
        let mut cache = RootCache::new();
        let root = |i: usize| PathBuf::from(format!("/build-host-1/root-{i}"));
        for i in 0..MAX_ROOTS {
            cache.insert(&root(i), Arc::new(Vec::new()));
        }
        let arbitrary_first = cache.entries.keys().next().unwrap().clone();
        let victim = if arbitrary_first == root(7) {
            root(8)
        } else {
            root(7)
        };
        // Touch every root except the expected victim, newest-first, so a
        // HashMap's arbitrary iteration order cannot pick it by luck.
        for i in (0..MAX_ROOTS).rev() {
            let candidate = root(i);
            if candidate != victim {
                assert!(cache.get(&candidate).is_some());
            }
        }
        cache.insert(&root(MAX_ROOTS), Arc::new(Vec::new()));

        assert_eq!(cache.entries.len(), MAX_ROOTS);
        assert!(cache.get(&victim).is_none(), "least-recent root is evicted");
        for i in 0..=MAX_ROOTS {
            let candidate = root(i);
            if candidate != victim {
                assert!(
                    cache.get(&candidate).is_some(),
                    "{candidate:?} must survive"
                );
            }
        }
    }

    #[test]
    fn root_cache_reinsert_of_a_cached_root_evicts_nothing() {
        let mut cache = RootCache::new();
        for i in 0..MAX_ROOTS {
            cache.insert(&PathBuf::from(format!("/r{i}")), Arc::new(Vec::new()));
        }
        cache.insert(Path::new("/r0"), Arc::new(Vec::new()));
        assert_eq!(cache.entries.len(), MAX_ROOTS);
    }

    #[test]
    fn plain_text_grep_is_literal_and_smart_case() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(root.join("a.txt"), "Foo.bar\nfoo-bar\nfooXbar\n").unwrap();

        let hits = content_search(root, "foo.bar", 10, true, &|| false);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line_no, 1);
        assert_eq!(hits[0].line_text, "Foo.bar");
        let hits = content_search(root, "Foo", 10, true, &|| false);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line_text, "Foo.bar");
        assert!(content_search(root, "", 10, true, &|| false).is_empty());
    }

    #[test]
    fn grep_honours_gitignore_and_never_enters_dot_git() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(root.join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(root.join("ignored.txt"), "needle\n").unwrap();
        std::fs::write(root.join("kept.txt"), "needle\n").unwrap();
        std::fs::write(root.join(".hidden.txt"), "needle\n").unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/config"), "needle\n").unwrap();

        let mut paths = content_search(root, "needle", 10, true, &|| false)
            .into_iter()
            .map(|hit| hit.path)
            .collect::<Vec<_>>();
        paths.sort();
        assert_eq!(paths, vec![".hidden.txt", "kept.txt"]);
    }

    #[test]
    fn content_search_skips_dotfiles_unless_hidden_is_requested() {
        // Regression (THE-3535): `[palette] content_search_hidden` was
        // discarded and the walk always included dotfiles.
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(
            root.join(".gitignore"),
            ".*\n!.hidden.txt\n!.config/\n!.config/**\n",
        )
        .unwrap();
        std::fs::write(root.join("kept.txt"), "needle\n").unwrap();
        std::fs::write(root.join(".hidden.txt"), "needle\n").unwrap();
        std::fs::create_dir(root.join(".config")).unwrap();
        std::fs::write(root.join(".config/inner.txt"), "needle\n").unwrap();

        let paths = |include_hidden: bool| {
            let mut paths = content_search(root, "needle", 10, include_hidden, &|| false)
                .into_iter()
                .map(|hit| hit.path)
                .collect::<Vec<_>>();
            paths.sort();
            paths
        };
        assert_eq!(paths(false), vec!["kept.txt"]);
        assert_eq!(
            paths(true),
            vec![".config/inner.txt", ".hidden.txt", "kept.txt"]
        );
    }

    #[test]
    fn content_search_publishes_a_batch_before_the_walk_finishes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for index in 0..45 {
            std::fs::write(root.join(format!("f{index:02}.txt")), "needle\n").unwrap();
        }
        let finished = std::cell::Cell::new(false);
        let mut early_batches = 0;
        let hits = content_search_with_batches(root, "needle", 45, false, &|| false, |batch| {
            assert!(!finished.get(), "batch arrived after the walk completed");
            assert_eq!(batch.len(), 20);
            early_batches += 1;
        });
        finished.set(true);

        assert_eq!(early_batches, 2);
        assert_eq!(hits.len(), 45);
    }

    #[test]
    fn cancelled_content_search_stops_walking() {
        // Regression (THE-3535): superseded content searches had no cancel
        // signal and always walked the whole tree.
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for index in 0..5 {
            std::fs::write(root.join(format!("f{index}.txt")), "needle\n").unwrap();
        }
        let polls = std::cell::Cell::new(0usize);
        let cancel_after_two = || {
            polls.set(polls.get() + 1);
            polls.get() > 2
        };
        let hits = content_search(root, "needle", 100, false, &cancel_after_two);
        assert!(hits.len() < 5, "cancelled walk still grepped every file");
        assert!(content_search(root, "needle", 100, false, &|| true).is_empty());
        assert_eq!(
            content_search(root, "needle", 100, false, &|| false).len(),
            5
        );
    }

    #[test]
    fn regex_grep_reports_one_based_lines_and_forward_slashed_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "x\nfn alpha() {}\n").unwrap();
        std::fs::write(root.join("crlf.rs"), "first\r\nfn beta() {}\r\n").unwrap();

        assert_eq!(
            regex_grep(root, r"^fn (\w+)", 10),
            vec![
                ("crlf.rs".to_string(), 2, "fn beta() {}".to_string()),
                ("src/lib.rs".to_string(), 2, "fn alpha() {}".to_string())
            ]
        );
    }

    #[test]
    fn grep_stops_at_the_match_limit_and_invalid_regex_is_empty() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(root.join("matches.txt"), "hit\nhit\nhit\nhit\nhit\n").unwrap();

        assert_eq!(regex_grep(root, "hit", 3).len(), 3);
        assert!(regex_grep(root, "(", 10).is_empty());
    }

    #[test]
    fn regex_grep_does_not_emit_phantom_line_after_trailing_newline() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(root.join("trailing.txt"), "needle\n").unwrap();

        assert!(regex_grep(root, r"^$", 10).is_empty());
        assert_eq!(
            regex_grep(root, r".*", 10),
            vec![("trailing.txt".to_string(), 1, "needle".to_string())]
        );
    }

    #[test]
    fn grep_skips_binary_oversized_and_symlinked_entries() {
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(root.join("binary.dat"), b"needle\0hidden\n").unwrap();
        let mut oversized = vec![b'x'; GREP_MAX_FILE_BYTES as usize + 1];
        oversized[..6].copy_from_slice(b"needle");
        std::fs::write(root.join("large.txt"), oversized).unwrap();
        std::fs::write(root.join("ok.txt"), "needle\n").unwrap();
        std::fs::write(outside.path().join("outside.txt"), "needle\n").unwrap();
        if crate::platform::test_symlink_supported() {
            crate::platform::test_symlink(
                &outside.path().join("outside.txt"),
                &root.join("link.txt"),
            )
            .unwrap();
        }

        let paths = content_search(root, "needle", 10, true, &|| false)
            .into_iter()
            .map(|hit| hit.path)
            .collect::<Vec<_>>();
        assert_eq!(paths, vec!["ok.txt"]);
    }

    #[test]
    fn scan_emits_path_line_text_lines() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir(root.join("tests")).unwrap();
        std::fs::write(
            root.join("tests/foo_test.rs"),
            "#[test]\nfn it_works() {}\n",
        )
        .unwrap();

        assert_eq!(
            scan(root, &["*_test.rs"], &[r"fn (\w+)"], 10),
            "tests/foo_test.rs:2:fn it_works() {}\n"
        );
    }

    #[test]
    fn scan_limit_counts_only_files_the_globs_accept() {
        // Regression: the limit was applied to every regex match in the tree
        // before the glob filter, so matches in earlier-sorted non-test files
        // used it up and the test file was never reported.
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(
            root.join("a_src.rs"),
            "fn one() {}\nfn two() {}\nfn three() {}\n",
        )
        .unwrap();
        std::fs::create_dir(root.join("tests")).unwrap();
        std::fs::write(root.join("tests/foo_test.rs"), "fn it_works() {}\n").unwrap();

        assert_eq!(
            scan(root, &["*_test.rs"], &[r"fn (\w+)"], 2),
            "tests/foo_test.rs:1:fn it_works() {}\n"
        );
    }

    #[test]
    fn glob_match_suffix_and_interior() {
        assert!(glob_match("*_test.go", "pkg/math_test.go"));
        assert!(glob_match("*_test.go", "math_test.go"));
        assert!(!glob_match("*_test.go", "src/math.go"));
        assert!(glob_match("*.test.ts", "a/b/foo.test.ts"));
        assert!(!glob_match("*.test.ts", "foo.ts"));
        assert!(glob_match("*Tests.swift", "MyThingTests.swift"));
        // interior wildcard + windows separator
        assert!(glob_match("foo*bar", "dir\\fooXYbar"));
        // no wildcard → exact filename
        assert!(glob_match("Makefile", "sub/Makefile"));
        assert!(!glob_match("Makefile", "sub/Makefile.in"));
    }

    #[test]
    fn fuzzy_rank_empty_needle_is_identity() {
        let hay = ["alpha", "beta", "gamma"];
        let ranked = fuzzy_rank("", &hay);
        assert_eq!(
            ranked.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn fuzzy_rank_orders_matches_and_drops_non_matches() {
        let hay = ["src/main.rs", "src/lib.rs", "README.md"];
        let ranked = fuzzy_rank("librs", &hay);
        // "src/lib.rs" must rank first; "README.md" (no subsequence) is dropped.
        assert_eq!(ranked.first().map(|(i, _)| *i), Some(1));
        assert!(ranked.iter().all(|(i, _)| *i != 2));
    }

    #[test]
    fn fuzzy_rank_is_case_insensitive() {
        let hay = ["Cargo.toml", "unrelated"];
        let ranked = fuzzy_rank("cargo", &hay);
        assert_eq!(ranked.first().map(|(i, _)| *i), Some(0));
    }

    fn hit(path: &str, score: u32) -> PathHit {
        PathHit {
            path: path.to_string(),
            rel_path: PathBuf::from(path),
            score,
        }
    }

    #[test]
    fn two_pass_tracked_outranks_ignored_at_equal_score() {
        // A tracked and an ignored file with the SAME fuzzy score: tracked first.
        let out = merge_two_pass(vec![hit("src/app.rs", 5)], vec![hit("dist/app.js", 5)], 10);
        assert_eq!(
            out.iter().map(|h| h.path.as_str()).collect::<Vec<_>>(),
            vec!["src/app.rs", "dist/app.js"]
        );
        assert!(
            out[0].score > out[1].score,
            "tracked re-stamped above ignored"
        );
    }

    #[test]
    fn two_pass_ignored_surfaces_when_no_tracked_matches() {
        let out = merge_two_pass(vec![], vec![hit("node_modules/x.js", 3)], 10);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].path, "node_modules/x.js");
    }

    #[test]
    fn two_pass_no_ignored_leaves_tracked_untouched() {
        let out = merge_two_pass(vec![hit("a", 9), hit("b", 8)], vec![], 10);
        assert_eq!(
            out.iter().map(|h| h.path.as_str()).collect::<Vec<_>>(),
            vec!["a", "b"]
        );
    }

    #[test]
    fn two_pass_dedups_ignored_already_in_tracked() {
        // If a path shows up in both passes, the tracked copy wins (appears once).
        let out = merge_two_pass(vec![hit("shared", 5)], vec![hit("shared", 9)], 10);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].path, "shared");
    }

    #[test]
    fn two_pass_caps_at_limit_tracked_first() {
        let out = merge_two_pass(vec![hit("t1", 2), hit("t2", 1)], vec![hit("i1", 9)], 2);
        assert_eq!(
            out.iter().map(|h| h.path.as_str()).collect::<Vec<_>>(),
            vec!["t1", "t2"],
            "limit fills from the tracked pass first"
        );
    }
}
