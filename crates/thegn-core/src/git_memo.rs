//! Fingerprint-keyed memo for git answers that are a pure function of a few
//! small files (THE-718).
//!
//! The idle hydration loop used to re-derive "which repo is this worktree in"
//! with a `git rev-parse` subprocess on every tick (91 forks/min on a
//! one-worktree session). The answer only changes when the worktree's `.git`
//! entry changes, so it is memoised under a [`Fingerprint`] of exactly those
//! inputs, read in-process.
//!
//! **Fail toward today's behaviour, never toward staleness**: when a complete
//! fingerprint cannot be computed (no `.git` entry at the path, unreadable
//! files) [`fingerprint`] returns `None` and the caller runs the subprocess
//! every time, exactly as before.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

/// mtime + length + kind + inode + ctime of one file or directory; `None`
/// stands for "absent". Inode and ctime catch a same-size rewrite whose mtime
/// did not move (a restored timestamp, a coarse-granularity filesystem).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stamp(Option<(Option<SystemTime>, u64, bool, u64, i64)>);

fn stamp(path: &Path) -> Stamp {
    Stamp(std::fs::metadata(path).ok().map(|m| {
        let (ino, ctime) = crate::util::meta_identity(&m);
        (m.modified().ok(), m.len(), m.is_dir(), ino, ctime)
    }))
}

/// Whether the repo uses the reftable ref backend (`<common>/reftable`): refs
/// then live in tables, not files, so no file stamp or stat can see them.
pub fn is_reftable(dir: &Path) -> bool {
    crate::util::git_common_dir(dir).join("reftable").exists()
}

fn hash_text(s: &str) -> (usize, u64) {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    (s.len(), h.finish())
}

/// Git's boolean parse for environment/config values.
fn git_bool(v: &str) -> bool {
    let v = v.trim().to_ascii_lowercase();
    matches!(v.as_str(), "1" | "true" | "yes" | "on") || v.parse::<i64>().is_ok_and(|n| n != 0)
}

/// What a worktree's repo-identity answer was derived from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fingerprint {
    /// The path itself does not exist (a failure result is memoised under
    /// this, and retried the moment the path appears).
    Missing,
    /// `<path>/.git` is a directory (main checkout): its own stamp and HEAD's.
    DotGitDir { dot_git: Stamp, head: Stamp },
    /// `<path>/.git` is a file (linked worktree): the file's stamp and
    /// content, plus the stamp and content of the `commondir` file it points
    /// through (absent when the per-worktree gitdir is gone).
    DotGitFile {
        dot_git: Stamp,
        content: String,
        commondir: Stamp,
        commondir_content: Option<String>,
    },
    /// `git remote get-url origin`: the worktree's `.git` print plus every
    /// config input (see [`OriginInputs`]).
    Origin {
        base: Box<Fingerprint>,
        inputs: OriginInputs,
    },
    /// A forge checkout scope: everything the origin print covers, plus what
    /// `rev-parse --abbrev-ref HEAD` reads (see [`HeadInputs`]).
    Checkout {
        origin: Box<Fingerprint>,
        head: HeadInputs,
    },
}

/// Upper bound on Git metadata files read in-process (`.git` pointers and
/// `commondir`): Git itself caps these paths well below this.
const MAX_METADATA_FILE_BYTES: u64 = 64 * 1024;

/// Read one small Git metadata file through the bounded regular-file seam, so
/// a FIFO or device at `.git` or `commondir` cannot block the caller.
pub(crate) fn read_metadata_text(path: &Path) -> std::io::Result<String> {
    crate::fsperm::read_regular_text_bounded(path, MAX_METADATA_FILE_BYTES)
}

/// Per-worktree git dir named by a `.git` file's `gitdir:` line.
pub(crate) fn gitdir_from_dot_git_file(worktree: &Path, content: &str) -> Option<PathBuf> {
    let p = content
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|p| !p.is_empty())?;
    Some(if Path::new(p).is_absolute() {
        PathBuf::from(p)
    } else {
        worktree.join(p)
    })
}

/// The per-worktree git directory of a local worktree root, resolved without
/// a subprocess: `<dir>/.git` itself when it is a directory, else the target of
/// its `gitdir:` line. `None` when `<dir>/.git` is absent/unparseable or the
/// resolved directory does not exist, so callers fall back to the `git` CLI
/// (which also honours `GIT_DIR` and discovery from a subdirectory).
pub fn git_dir(dir: &Path) -> Option<PathBuf> {
    let dot_git = dir.join(".git");
    let meta = std::fs::metadata(&dot_git).ok()?;
    if meta.is_dir() {
        return Some(dot_git);
    }
    let content = read_metadata_text(&dot_git).ok()?;
    gitdir_from_dot_git_file(dir, &content).filter(|g| g.is_dir())
}

/// Compute the fingerprint for `dir`, or `None` when it cannot be done
/// soundly (callers then bypass the memo).
pub fn fingerprint(dir: &Path) -> Option<Fingerprint> {
    match std::fs::metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Fingerprint::Missing),
        Err(_) => return None,
        Ok(m) if !m.is_dir() => return None,
        Ok(_) => {}
    }
    let dot_git = dir.join(".git");
    let meta = std::fs::metadata(&dot_git).ok()?;
    if meta.is_dir() {
        return Some(Fingerprint::DotGitDir {
            dot_git: stamp(&dot_git),
            head: stamp(&dot_git.join("HEAD")),
        });
    }
    let content = read_metadata_text(&dot_git).ok()?;
    let gitdir = gitdir_from_dot_git_file(dir, &content)?;
    let commondir_path = gitdir.join("commondir");
    Some(Fingerprint::DotGitFile {
        dot_git: stamp(&dot_git),
        commondir: stamp(&commondir_path),
        commondir_content: read_metadata_text(&commondir_path).ok(),
        content,
    })
}

// ---------------------------------------------------------------------------
// `git remote get-url origin` memo (THE-718 chunk 3)
// ---------------------------------------------------------------------------

/// Upper bound on a config file we are willing to fold into a fingerprint.
const MAX_CONFIG_BYTES: usize = 1 << 20;
/// How many `include.path` hops are followed before giving up.
const MAX_INCLUDE_DEPTH: usize = 8;

/// The inputs `git remote get-url origin` is derived from, besides the
/// worktree's `.git` entry: every config file git would read (system, global,
/// the repo's shared config, a per-worktree config), every file those pull in
/// through `include`/`includeIf` (over-approximated: ALL referenced files are
/// folded in, whether or not the condition holds, so a change to any of them
/// invalidates), the legacy `remotes/origin` and `branches/origin` files, and
/// the config-bearing
/// environment.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct OriginInputs {
    // Content is folded in as (len, hash), not stored: a large global config
    // would otherwise be held in every memo entry.
    files: Vec<(PathBuf, Option<(usize, u64)>)>,
    env: Vec<(String, String)>,
    conditional: bool,
}

fn read_config(path: &Path) -> Option<String> {
    use std::io::Read;
    let f = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    f.take(MAX_CONFIG_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_CONFIG_BYTES {
        return None;
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Read a legacy URL file (`.git/branches/origin`, `.git/remotes/origin`)
/// without blocking on a FIFO: `Ok(None)` when absent, `Err(())` when present
/// but unreadable, over the size cap, or not a regular file.
fn read_legacy_origin_file(path: &Path) -> Result<Option<String>, ()> {
    use std::io::Read;
    let f = match crate::fsperm::open_regular_file_following(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    let mut buf = Vec::new();
    f.take(MAX_CONFIG_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|_| ())?;
    if buf.len() > MAX_CONFIG_BYTES {
        return Err(());
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

/// Fold a legacy URL file's bounded contents into the fingerprint. Its line is
/// a URL, never git config, so it never pulls in `include` directives.
fn push_legacy_origin_file(
    path: PathBuf,
    files: &mut Vec<(PathBuf, Option<(usize, u64)>)>,
) -> Option<()> {
    if files.iter().any(|(p, _)| *p == path) {
        return Some(());
    }
    let content = read_legacy_origin_file(&path).ok()?;
    files.push((path, content.as_deref().map(hash_text)));
    Some(())
}

/// `path = <value>` lines of `[include]` / `[includeIf "..."]` sections.
fn include_paths(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_include = false;
    for line in text.lines() {
        let l = line.trim();
        if l.starts_with('[') {
            in_include = starts_with_ignore_ascii_case(l.trim_start_matches('['), "include");
            // `[include] path = x` on one line.
            if in_include
                && let Some((_, rest)) = l.split_once(']')
                && let Some(v) = key_value(rest, "path")
            {
                out.push(v);
            }
        } else if in_include && let Some(v) = key_value(l, "path") {
            out.push(v);
        }
    }
    out
}

/// Equivalent to `haystack.to_ascii_lowercase().contains(needle)` for a
/// lowercase ASCII `needle`, without allocating.
fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let needle = needle.as_bytes();
    needle.is_empty()
        || haystack
            .as_bytes()
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle))
}

/// Equivalent to `s.to_ascii_lowercase().starts_with(prefix)` for a lowercase
/// ASCII `prefix`, without allocating.
fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

fn key_value(line: &str, key: &str) -> Option<String> {
    let l = line.trim();
    // `get` rather than indexing: a non-ASCII line (a comment, a quoted
    // value) may put a char boundary anywhere, and slicing through one panics.
    let (head, rest) = (l.get(..key.len())?, l.get(key.len()..)?);
    if !head.eq_ignore_ascii_case(key) {
        return None;
    }
    let rest = rest.trim_start();
    let v = config_value(rest.strip_prefix('=')?);
    (!v.is_empty()).then_some(v)
}

/// A git config value: surrounding/inner double quotes dropped, backslash
/// escapes kept literally, and an UNQUOTED `#` or `;` starts a comment.
fn config_value(raw: &str) -> String {
    let mut out = String::new();
    let mut in_quote = false;
    let mut escaped = false;
    for c in raw.trim().chars() {
        if escaped {
            out.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == '"' {
            in_quote = !in_quote;
        } else if !in_quote && (c == '#' || c == ';') {
            break;
        } else {
            out.push(c);
        }
    }
    out.trim().to_string()
}

fn push_config(
    path: PathBuf,
    home: Option<&Path>,
    depth: usize,
    files: &mut Vec<(PathBuf, Option<(usize, u64)>)>,
    conditional: &mut bool,
) -> Option<()> {
    if files.iter().any(|(p, _)| *p == path) {
        return Some(());
    }
    let content = read_config(&path);
    // Present but unreadable/oversized is not a complete print.
    if content.is_none() && path.exists() {
        return None;
    }
    // `includeIf "onbranch:..."` depends on the CURRENT branch, which the
    // over-approximation by file list cannot model: bypass.
    // Scanned in place: this runs for every config file on every origin /
    // checkout fingerprint (several per hydration tick per worktree), so a
    // lowercased copy of the file, or of each line, is pure allocation churn.
    if content
        .as_deref()
        .is_some_and(|c| contains_ignore_ascii_case(c, "onbranch:"))
    {
        return None;
    }
    *conditional |= content.as_deref().is_some_and(|text| {
        text.lines()
            .any(|line| starts_with_ignore_ascii_case(line.trim_start(), "[includeif"))
    });
    let includes = content.as_deref().map(include_paths).unwrap_or_default();
    files.push((path.clone(), content.as_deref().map(hash_text)));
    if includes.is_empty() {
        return Some(());
    }
    if depth >= MAX_INCLUDE_DEPTH {
        return None;
    }
    for inc in includes {
        let target = if let Some(rest) = inc.strip_prefix("~/") {
            home?.join(rest)
        } else if inc.starts_with('~')
            || inc.starts_with("%(prefix)")
            || starts_with_ignore_ascii_case(&inc, ":(optional)")
        {
            // `~user/…`, `%(prefix)/…`, `:(optional)…`: not modelled; a relative
            // reading would make a real include look absent.
            return None;
        } else if Path::new(&inc).is_absolute() {
            PathBuf::from(&inc)
        } else {
            path.parent()?.join(&inc)
        };
        push_config(target, home, depth + 1, files, conditional)?;
    }
    Some(())
}

/// The system config path git uses, asked of git itself ONCE: `git var
/// GIT_CONFIG_SYSTEM` (git >= 2.42). It is NOT derivable from the install layout:
/// nixpkgs reports `/etc/gitconfig` with `--exec-path` in `/nix/store`, Homebrew
/// uses `$HOMEBREW_PREFIX/etc/gitconfig`, and so on. When git cannot say, the
/// answer is `None`, which means no print and so no panel snapshot: the
/// optimisation is simply unavailable on older gits.
fn system_config_path() -> Option<PathBuf> {
    static PATH: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let asked = system_config_output(
            crate::git_run::git_run(
                &std::env::temp_dir(),
                &["var", "GIT_CONFIG_SYSTEM"],
                &crate::git_run::GitPolicy::read(std::time::Duration::from_secs(3)),
                &cancel,
            )
            .into_text(),
        );
        let path = system_config_from(asked);
        if path.is_none() {
            tracing::debug!(
                target: "thegn::watch",
                "git var GIT_CONFIG_SYSTEM unavailable; no global-layer print, no panel snapshot"
            );
        }
        path
    })
    .clone()
}

fn system_config_output(result: Result<String, crate::git_run::GitTextError>) -> Option<String> {
    match result {
        Ok(output) => Some(output),
        Err(error) => {
            tracing::debug!(
                target: "thegn::watch",
                %error,
                "git var GIT_CONFIG_SYSTEM failed"
            );
            None
        }
    }
}

/// The system config path from `git var GIT_CONFIG_SYSTEM`'s output; unavailable
/// (git too old, spawn failure, empty) is `None`.
fn system_config_from(var_output: Option<String>) -> Option<PathBuf> {
    var_output
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
}

/// System + global config files (and their includes) into `files`, in git's
/// precedence order: system, then `$XDG_CONFIG_HOME/git/config`, then
/// `~/.gitconfig` (later wins).
fn global_config_files(
    env: &dyn Fn(&str) -> Option<String>,
    home: Option<&Path>,
    files: &mut Vec<(PathBuf, Option<(usize, u64)>)>,
    conditional: &mut bool,
) -> Option<()> {
    if !env("GIT_CONFIG_NOSYSTEM").is_some_and(|v| git_bool(&v)) {
        let sys = match env("GIT_CONFIG_SYSTEM") {
            Some(s) => PathBuf::from(s),
            None => system_config_path()?,
        };
        push_config(sys, home, 0, files, conditional)?;
    }
    match env("GIT_CONFIG_GLOBAL") {
        Some(g) => push_config(PathBuf::from(g), home, 0, files, conditional)?,
        None => {
            let xdg = env("XDG_CONFIG_HOME")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .or_else(|| home.map(|h| h.join(".config")));
            if let Some(x) = xdg {
                push_config(x.join("git/config"), home, 0, files, conditional)?;
            }
            if let Some(h) = home {
                push_config(h.join(".gitconfig"), home, 0, files, conditional)?;
            }
        }
    }
    Some(())
}

/// Values of `[core] <key>` in `text`, in file order.
fn core_values(text: &str, key: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_core = false;
    for line in text.lines() {
        let l = line.trim();
        if let Some(after) = l.strip_prefix('[') {
            let name: String = after
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != ']' && *c != '"')
                .collect();
            in_core = name.eq_ignore_ascii_case("core");
            if in_core
                && let Some((_, rest)) = l.split_once(']')
                && let Some(v) = key_value(rest, key)
            {
                out.push(v);
            }
        } else if in_core && let Some(v) = key_value(l, key) {
            out.push(v);
        }
    }
    out
}

/// Read a file that may legitimately not exist: `Ok(None)` when absent,
/// `Err(())` when it exists but cannot be read completely (unreadable, or over
/// the size cap) -- the caller must then fail closed.
fn read_strict(path: &Path) -> Result<Option<String>, ()> {
    use std::io::Read;
    let f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    let mut buf = Vec::new();
    f.take(MAX_CONFIG_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|_| ())?;
    if buf.len() > MAX_CONFIG_BYTES {
        return Err(());
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

/// A hash of what the GLOBAL layer contributes to `status`/`diff`/`stash`
/// besides the repo's own files, which the fs-watcher cannot see (it covers the
/// repo, not `$HOME`): the system and global configs (and includes), the repo's
/// own configs (which may name files OUTSIDE the repo), and every excludes and
/// attributes file any of them names (`core.excludesFile`, `core.attributesFile`)
/// plus the defaults `$XDG_CONFIG_HOME/git/{ignore,attributes}`.
///
/// Every candidate is folded in rather than resolving git's precedence: a
/// superset can only over-invalidate. `None` = cannot be computed completely
/// (an unfingerprintable config, or a named file that exists but is unreadable
/// or over 1 MiB); callers must not serve a snapshot then.
///
/// Memoised on the stamps of every file it read, so an idle tick costs stats,
/// not reads.
pub fn global_git_print(dir: &Path) -> Option<u64> {
    static CACHE: GlobalPrintCache = Mutex::new(None);
    global_git_print_from(&CACHE, dir, &|k| std::env::var_os(k))
}

/// [`global_git_print`] with the cache and the raw process environment
/// injected. A config-bearing variable that is set but not valid UTF-8 names a
/// file git reads but we cannot: no print, rather than reading it as unset.
fn global_git_print_from(
    cache: &GlobalPrintCache,
    dir: &Path,
    raw: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<u64> {
    let env = Utf8Env::new(raw);
    let get = |k: &str| env.get(k);
    // The signature reads every key the print does, so a non-UTF-8 one is seen
    // before the cache is consulted.
    let sig = env_signature(&get);
    if env.saw_non_utf8() {
        return None;
    }
    stamp_memoised(cache, (dir.to_path_buf(), sig), || {
        global_git_print_inner(Some(dir), &get)
    })
}

/// The process environment read as UTF-8, remembering whether any lookup found
/// a variable that is set but not valid UTF-8 (which a `String` view would
/// otherwise report as unset).
struct Utf8Env<'a> {
    raw: &'a dyn Fn(&str) -> Option<std::ffi::OsString>,
    non_utf8: std::cell::Cell<bool>,
}

impl<'a> Utf8Env<'a> {
    fn new(raw: &'a dyn Fn(&str) -> Option<std::ffi::OsString>) -> Self {
        Self {
            raw,
            non_utf8: std::cell::Cell::new(false),
        }
    }

    fn get(&self, k: &str) -> Option<String> {
        match (self.raw)(k)?.into_string() {
            Ok(v) => Some(v),
            Err(_) => {
                self.non_utf8.set(true);
                None
            }
        }
    }

    fn saw_non_utf8(&self) -> bool {
        self.non_utf8.get()
    }
}

/// [`global_git_print`] without the memo and with an injectable environment.
pub fn global_git_print_with(
    dir: Option<&Path>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<u64> {
    global_git_print_inner(dir, env).map(|(h, _)| h)
}

type GlobalPrintCache =
    Mutex<Option<HashMap<(PathBuf, u64), (Vec<(PathBuf, Stamp)>, Option<u64>)>>>;

fn env_signature(env: &dyn Fn(&str) -> Option<String>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for k in [
        "HOME",
        "XDG_CONFIG_HOME",
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
        "GIT_CONFIG_NOSYSTEM",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
    ] {
        env(k).hash(&mut h);
    }
    h.finish()
}

/// Serve `compute`'s value while the stamps of every file it examined are
/// unchanged. Bounded (16 keys). A `None` result is never cached.
fn stamp_memoised(
    cache: &GlobalPrintCache,
    key: (PathBuf, u64),
    compute: impl FnOnce() -> Option<(u64, Vec<PathBuf>)>,
) -> Option<u64> {
    let now_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(i64::MIN, |d| d.as_nanos() as i64);
    stamp_memoised_at(cache, key, now_ns, compute)
}

/// [`stamp_memoised`] with the clock injected (wall time in ns since the epoch).
fn stamp_memoised_at(
    cache: &GlobalPrintCache,
    key: (PathBuf, u64),
    now_ns: i64,
    compute: impl FnOnce() -> Option<(u64, Vec<PathBuf>)>,
) -> Option<u64> {
    {
        let g = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((stamps, v)) = g.as_ref().and_then(|m| m.get(&key))
            && stamps.iter().all(|(p, s)| stamp(p) == *s)
        {
            return *v;
        }
    }
    // Filesystem timestamps are coarse: 1 s on HFS+ and ext3/ext4 with 128-byte
    // inodes, 2 s on FAT, plus kernel clock lag. "Not touched since before we
    // started" therefore needs a margin of 3 s: anything modified within it of
    // the start is distrusted.
    const SETTLE_MARGIN_NS: i64 = 3_000_000_000;
    let started = now_ns.saturating_sub(SETTLE_MARGIN_NS);
    let (v, paths) = compute()?;
    let stamps: Vec<(PathBuf, Stamp)> = paths
        .into_iter()
        .map(|p| {
            let s = stamp(&p);
            (p, s)
        })
        .collect();
    // Stamps are taken after the reads, so only a file NOT touched since before
    // the reads began may vouch for the value: any ctime at or after `started`
    // (or an unknown ctime) means a write could have raced the read, and the
    // value is returned uncached -- the next call recomputes.
    let settled = stamps
        .iter()
        .all(|(_, s)| s.0.as_ref().is_none_or(|t| t.4 != 0 && t.4 < started));
    if settled {
        let mut g = cache.lock().unwrap_or_else(|e| e.into_inner());
        let m = g.get_or_insert_with(HashMap::new);
        if m.len() >= 16 && !m.contains_key(&key) {
            m.clear();
        }
        m.insert(key, (stamps, Some(v)));
    }
    Some(v)
}

fn global_git_print_inner(
    dir: Option<&Path>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<(u64, Vec<PathBuf>)> {
    global_git_print_inner_with_hook(dir, env, || {})
}

fn global_git_print_inner_with_hook(
    dir: Option<&Path>,
    env: &dyn Fn(&str) -> Option<String>,
    after_discovery: impl FnOnce(),
) -> Option<(u64, Vec<PathBuf>)> {
    use std::hash::{Hash, Hasher};
    // Config injected through the environment can name excludes/attributes files
    // we have no way to see: no print.
    // `GIT_CONFIG_COUNT=0` (thegn sets it for its own children) injects nothing.
    let injected = |k: &str, v: String| {
        let v = v.trim();
        !(v.is_empty() || k == "GIT_CONFIG_COUNT" && v.parse::<usize>() == Ok(0))
    };
    if ["GIT_CONFIG_PARAMETERS", "GIT_CONFIG_COUNT"]
        .iter()
        .any(|k| env(k).is_some_and(|v| injected(k, v)))
    {
        return None;
    }
    let home = env("HOME").map(PathBuf::from);
    let mut files = Vec::new();
    let mut conditional = false;
    global_config_files(env, home.as_deref(), &mut files, &mut conditional)?;
    // Resolve and capture the linked-worktree discovery inputs before reading
    // any config. Their identity must still match when the print is complete.
    let discovery = dir.map(capture_git_discovery).transpose().ok()?;
    after_discovery();
    // The repo's own configs can name files outside the repo.
    if let Some((common, gitdir, _)) = discovery.as_ref() {
        push_config(
            common.join("config"),
            home.as_deref(),
            0,
            &mut files,
            &mut conditional,
        )?;
        push_config(
            common.join("config.worktree"),
            home.as_deref(),
            0,
            &mut files,
            &mut conditional,
        )?;
        if let Some(gd) = gitdir {
            push_config(
                gd.join("config.worktree"),
                home.as_deref(),
                0,
                &mut files,
                &mut conditional,
            )?;
        }
    }
    let xdg = env("XDG_CONFIG_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|h| h.join(".config")));
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(x) = &xdg {
        candidates.push(x.join("git/ignore"));
        candidates.push(x.join("git/attributes"));
    }
    for (path, _) in &files {
        let Some(text) = read_config(path) else {
            continue;
        };
        for key in ["excludesfile", "attributesfile"] {
            for v in core_values(&text, key) {
                candidates.push(match v.strip_prefix("~/") {
                    Some(rest) => home.as_ref()?.join(rest),
                    // `~user/`, `%(prefix)/...` and relative paths (resolved
                    // against a cwd we do not know) cannot be resolved here: no
                    // print rather than a guess.
                    None if v.starts_with('~') || v.starts_with('%') => return None,
                    None if !Path::new(&v).is_absolute() => return None,
                    None => PathBuf::from(v),
                });
            }
        }
    }
    candidates.sort();
    candidates.dedup();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    files.hash(&mut h);
    for c in &candidates {
        c.hash(&mut h);
        read_strict(c).ok()?.as_deref().map(hash_text).hash(&mut h);
    }
    env_signature(env).hash(&mut h);
    let mut touched: Vec<PathBuf> = files.into_iter().map(|(p, _)| p).collect();
    touched.extend(candidates);
    // Which repository's configs were read depends on the worktree's `.git`
    // file and the `commondir` it points through: a rewrite of either must
    // invalidate the memo even when the old repository's configs are untouched.
    // A `.git` DIRECTORY is not stamped: its mtime moves on every index write,
    // and its configs are found at a fixed path under it.
    if let Some((_, _, inputs)) = discovery {
        if !git_discovery_unchanged(&inputs) {
            return None;
        }
        touched.extend(inputs.into_iter().map(|input| input.path));
    }
    Some((h.finish(), touched))
}

#[derive(Debug)]
struct GitDiscoveryInput {
    path: PathBuf,
    stamp: Stamp,
    content: Option<String>,
}

fn capture_git_discovery(
    dir: &Path,
) -> std::io::Result<(PathBuf, Option<PathBuf>, Vec<GitDiscoveryInput>)> {
    let dot_git = dir.join(".git");
    let dot_git_meta = std::fs::metadata(&dot_git);
    let dot_git_content = dot_git_meta
        .as_ref()
        .ok()
        .filter(|meta| !meta.is_dir())
        .and_then(|_| read_metadata_text(&dot_git).ok());
    let gitdir_target = if dot_git_meta.as_ref().is_ok_and(|meta| meta.is_dir()) {
        Some(dot_git.clone())
    } else {
        dot_git_content
            .as_deref()
            .and_then(|content| gitdir_from_dot_git_file(dir, content))
    };
    let gitdir = gitdir_target.as_ref().filter(|path| path.is_dir()).cloned();
    let commondir_content = gitdir_target
        .as_ref()
        .and_then(|gitdir| read_metadata_text(&gitdir.join("commondir")).ok());
    let common = if dot_git_meta.as_ref().is_ok_and(|meta| meta.is_dir()) {
        dot_git.clone()
    } else if let (Some(gitdir), Some(commondir)) = (&gitdir_target, &commondir_content) {
        let commondir = commondir.trim();
        if Path::new(commondir).is_absolute() {
            PathBuf::from(commondir)
        } else {
            gitdir.join(commondir)
        }
    } else if let Some(gitdir) = &gitdir_target {
        if gitdir.join("objects").is_dir() {
            gitdir.clone()
        } else if let Some(parent2) = gitdir.parent().and_then(Path::parent) {
            parent2.to_path_buf()
        } else {
            dot_git.clone()
        }
    } else {
        dot_git.clone()
    };
    let mut paths = Vec::new();
    if dot_git_meta.as_ref().ok().is_none_or(|meta| !meta.is_dir()) {
        paths.push((dot_git.clone(), dot_git_content));
    }
    if let Some(gitdir) = &gitdir_target {
        let commondir = gitdir.join("commondir");
        paths.push((commondir, commondir_content));
    }
    let inputs = paths
        .into_iter()
        .map(|(path, content)| GitDiscoveryInput {
            stamp: stamp(&path),
            path,
            content,
        })
        .collect();
    Ok((common, gitdir, inputs))
}

fn git_discovery_unchanged(inputs: &[GitDiscoveryInput]) -> bool {
    inputs.iter().all(|input| {
        stamp(&input.path) == input.stamp && read_metadata_text(&input.path).ok() == input.content
    })
}

/// How many `GIT_CONFIG_KEY_<n>`/`GIT_CONFIG_VALUE_<n>` pairs are folded into an
/// origin print; a larger `GIT_CONFIG_COUNT` bypasses the memo.
const MAX_ENV_CONFIG_PAIRS: usize = 256;

/// Compute the [`OriginInputs`] for `dir`, reading the environment through
/// `env` (injectable for tests). `None` = cannot be fingerprinted completely.
pub fn origin_inputs(dir: &Path, env: &dyn Fn(&str) -> Option<String>) -> Option<OriginInputs> {
    // These redirect git's own discovery; we cannot model them.
    for k in ["GIT_DIR", "GIT_COMMON_DIR", "GIT_WORK_TREE", "GIT_CONFIG"] {
        if env(k).is_some() {
            return None;
        }
    }
    let home = env("HOME").map(PathBuf::from);
    let common = crate::util::git_common_dir(dir);
    let mut files = Vec::new();
    let mut conditional = false;
    global_config_files(env, home.as_deref(), &mut files, &mut conditional)?;
    // repo: shared config, per-worktree config, legacy remotes file
    push_config(
        common.join("config"),
        home.as_deref(),
        0,
        &mut files,
        &mut conditional,
    )?;
    push_config(
        common.join("config.worktree"),
        home.as_deref(),
        0,
        &mut files,
        &mut conditional,
    )?;
    if let Some(gd) = git_dir(dir) {
        push_config(
            gd.join("config.worktree"),
            home.as_deref(),
            0,
            &mut files,
            &mut conditional,
        )?;
    }
    push_legacy_origin_file(common.join("remotes/origin"), &mut files)?;
    // git also falls back to the even older `branches/origin` file (one URL
    // line) when no config or `remotes/` entry defines the remote.
    push_legacy_origin_file(common.join("branches/origin"), &mut files)?;
    let mut envs: Vec<(String, String)> = [
        "HOME",
        "XDG_CONFIG_HOME",
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
        "GIT_CONFIG_NOSYSTEM",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
    ]
    .into_iter()
    .filter_map(|k| env(k).map(|v| (k.to_string(), v)))
    .collect();
    // GIT_CONFIG_KEY_<n> / GIT_CONFIG_VALUE_<n> are open-ended: fold in as many
    // as COUNT announces. Past the fold limit the print would be partial, so
    // there is none.
    if let Some(count) = env("GIT_CONFIG_COUNT") {
        let n = count.trim().parse::<usize>().ok()?;
        if n > MAX_ENV_CONFIG_PAIRS {
            return None;
        }
        for i in 0..n {
            for p in ["GIT_CONFIG_KEY_", "GIT_CONFIG_VALUE_"] {
                let k = format!("{p}{i}");
                if let Some(v) = env(&k) {
                    envs.push((k, v));
                }
            }
        }
    }
    Some(OriginInputs {
        files,
        env: envs,
        conditional,
    })
}

/// What `git rev-parse --abbrev-ref HEAD` is derived from: the worktree's HEAD,
/// and -- for a symbolic HEAD -- the existence of every ref its short name could
/// be ambiguous with (git prints `heads/x` when `x` is also a tag, a remote, ...)
/// or that must exist for it to resolve at all. Loose refs by stamp, packed ones
/// through the `packed-refs` stamp. The reftable backend keeps refs outside
/// files, so it is not modelled (no print).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadInputs {
    head: String,
    loose: Vec<(PathBuf, Stamp)>,
    packed: Stamp,
}

impl HeadInputs {
    /// The literal contents of the worktree's `HEAD` file.
    pub fn head_text(&self) -> &str {
        &self.head
    }
}

/// Compute [`HeadInputs`] for `dir`; `None` = cannot be modelled completely.
pub fn head_inputs(dir: &Path) -> Option<HeadInputs> {
    let gitdir = git_dir(dir)?;
    let common = crate::util::git_common_dir(dir);
    if common.join("reftable").exists() {
        return None;
    }
    let head = read_metadata_text(&gitdir.join("HEAD")).ok()?;
    let mut loose = Vec::new();
    if let Some(name) = head.trim().strip_prefix("ref: refs/heads/") {
        if name.is_empty() || name.split('/').any(|c| c == ".." || c == ".") {
            return None;
        }
        // git's ref_rev_parse_rules, minus the rule that names the ref itself
        // (which must exist for HEAD to resolve), plus that ref.
        for base in [&gitdir, &common] {
            loose.push((base.join(name), stamp(&base.join(name))));
        }
        for rel in [
            format!("refs/{name}"),
            format!("refs/tags/{name}"),
            format!("refs/heads/{name}"),
            format!("refs/remotes/{name}"),
            format!("refs/remotes/{name}/HEAD"),
        ] {
            let p = common.join(&rel);
            let s = stamp(&p);
            loose.push((p, s));
        }
    }
    Some(HeadInputs {
        head,
        loose,
        packed: stamp(&common.join("packed-refs")),
    })
}

/// Fingerprint for a forge checkout scope (branch + origin/base/push remote
/// identities) of a local worktree; `None` = bypass the memo.
pub fn checkout_fingerprint(
    dir: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<Fingerprint> {
    let origin = origin_fingerprint(dir, env)?;
    if origin == Fingerprint::Missing {
        return Some(origin);
    }
    Some(Fingerprint::Checkout {
        origin: Box::new(origin),
        head: head_inputs(dir)?,
    })
}

/// Inputs of the default-base probe (`symbolic-ref origin/HEAD`, then
/// `show-ref --verify refs/heads/<b>` for the candidates): the `origin/HEAD`
/// symref file by content, the loose ref it points at (`for-each-ref` skips a
/// dangling symref), the loose heads that could be the answer, and the
/// packed-refs stamp. Cheap stats; equal prints mean the probe answers the same.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BaseRefsPrint {
    origin_head: Option<String>,
    origin_target: Stamp,
    loose: Vec<(PathBuf, Stamp)>,
    packed: Stamp,
}

impl BaseRefsPrint {
    /// The literal contents of `refs/remotes/origin/HEAD`, when readable.
    pub fn origin_head(&self) -> Option<&str> {
        self.origin_head.as_deref()
    }
}

/// Compute [`BaseRefsPrint`] for a local worktree, or `None` when it cannot be
/// modelled (no resolvable git dir, reftable).
pub fn base_refs_print(dir: &Path) -> Option<BaseRefsPrint> {
    git_dir(dir)?;
    let common = crate::util::git_common_dir(dir);
    if common.join("reftable").exists() {
        return None;
    }
    // `None` for an absent symref (no origin/HEAD) and for an oversized/unreadable one.
    let origin_head = read_config(&common.join("refs/remotes/origin/HEAD"));
    let mut names: Vec<String> = vec!["main".into(), "master".into()];
    let mut origin_target = Stamp(None);
    if let Some(target) = origin_head
        .as_deref()
        .and_then(|c| c.trim().strip_prefix("ref: refs/remotes/origin/"))
        && !target.is_empty()
        && !target.split('/').any(|c| c == ".." || c == ".")
    {
        origin_target = stamp(&common.join("refs/remotes/origin").join(target));
        names.push(target.to_string());
    }
    let loose = names
        .into_iter()
        .map(|n| {
            let p = common.join("refs/heads").join(n);
            let s = stamp(&p);
            (p, s)
        })
        .collect();
    Some(BaseRefsPrint {
        origin_head,
        origin_target,
        loose,
        packed: stamp(&common.join("packed-refs")),
    })
}

/// A bounded path -> (fingerprint, value) memo; the least recently used entry
/// is evicted. A hit refreshes its entry, so a working set that cycles through
/// the same paths every pass keeps hitting as long as it fits; a FIFO memo
/// smaller than such a cycle misses on every call.
pub struct Memo<V: Clone> {
    cap: usize,
    /// path -> (fingerprint, value, last-use tick).
    map: HashMap<PathBuf, (Fingerprint, V, u64)>,
    tick: u64,
}

impl<V: Clone> Memo<V> {
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            map: HashMap::new(),
            tick: 0,
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    pub fn get(&mut self, path: &Path, fp: &Fingerprint) -> Option<V> {
        let tick = self.next_tick();
        let (f, v, used) = self.map.get_mut(path)?;
        if f != fp {
            return None;
        }
        *used = tick;
        Some(v.clone())
    }

    pub fn put(&mut self, path: &Path, fp: Fingerprint, v: V) {
        let tick = self.next_tick();
        if self.map.insert(path.to_path_buf(), (fp, v, tick)).is_none() && self.map.len() > self.cap
        {
            // One O(cap) scan per eviction, never per hit.
            let oldest = self
                .map
                .iter()
                .min_by_key(|(_, (_, _, used))| *used)
                .map(|(p, _)| p.clone());
            if let Some(oldest) = oldest {
                self.map.remove(&oldest);
            }
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// Memoise `compute()` for `dir` under its [`fingerprint`] (see [`memoised_with`]). The fingerprint is
/// taken BEFORE `compute` runs, so a change racing the computation is stored
/// under the old fingerprint and re-derived on the next call (never stale).
pub fn memoised<V: Clone>(
    memo: &Mutex<Option<Memo<V>>>,
    cap: usize,
    dir: &Path,
    compute: impl FnOnce() -> V,
) -> V {
    memoised_with(memo, cap, dir, fingerprint(dir), compute)
}

/// [`memoised`] with a caller-computed fingerprint (`None` = bypass).
pub fn memoised_with<V: Clone>(
    memo: &Mutex<Option<Memo<V>>>,
    cap: usize,
    dir: &Path,
    fp: Option<Fingerprint>,
    compute: impl FnOnce() -> V,
) -> V {
    memoised_checked(memo, cap, dir, fp, || (compute(), true))
}

/// [`memoised_with`] for a computation that can tell a deterministic answer
/// from a transient failure: `compute` returns `(value, cacheable)`, and an
/// uncacheable value (a `git` that could not even be spawned -- EAGAIN, EMFILE
/// under load) is returned but never stored, so it cannot outlive the moment.
/// A non-zero exit from git is deterministic given the fingerprinted inputs and
/// IS cacheable; only "could not run it at all" is not.
pub fn memoised_checked<V: Clone>(
    memo: &Mutex<Option<Memo<V>>>,
    cap: usize,
    dir: &Path,
    fp: Option<Fingerprint>,
    compute: impl FnOnce() -> (V, bool),
) -> V {
    let Some(fp) = fp else {
        return compute().0;
    };
    {
        let mut guard = memo.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(v) = guard.as_mut().and_then(|m| m.get(dir, &fp)) {
            return v;
        }
    }
    let (v, cacheable) = compute();
    if cacheable {
        memo.lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(|| Memo::new(cap))
            .put(dir, fp, v.clone());
    }
    v
}

/// A memo lookup that never computes: `Some(v)` only when `dir` already has an
/// answer stored under its current fingerprint, else `None` (a miss, or a path
/// that cannot be fingerprinted). For callers that must not spawn a subprocess.
pub fn peek<V: Clone>(
    memo: &Mutex<Option<Memo<V>>>,
    dir: &Path,
    fp: Option<Fingerprint>,
) -> Option<V> {
    let fp = fp?;
    let mut guard = memo.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_mut().and_then(|m| m.get(dir, &fp))
}

/// The fingerprint for the origin URL of `dir`; `None` = bypass the memo.
pub fn origin_fingerprint(dir: &Path, env: &dyn Fn(&str) -> Option<String>) -> Option<Fingerprint> {
    let base = fingerprint(dir)?;
    // A missing path has no config to read; the Missing print alone keys it.
    if base == Fingerprint::Missing {
        return Some(base);
    }
    let inputs = origin_inputs(dir, env)?;
    Some(Fingerprint::Origin {
        base: Box::new(base),
        inputs,
    })
}

const ORIGIN_MEMO_CAP: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SharedOriginKey {
    common_dir: PathBuf,
    inputs: OriginInputs,
}

#[derive(Default)]
struct SharedOriginMemo {
    values: HashMap<SharedOriginKey, Option<String>>,
    order: VecDeque<SharedOriginKey>,
}

impl SharedOriginMemo {
    fn get(&self, key: &SharedOriginKey) -> Option<Option<String>> {
        self.values.get(key).cloned()
    }

    fn put(&mut self, key: SharedOriginKey, value: Option<String>) {
        if self.values.insert(key.clone(), value).is_none() {
            self.order.push_back(key);
            while self.values.len() > ORIGIN_MEMO_CAP {
                if let Some(old) = self.order.pop_front() {
                    self.values.remove(&old);
                } else {
                    break;
                }
            }
        }
    }
}

fn shared_origin_key(dir: &Path, inputs: &OriginInputs) -> Option<SharedOriginKey> {
    if inputs.conditional {
        return None;
    }
    let common_dir = std::fs::canonicalize(crate::util::git_common_dir(dir)).ok()?;
    let textual_common_dir = crate::util::git_common_dir(dir);
    let own_git_dir = std::fs::canonicalize(git_dir(dir)?).ok()?;
    let own_worktree_config = own_git_dir.join("config.worktree");
    let common_worktree_config = common_dir.join("config.worktree");
    let mut shared_inputs = inputs.clone();
    for (path, _) in &mut shared_inputs.files {
        *path = if let Ok(remainder) = path.strip_prefix(&textual_common_dir) {
            common_dir.join(remainder)
        } else if let (Some(parent), Some(file_name)) = (path.parent(), path.file_name()) {
            match std::fs::canonicalize(parent) {
                Ok(parent) => parent.join(file_name),
                Err(_) => path.clone(),
            }
        } else {
            path.clone()
        };
    }
    let own_config = shared_inputs
        .files
        .iter()
        .find(|(path, _)| path == &own_worktree_config)?;
    if own_config.1.is_some() {
        return None;
    }
    if own_worktree_config != common_worktree_config {
        shared_inputs
            .files
            .retain(|(path, _)| path != &own_worktree_config);
    }
    Some(SharedOriginKey {
        common_dir,
        inputs: shared_inputs,
    })
}

/// `git remote get-url origin` for a LOCAL worktree, memoised under
/// [`origin_fingerprint`] (THE-718: 45 forks/min on an idle one-repo session).
/// `compute` is the subprocess; it runs only on a miss or when the inputs
/// cannot be fingerprinted completely.
pub fn origin_url(dir: &Path, compute: impl FnOnce() -> (Option<String>, bool)) -> Option<String> {
    origin_url_os(dir, &|k| std::env::var_os(k), compute)
}

/// [`origin_url`] over the raw environment: a config-bearing variable that is
/// set but not valid UTF-8 bypasses the memo instead of reading as unset.
fn origin_url_os(
    dir: &Path,
    raw: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    compute: impl FnOnce() -> (Option<String>, bool),
) -> Option<String> {
    let env = Utf8Env::new(raw);
    origin_url_checked(dir, &|k| env.get(k), &|| env.saw_non_utf8(), compute)
}

/// The memo behind [`origin_url`]; `unprintable` is asked after the inputs are
/// read and, when true, the memo is bypassed.
fn origin_url_checked(
    dir: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    unprintable: &dyn Fn() -> bool,
    compute: impl FnOnce() -> (Option<String>, bool),
) -> Option<String> {
    static MEMO: Mutex<Option<Memo<Option<String>>>> = Mutex::new(None);
    static SHARED: Mutex<Option<SharedOriginMemo>> = Mutex::new(None);
    let fp = origin_fingerprint(dir, env).filter(|_| !unprintable());
    let Some(fp) = fp else {
        return compute().0;
    };
    {
        let mut guard = MEMO.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(value) = guard.as_mut().and_then(|memo| memo.get(dir, &fp)) {
            return value;
        }
    }
    let key = match &fp {
        Fingerprint::Origin { inputs, .. } => shared_origin_key(dir, inputs),
        _ => None,
    };
    if let Some(key) = key.as_ref() {
        let shared_value = SHARED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|memo| memo.get(key));
        if let Some(value) = shared_value {
            MEMO.lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_or_insert_with(|| Memo::new(ORIGIN_MEMO_CAP))
                .put(dir, fp, value.clone());
            return value;
        }
    }
    let (value, cacheable) = compute();
    if cacheable {
        MEMO.lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(|| Memo::new(ORIGIN_MEMO_CAP))
            .put(dir, fp, value.clone());
        if let Some(key) = key {
            SHARED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_or_insert_with(SharedOriginMemo::default)
                .put(key, value.clone());
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Injectable form of [`origin_url`] for deterministic configuration tests.
    fn origin_url_with(
        dir: &Path,
        env: &dyn Fn(&str) -> Option<String>,
        compute: impl FnOnce() -> (Option<String>, bool),
    ) -> Option<String> {
        origin_url_checked(dir, env, &|| false, compute)
    }

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("tg-gmemo-{}-{}", std::process::id(), name));
        if p.exists() {
            std::fs::remove_dir_all(&p).unwrap();
        }
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn missing_path_fingerprints_as_missing_then_changes_when_it_appears() {
        let base = tmp("missing");
        let p = base.join("later");
        assert_eq!(fingerprint(&p), Some(Fingerprint::Missing));
        std::fs::create_dir_all(p.join(".git")).unwrap();
        assert!(matches!(
            fingerprint(&p),
            Some(Fingerprint::DotGitDir { .. })
        ));
    }

    #[test]
    fn dir_without_dot_git_is_unfingerprintable() {
        let base = tmp("nodotgit");
        assert_eq!(fingerprint(&base), None);
        let file = base.join("f");
        std::fs::write(&file, "x").unwrap();
        assert_eq!(fingerprint(&file), None);
    }

    #[test]
    fn dot_git_file_fingerprint_follows_commondir() {
        let base = tmp("dotgitfile");
        let wt = base.join("wt");
        let gitdir = base.join("main/.git/worktrees/wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        let a = fingerprint(&wt).unwrap();
        std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();
        let b = fingerprint(&wt).unwrap();
        assert_ne!(a, b, "commondir appearing must change the fingerprint");
        assert_eq!(b, fingerprint(&wt).unwrap(), "untouched means same print");
        std::fs::write(gitdir.join("commondir"), "/elsewhere\n").unwrap();
        assert_ne!(b, fingerprint(&wt).unwrap());
    }

    #[test]
    fn relative_gitdir_resolves_against_the_worktree() {
        let wt = Path::new("/a/wt");
        assert_eq!(
            gitdir_from_dot_git_file(wt, "gitdir: ../m/.git/worktrees/wt\n"),
            Some(PathBuf::from("/a/wt/../m/.git/worktrees/wt"))
        );
        assert_eq!(
            gitdir_from_dot_git_file(wt, "gitdir: /abs/x\n"),
            Some(PathBuf::from("/abs/x"))
        );
        assert_eq!(gitdir_from_dot_git_file(wt, "garbage"), None);
        assert_eq!(gitdir_from_dot_git_file(wt, "gitdir:  \n"), None);
    }

    #[test]
    fn git_dir_resolves_dir_file_and_rejects_dangling() {
        let base = tmp("gitdir");
        let main = base.join("main");
        std::fs::create_dir_all(main.join(".git")).unwrap();
        assert_eq!(git_dir(&main), Some(main.join(".git")));
        let wt = base.join("wt");
        let gd = main.join(".git/worktrees/wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&gd).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", gd.display())).unwrap();
        assert_eq!(git_dir(&wt), Some(gd.clone()));
        std::fs::remove_dir_all(&gd).unwrap();
        assert_eq!(git_dir(&wt), None, "pruned gitdir falls back to the CLI");
        assert_eq!(git_dir(&base.join("nope")), None);
        std::fs::write(wt.join(".git"), "junk").unwrap();
        assert_eq!(git_dir(&wt), None);
    }

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let m: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| m.get(k).cloned()
    }

    fn repo_with_config(base: &Path, config: &str) -> PathBuf {
        let repo = base.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(repo.join(".git/config"), config).unwrap();
        repo
    }

    fn linked_worktree_pair(base: &Path, config: &str) -> (PathBuf, PathBuf, PathBuf) {
        let main = repo_with_config(base, config);
        let common_git = main.join(".git");
        let make_worktree = |name: &str| {
            let worktree = base.join(format!("wt-{name}"));
            let gitdir = common_git.join("worktrees").join(name);
            std::fs::create_dir_all(&worktree).unwrap();
            std::fs::create_dir_all(&gitdir).unwrap();
            std::fs::write(
                worktree.join(".git"),
                format!("gitdir: {}\n", gitdir.display()),
            )
            .unwrap();
            std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();
            worktree
        };
        (main, make_worktree("a"), make_worktree("b"))
    }

    fn isolated_origin_env(base: &Path) -> impl Fn(&str) -> Option<String> + use<> {
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        env_of(&[
            ("HOME", home.to_str().unwrap()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ])
    }

    #[test]
    fn include_paths_reads_include_and_includeif_only() {
        let text = "[user]\n\tpath = no\n[include]\n\tpath = ~/a.cfg\n\
                    [includeIf \"gitdir:~/w/\"]\n\tPath = \"b.cfg\"\n[core]\n\tpath = no\n";
        assert_eq!(include_paths(text), vec!["~/a.cfg", "b.cfg"]);
        assert_eq!(include_paths("[include] path = c.cfg\n"), vec!["c.cfg"]);
        assert!(include_paths("[remote \"origin\"]\n\turl = x\n").is_empty());
    }

    #[test]
    fn non_ascii_config_lines_do_not_panic_the_key_scan() {
        // `editor = "v` is 11 bytes, so byte 12 falls inside `ï`; the key
        // prefix compare must not slice through a multi-byte character.
        let core = "[core]\n\teditor = \"vïm\"\n\t#éé\n\texcludesFile = /x/ignore\n";
        assert_eq!(core_values(core, "excludesfile"), vec!["/x/ignore"]);
        let include = "[include]\n\t#éé\n\tpath = a.cfg\n";
        assert_eq!(include_paths(include), vec!["a.cfg"]);
    }

    #[test]
    fn origin_inputs_change_with_repo_global_and_included_config() {
        let base = tmp("origin-inputs");
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(".gitconfig"), "[include]\n\tpath = extra.cfg\n").unwrap();
        std::fs::write(
            home.join("extra.cfg"),
            "[url \"ssh://x/\"]\n\tinsteadOf = https://x/\n",
        )
        .unwrap();
        let repo = repo_with_config(&base, "[remote \"origin\"]\n\turl = https://x/r\n");
        let h = home.to_str().unwrap();
        let env = env_of(&[("HOME", h), ("GIT_CONFIG_NOSYSTEM", "1")]);
        let a = origin_fingerprint(&repo, &env).expect("complete print");
        assert_eq!(a, origin_fingerprint(&repo, &env).unwrap());

        // Repo config edit.
        std::fs::write(
            repo.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://y/r\n",
        )
        .unwrap();
        let b = origin_fingerprint(&repo, &env).unwrap();
        assert_ne!(a, b);
        // A file pulled in by the global config's include (the insteadOf rewrite).
        std::fs::write(
            home.join("extra.cfg"),
            "[url \"ssh://z/\"]\n\tinsteadOf = https://y/\n",
        )
        .unwrap();
        let c = origin_fingerprint(&repo, &env).unwrap();
        assert_ne!(b, c);
        // Global config edit.
        std::fs::write(
            home.join(".gitconfig"),
            "[include]\n\tpath = extra.cfg\n# x\n",
        )
        .unwrap();
        assert_ne!(c, origin_fingerprint(&repo, &env).unwrap());
        // Per-worktree config appearing.
        let d = origin_fingerprint(&repo, &env).unwrap();
        std::fs::write(repo.join(".git/config.worktree"), "[remote \"origin\"]\n").unwrap();
        assert_ne!(d, origin_fingerprint(&repo, &env).unwrap());
        // Env knobs that change what git reads change the print too.
        let env2 = env_of(&[
            ("HOME", h),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_COUNT", "0"),
        ]);
        assert_ne!(
            origin_fingerprint(&repo, &env).unwrap(),
            origin_fingerprint(&repo, &env2).unwrap()
        );
    }

    #[test]
    fn origin_print_follows_the_legacy_branches_file() {
        // `git remote get-url origin` answers from `.git/branches/origin` when
        // no config or `remotes/` entry defines origin; the `branches/`
        // directory already exists, so neither `.git` nor HEAD moves.
        let base = tmp("origin-branches-file");
        let repo = repo_with_config(&base, "");
        std::fs::create_dir_all(repo.join(".git/branches")).unwrap();
        let env = isolated_origin_env(&base);
        let before = origin_fingerprint(&repo, &env).expect("complete print");
        std::fs::write(
            repo.join(".git/branches/origin"),
            "https://example.test/legacy.git\n",
        )
        .unwrap();
        let after = origin_fingerprint(&repo, &env).expect("complete print");
        assert_ne!(before, after, "a new branches/origin must invalidate");
        std::fs::write(
            repo.join(".git/branches/origin"),
            "https://example.test/moved.git\n",
        )
        .unwrap();
        assert_ne!(after, origin_fingerprint(&repo, &env).unwrap());

        // A legacy URL line is not git config: include-looking text must not
        // pull another file into the print.
        let extra = repo.join(".git/branches/extra.cfg");
        std::fs::write(&extra, "x\n").unwrap();
        std::fs::write(
            repo.join(".git/branches/origin"),
            "[include]\n\tpath = extra.cfg\n",
        )
        .unwrap();
        let included = origin_fingerprint(&repo, &env).unwrap();
        std::fs::write(&extra, "y\n").unwrap();
        assert_eq!(
            origin_fingerprint(&repo, &env).unwrap(),
            included,
            "branches/origin must not be parsed as config includes"
        );
    }

    #[cfg(unix)]
    #[test]
    fn legacy_branches_fifo_bypasses_the_origin_memo_without_blocking() {
        let base = tmp("origin-branches-fifo");
        let repo = repo_with_config(
            &base,
            "[remote \"origin\"]\n\turl = https://example.test/r.git\n",
        );
        std::fs::create_dir_all(repo.join(".git/branches")).unwrap();
        let fifo = repo.join(".git/branches/origin");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
        let env = isolated_origin_env(&base);
        let (tx, rx) = std::sync::mpsc::channel();
        let repo_for = repo.clone();
        std::thread::spawn(move || {
            tx.send(origin_fingerprint(&repo_for, &env)).unwrap();
        });
        let found = rx.recv_timeout(std::time::Duration::from_secs(5));
        if found.is_err() {
            // Unblock a stuck FIFO reader without blocking if it has already exited.
            if let Ok(fd) = nix::fcntl::open(
                &fifo,
                nix::fcntl::OFlag::O_WRONLY | nix::fcntl::OFlag::O_NONBLOCK,
                nix::sys::stat::Mode::empty(),
            ) {
                drop(fd);
            }
        }
        let result = found.expect("reading branches/origin blocked on a FIFO");
        assert_eq!(
            result, None,
            "a FIFO legacy origin file must bypass the memo"
        );
    }

    #[test]
    fn origin_nested_mixed_case_include_if_disables_shared_memo() {
        let base = tmp("origin-nested-include-if");
        let repo = repo_with_config(&base, "[include]\n\tpath = nested.cfg\n");
        std::fs::write(
            repo.join(".git/nested.cfg"),
            "[IncludeIf \"gitdir:/some/path/\"]\n\tpath = conditional.cfg\n",
        )
        .unwrap();
        let env = isolated_origin_env(&base);
        let inputs = origin_inputs(&repo, &env).expect("config inputs are modelled");
        assert!(inputs.conditional);
        assert!(shared_origin_key(&repo, &inputs).is_none());
    }

    #[test]
    fn origin_inputs_bypass_when_not_modelled() {
        let base = tmp("origin-bypass");
        let repo = repo_with_config(&base, "");
        let h = base.to_str().unwrap();
        for k in ["GIT_DIR", "GIT_COMMON_DIR", "GIT_WORK_TREE", "GIT_CONFIG"] {
            let env = env_of(&[("HOME", h), (k, "/x")]);
            assert_eq!(origin_fingerprint(&repo, &env), None, "{k}");
        }
        // `~user/` include, an include cycle past the depth cap, and a config
        // that is present but unreadable as a file are not complete prints.
        std::fs::write(base.join(".gitconfig"), "[include]\n\tpath = ~bob/x\n").unwrap();
        let env = env_of(&[("HOME", h), ("GIT_CONFIG_NOSYSTEM", "1")]);
        assert_eq!(origin_fingerprint(&repo, &env), None);
        std::fs::write(base.join(".gitconfig"), "[include]\n\tpath = loop.cfg\n").unwrap();
        std::fs::write(base.join("loop.cfg"), "[include]\n\tpath = loop.cfg\n").unwrap();
        // Self-include is deduplicated, so it terminates with a complete print.
        assert!(origin_fingerprint(&repo, &env).is_some());
        // Not a worktree at all.
        assert_eq!(
            origin_fingerprint(&base.join("nothing-here"), &env),
            Some(Fingerprint::Missing)
        );
        assert_eq!(origin_fingerprint(&base, &env), None);
    }

    #[test]
    fn origin_url_memoises_and_follows_set_url() {
        let base = tmp("origin-url");
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            assert!(
                crate::util::git_cmd(&repo)
                    .args(args)
                    .status()
                    .unwrap()
                    .success(),
                "git {args:?}"
            );
        };
        git(&["init", "-q"]);
        git(&["remote", "add", "origin", "https://example.test/a/b.git"]);
        let spawns = std::cell::Cell::new(0);
        let run = || {
            origin_url(&repo, || {
                spawns.set(spawns.get() + 1);
                (
                    crate::util::git_out(&repo, &["remote", "get-url", "origin"]),
                    true,
                )
            })
        };
        assert_eq!(run().as_deref(), Some("https://example.test/a/b.git"));
        assert_eq!(run().as_deref(), Some("https://example.test/a/b.git"));
        if origin_fingerprint(&repo, &|k| std::env::var(k).ok()).is_some() {
            assert_eq!(spawns.get(), 1, "second call is a memo hit");
        }
        git(&[
            "remote",
            "set-url",
            "origin",
            "https://example.test/c/d.git",
        ]);
        assert_eq!(run().as_deref(), Some("https://example.test/c/d.git"));
        git(&["remote", "remove", "origin"]);
        assert_eq!(run(), None, "removal is seen, not served from the memo");
    }

    #[test]
    fn origin_shared_across_linked_worktrees_runs_compute_once() {
        let base = tmp("origin-shared");
        let (main, a, b) = linked_worktree_pair(
            &base,
            "[remote \"origin\"]\n\turl = https://example.test/repo.git\n",
        );
        let env = isolated_origin_env(&base);
        let main_inputs = origin_inputs(&main, &env).unwrap();
        let linked_inputs = origin_inputs(&a, &env).unwrap();
        assert_eq!(
            shared_origin_key(&main, &main_inputs),
            shared_origin_key(&a, &linked_inputs),
            "main checkout and linked worktree share a canonical key"
        );
        let computes = std::cell::Cell::new(0);
        let run = |dir: &Path| {
            origin_url_with(dir, &env, || {
                computes.set(computes.get() + 1);
                (Some("https://example.test/repo.git".into()), true)
            })
        };
        assert_eq!(run(&main).as_deref(), Some("https://example.test/repo.git"));
        assert_eq!(run(&a).as_deref(), Some("https://example.test/repo.git"));
        assert_eq!(run(&b).as_deref(), Some("https://example.test/repo.git"));
        assert_eq!(computes.get(), 1);
    }

    #[test]
    fn origin_spawn_failure_is_not_shared() {
        let base = tmp("origin-spawn-failure");
        let (_, a, b) = linked_worktree_pair(&base, "[remote \"origin\"]\n\turl = x\n");
        let env = isolated_origin_env(&base);
        let computes = std::cell::Cell::new(0);
        assert_eq!(
            origin_url_with(&a, &env, || {
                computes.set(computes.get() + 1);
                (None, false)
            }),
            None
        );
        assert_eq!(
            origin_url_with(&b, &env, || {
                computes.set(computes.get() + 1);
                (Some("url".into()), true)
            })
            .as_deref(),
            Some("url")
        );
        assert_eq!(
            origin_url_with(&a, &env, || panic!("cached shared value expected")).as_deref(),
            Some("url")
        );
        assert_eq!(computes.get(), 2);
    }

    #[test]
    fn origin_not_shared_when_a_worktree_has_config_worktree() {
        let base = tmp("origin-private-config");
        let (_, a, b) = linked_worktree_pair(&base, "[remote \"origin\"]\n\turl = x\n");
        std::fs::write(
            crate::git_memo::git_dir(&b)
                .unwrap()
                .join("config.worktree"),
            "[remote \"origin\"]\n\turl = y\n",
        )
        .unwrap();
        let env = isolated_origin_env(&base);
        let computes = std::cell::Cell::new(0);
        for dir in [&a, &b] {
            assert_eq!(
                origin_url_with(dir, &env, || {
                    computes.set(computes.get() + 1);
                    (Some("url".into()), true)
                })
                .as_deref(),
                Some("url")
            );
        }
        assert_eq!(computes.get(), 2);
    }

    #[test]
    fn origin_not_shared_when_config_has_include_if() {
        let base = tmp("origin-include-if");
        let (_, a, b) = linked_worktree_pair(
            &base,
            "[remote \"origin\"]\n\turl = x\n[includeIf \"gitdir:/x/\"]\n",
        );
        let env = isolated_origin_env(&base);
        let computes = std::cell::Cell::new(0);
        for dir in [&a, &b] {
            assert_eq!(
                origin_url_with(dir, &env, || {
                    computes.set(computes.get() + 1);
                    (Some("url".into()), true)
                })
                .as_deref(),
                Some("url")
            );
        }
        assert_eq!(computes.get(), 2);
    }

    #[test]
    fn origin_shared_entry_invalidated_by_a_common_config_edit() {
        let base = tmp("origin-shared-edit");
        let (main, a, b) = linked_worktree_pair(&base, "[remote \"origin\"]\n\turl = x\n");
        let env = isolated_origin_env(&base);
        let computes = std::cell::Cell::new(0);
        let run = |dir: &Path| {
            origin_url_with(dir, &env, || {
                computes.set(computes.get() + 1);
                (Some("url".into()), true)
            })
        };
        assert_eq!(run(&a).as_deref(), Some("url"));
        assert_eq!(run(&b).as_deref(), Some("url"));
        assert_eq!(computes.get(), 1);
        std::fs::write(
            main.join(".git/config"),
            "[remote \"origin\"]\n\turl = changed\n",
        )
        .unwrap();
        assert_eq!(run(&b).as_deref(), Some("url"));
        assert_eq!(computes.get(), 2);
    }

    #[test]
    fn origin_not_shared_across_repositories() {
        let base = tmp("origin-separate-repos");
        let repo_a = repo_with_config(&base.join("a"), "[remote \"origin\"]\n\turl = same\n");
        let repo_b = repo_with_config(&base.join("b"), "[remote \"origin\"]\n\turl = same\n");
        let env = isolated_origin_env(&base);
        let computes = std::cell::Cell::new(0);
        for dir in [&repo_a, &repo_b] {
            assert_eq!(
                origin_url_with(dir, &env, || {
                    computes.set(computes.get() + 1);
                    (Some("url".into()), true)
                })
                .as_deref(),
                Some("url")
            );
        }
        assert_eq!(computes.get(), 2);
    }

    #[test]
    fn head_inputs_see_ambiguity_and_head_moves() {
        let base = tmp("head-inputs");
        let repo = repo_with_config(&base, "");
        let a = head_inputs(&repo).expect("modelled");
        assert_eq!(a, head_inputs(&repo).unwrap());
        // A tag appearing with the branch's short name makes `--abbrev-ref`
        // print `heads/main`: the print must move.
        std::fs::create_dir_all(repo.join(".git/refs/tags")).unwrap();
        std::fs::write(repo.join(".git/refs/tags/main"), "0\n").unwrap();
        let b = head_inputs(&repo).unwrap();
        assert_ne!(a, b);
        // HEAD pointing elsewhere.
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/other\n").unwrap();
        assert_ne!(b, head_inputs(&repo).unwrap());
        // Detached HEAD carries no ref candidates, just the content.
        std::fs::write(
            repo.join(".git/HEAD"),
            "0123456789012345678901234567890123456789\n",
        )
        .unwrap();
        assert!(head_inputs(&repo).unwrap().loose.is_empty());
        // packed-refs appearing moves it.
        let c = head_inputs(&repo).unwrap();
        std::fs::write(repo.join(".git/packed-refs"), "# pack-refs\n").unwrap();
        assert_ne!(c, head_inputs(&repo).unwrap());
        // Not modelled: reftable, a path traversal in the branch name, no gitdir.
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/../x\n").unwrap();
        assert!(head_inputs(&repo).is_none());
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(repo.join(".git/reftable")).unwrap();
        assert!(head_inputs(&repo).is_none());
        assert!(head_inputs(&base.join("nothing")).is_none());
    }

    #[test]
    fn checkout_fingerprint_combines_config_and_head_inputs() {
        let base = tmp("checkout-fp");
        let repo = repo_with_config(&base, "[remote \"origin\"]\n\turl = https://x/r\n");
        let h = base.to_str().unwrap();
        let env = env_of(&[("HOME", h), ("GIT_CONFIG_NOSYSTEM", "1")]);
        let a = checkout_fingerprint(&repo, &env).expect("complete");
        assert!(matches!(a, Fingerprint::Checkout { .. }));
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/side\n").unwrap();
        assert_ne!(
            a,
            checkout_fingerprint(&repo, &env).unwrap(),
            "branch switch"
        );
        let b = checkout_fingerprint(&repo, &env).unwrap();
        std::fs::write(
            repo.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://y/r\n",
        )
        .unwrap();
        assert_ne!(
            b,
            checkout_fingerprint(&repo, &env).unwrap(),
            "remote retarget"
        );
        assert_eq!(
            checkout_fingerprint(&base.join("gone"), &env),
            Some(Fingerprint::Missing)
        );
        let bypass = env_of(&[("HOME", h), ("GIT_DIR", "/x")]);
        assert_eq!(checkout_fingerprint(&repo, &bypass), None);
    }

    #[test]
    fn base_refs_print_tracks_origin_head_and_candidate_heads() {
        let base = tmp("base-refs");
        let repo = repo_with_config(&base, "");
        let a = base_refs_print(&repo).expect("modelled");
        assert_eq!(a, base_refs_print(&repo).unwrap());
        std::fs::create_dir_all(repo.join(".git/refs/remotes/origin")).unwrap();
        std::fs::write(
            repo.join(".git/refs/remotes/origin/HEAD"),
            "ref: refs/remotes/origin/trunk\n",
        )
        .unwrap();
        let b = base_refs_print(&repo).unwrap();
        assert_ne!(a, b, "origin/HEAD appearing");
        // The symref's target is now a candidate: a local `trunk` branch moves it.
        std::fs::create_dir_all(repo.join(".git/refs/heads")).unwrap();
        std::fs::write(repo.join(".git/refs/heads/trunk"), "0\n").unwrap();
        let c = base_refs_print(&repo).unwrap();
        assert_ne!(b, c);
        // The symref's target appearing makes it resolvable.
        std::fs::write(repo.join(".git/refs/remotes/origin/trunk"), "0\n").unwrap();
        let c2 = base_refs_print(&repo).unwrap();
        assert_ne!(c, c2, "origin/HEAD target appearing");
        let c = c2;
        std::fs::write(repo.join(".git/refs/heads/main"), "0\n").unwrap();
        assert_ne!(c, base_refs_print(&repo).unwrap(), "main appearing");
        std::fs::write(repo.join(".git/packed-refs"), "# pack-refs\n").unwrap();
        let d = base_refs_print(&repo).unwrap();
        std::fs::write(
            repo.join(".git/packed-refs"),
            "# pack-refs\n0 refs/heads/master\n",
        )
        .unwrap();
        assert_ne!(d, base_refs_print(&repo).unwrap(), "packed-refs rewrite");
        std::fs::create_dir_all(repo.join(".git/reftable")).unwrap();
        assert!(base_refs_print(&repo).is_none());
        assert!(base_refs_print(&base.join("nothing")).is_none());
    }

    #[test]
    fn memoised_checked_never_stores_an_uncacheable_answer() {
        let base = tmp("checked");
        let dir = base.join("gone");
        let memo: Mutex<Option<Memo<u32>>> = Mutex::new(None);
        let calls = std::cell::Cell::new(0);
        let run = |cacheable: bool| {
            memoised_checked(&memo, 4, &dir, fingerprint(&dir), || {
                calls.set(calls.get() + 1);
                (calls.get(), cacheable)
            })
        };
        assert_eq!(run(false), 1);
        assert_eq!(run(true), 2, "the transient answer was not remembered");
        assert_eq!(run(true), 2, "a cacheable one is");
    }

    #[test]
    fn nosystem_is_a_git_boolean_and_the_system_file_is_folded_in_otherwise() {
        let base = tmp("nosystem");
        let repo = repo_with_config(&base, "");
        let sys = base.join("sysconfig");
        std::fs::write(&sys, "[core]\n\tx = 1\n").unwrap();
        let (h, s) = (base.to_str().unwrap(), sys.to_str().unwrap());
        let env = |nosys: &'static str| {
            env_of(&[
                ("HOME", h),
                ("GIT_CONFIG_SYSTEM", s),
                ("GIT_CONFIG_NOSYSTEM", nosys),
            ])
        };
        for falsy in ["0", "false", "no", "off", ""] {
            let a = origin_fingerprint(&repo, &env(falsy)).unwrap();
            std::fs::write(&sys, format!("[core]\n\tx = {falsy}2\n")).unwrap();
            assert_ne!(
                a,
                origin_fingerprint(&repo, &env(falsy)).unwrap(),
                "NOSYSTEM={falsy:?} still reads the system config"
            );
        }
        for truthy in ["1", "true", "yes", "on", "2"] {
            let a = origin_fingerprint(&repo, &env(truthy)).unwrap();
            std::fs::write(&sys, format!("[core]\n\tx = {truthy}3\n")).unwrap();
            let b = origin_fingerprint(&repo, &env(truthy)).unwrap();
            assert_eq!(a, b, "NOSYSTEM={truthy:?} ignores it");
        }
    }

    #[test]
    fn ascii_case_insensitive_scans_match_the_lowercased_forms() {
        for (hay, needle) in [
            ("[includeIf \"OnBranch:main\"]", "onbranch:"),
            ("x onbranch: y", "onbranch:"),
            ("no branch here", "onbranch:"),
            ("onbranch", "onbranch:"),
            ("é ONBRANCH:é", "onbranch:"),
            ("", "onbranch:"),
            ("anything", ""),
        ] {
            assert_eq!(
                contains_ignore_ascii_case(hay, needle),
                hay.to_ascii_lowercase().contains(needle),
                "{hay:?} / {needle:?}"
            );
        }
        for (s, prefix) in [
            ("[IncludeIf \"gitdir:/x/\"]", "[includeif"),
            ("[include]", "[includeif"),
            ("[INCLUDE]", "include"),
            (":(Optional)x.cfg", ":(optional)"),
            ("é[includeif", "[includeif"),
            ("[inc", "[includeif"),
            ("", "include"),
        ] {
            assert_eq!(
                starts_with_ignore_ascii_case(s, prefix),
                s.to_ascii_lowercase().starts_with(prefix),
                "{s:?} / {prefix:?}"
            );
        }
    }

    #[test]
    fn mixed_case_onbranch_include_still_bypasses() {
        let base = tmp("onbranch-mixed-case");
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join(".gitconfig"),
            "[IncludeIf \"OnBranch:main\"]\n\tpath = extra.cfg\n",
        )
        .unwrap();
        let repo = repo_with_config(&base, "");
        let env = env_of(&[
            ("HOME", home.to_str().unwrap()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ]);
        assert_eq!(origin_fingerprint(&repo, &env), None);
    }

    #[test]
    fn include_path_comments_are_stripped_and_onbranch_bypasses() {
        assert_eq!(config_value(" ~/x.cfg # work"), "~/x.cfg");
        assert_eq!(config_value("a;b"), "a");
        assert_eq!(config_value("\"a b#c\" ; tail"), "a b#c");
        assert_eq!(config_value("a\\#b"), "a#b");
        let base = tmp("includecomment");
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join(".gitconfig"),
            "[include]\n\tpath = extra.cfg # note\n",
        )
        .unwrap();
        std::fs::write(home.join("extra.cfg"), "[core]\n\ta = 1\n").unwrap();
        let repo = repo_with_config(&base, "");
        let env = env_of(&[
            ("HOME", home.to_str().unwrap()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ]);
        let a = origin_fingerprint(&repo, &env).unwrap();
        std::fs::write(home.join("extra.cfg"), "[core]\n\ta = 22\n").unwrap();
        assert_ne!(
            a,
            origin_fingerprint(&repo, &env).unwrap(),
            "the commented include is followed"
        );
        std::fs::write(
            home.join(".gitconfig"),
            "[includeIf \"onbranch:main\"]\n\tpath = extra.cfg\n",
        )
        .unwrap();
        assert_eq!(
            origin_fingerprint(&repo, &env),
            None,
            "branch-conditional include"
        );
    }

    #[test]
    fn global_print_follows_global_config_and_the_excludes_file() {
        let base = tmp("globalprint");
        let home = base.join("home");
        std::fs::create_dir_all(home.join(".config/git")).unwrap();
        let h = home.to_str().unwrap();
        let env = env_of(&[("HOME", h), ("GIT_CONFIG_NOSYSTEM", "1")]);
        let a = global_git_print_with(None, &env).expect("computable");
        assert_eq!(a, global_git_print_with(None, &env).unwrap());
        // The default excludes file.
        std::fs::write(home.join(".config/git/ignore"), "*.tmp\n").unwrap();
        let b = global_git_print_with(None, &env).unwrap();
        assert_ne!(a, b);
        // Global config edit.
        std::fs::write(home.join(".gitconfig"), "[user]\n\tname = x\n").unwrap();
        let c = global_git_print_with(None, &env).unwrap();
        assert_ne!(b, c);
        // core.excludesFile redirects the excludes file; its content then counts.
        let ex = home.join("myignore");
        std::fs::write(&ex, "a\n").unwrap();
        std::fs::write(
            home.join(".gitconfig"),
            format!("[core]\n\texcludesFile = {}\n", ex.display()),
        )
        .unwrap();
        let d = global_git_print_with(None, &env).unwrap();
        std::fs::write(&ex, "b\n").unwrap();
        assert_ne!(
            d,
            global_git_print_with(None, &env).unwrap(),
            "excludes content"
        );
    }

    #[test]
    fn global_print_uses_home_fallback_when_xdg_config_home_is_empty() {
        let base = tmp("empty-xdg-default-excludes");
        let home = base.join("home");
        let excludes = home.join(".config/git/ignore");
        std::fs::create_dir_all(excludes.parent().unwrap()).unwrap();
        std::fs::write(&excludes, "build/\\n").unwrap();
        let env = env_of(&[
            ("HOME", home.to_str().unwrap()),
            ("XDG_CONFIG_HOME", ""),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ]);

        let before = global_git_print_with(None, &env).expect("global inputs are fingerprintable");
        std::fs::write(&excludes, "").unwrap();
        let after =
            global_git_print_with(None, &env).expect("global inputs remain fingerprintable");
        assert_ne!(
            before, after,
            "the HOME fallback excludes file affects the print"
        );
    }

    #[test]
    fn a_stamp_sees_a_same_size_rewrite_whose_mtime_was_restored() {
        let base = tmp("stamp");
        let f = base.join("f");
        std::fs::write(&f, "aaaa").unwrap();
        let t = std::fs::metadata(&f).unwrap().modified().unwrap();
        let before = stamp(&f);
        // Replace with same-length content, atomically, and restore the mtime.
        let tmpf = base.join("f.new");
        std::fs::write(&tmpf, "bbbb").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&tmpf)
            .unwrap()
            .set_modified(t)
            .unwrap();
        std::fs::rename(&tmpf, &f).unwrap();
        assert_eq!(std::fs::metadata(&f).unwrap().modified().unwrap(), t);
        assert_ne!(before, stamp(&f), "inode/ctime must move the stamp");
    }

    #[test]
    fn reftable_is_detected_from_the_common_dir() {
        let base = tmp("reftable");
        let repo = repo_with_config(&base, "");
        assert!(!is_reftable(&repo));
        std::fs::create_dir_all(repo.join(".git/reftable")).unwrap();
        assert!(is_reftable(&repo));
    }

    #[test]
    fn an_unavailable_system_config_path_is_none_never_a_guess() {
        assert_eq!(system_config_from(None), None);
        assert_eq!(system_config_from(Some("  \n".into())), None);
        assert_eq!(
            system_config_from(Some("/etc/gitconfig\n".into())),
            Some(PathBuf::from("/etc/gitconfig"))
        );
        assert_eq!(
            system_config_output(Ok("/etc/gitconfig\n".into())),
            Some("/etc/gitconfig\n".into())
        );
        assert!(
            system_config_output(Err(crate::git_run::GitTextError::Failed(
                crate::git_run::GitOutcome::Timeout,
            )))
            .is_none()
        );
    }

    #[test]
    fn global_print_covers_attributes_repo_config_excludes_and_fails_closed() {
        let base = tmp("globalprint2");
        let home = base.join("home");
        std::fs::create_dir_all(home.join(".config/git")).unwrap();
        let outside = base.join("outside-ignore");
        std::fs::write(&outside, "a\n").unwrap();
        let repo = repo_with_config(
            &base,
            &format!("[core]\n\texcludesFile = {}\n", outside.display()),
        );
        let env = env_of(&[
            ("HOME", home.to_str().unwrap()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ]);
        let a = global_git_print_with(Some(&repo), &env).expect("computable");
        // A core.excludesFile named by the REPO config, outside the repo.
        std::fs::write(&outside, "b\n").unwrap();
        let b = global_git_print_with(Some(&repo), &env).unwrap();
        assert_ne!(a, b, "repo-config excludes file content");
        // The default attributes file.
        std::fs::write(home.join(".config/git/attributes"), "*.x diff=y\n").unwrap();
        let c = global_git_print_with(Some(&repo), &env).unwrap();
        assert_ne!(b, c, "default attributes file");
        // core.attributesFile from the global config.
        let attrs = home.join("attrs");
        std::fs::write(&attrs, "p\n").unwrap();
        std::fs::write(
            home.join(".gitconfig"),
            format!("[core]\n\tattributesFile = {}\n", attrs.display()),
        )
        .unwrap();
        let d = global_git_print_with(Some(&repo), &env).unwrap();
        std::fs::write(&attrs, "q\n").unwrap();
        assert_ne!(d, global_git_print_with(Some(&repo), &env).unwrap());
        // Fail closed: an oversized named file => no print at all.
        std::fs::write(&attrs, vec![b'x'; MAX_CONFIG_BYTES + 1]).unwrap();
        assert_eq!(global_git_print_with(Some(&repo), &env), None);
        std::fs::write(&attrs, "ok\n").unwrap();
        assert!(global_git_print_with(Some(&repo), &env).is_some());
        // core_values only reads [core].
        assert_eq!(
            core_values(
                "[user]\n\texcludesfile = no\n[Core]\n\tExcludesFile = yes # c\n",
                "excludesfile"
            ),
            vec!["yes"]
        );
    }

    #[test]
    fn global_print_precedence_orders_xdg_before_home() {
        let base = tmp("precedence");
        let home = base.join("home");
        std::fs::create_dir_all(home.join(".config/git")).unwrap();
        std::fs::write(home.join(".config/git/config"), "[core]\n\tx = xdg\n").unwrap();
        std::fs::write(home.join(".gitconfig"), "[core]\n\tx = home\n").unwrap();
        let env = env_of(&[
            ("HOME", home.to_str().unwrap()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ]);
        let mut files = Vec::new();
        let mut conditional = false;
        global_config_files(&env, Some(&home), &mut files, &mut conditional).unwrap();
        let order: Vec<_> = files.iter().map(|(p, _)| p.clone()).collect();
        assert_eq!(
            order,
            vec![home.join(".config/git/config"), home.join(".gitconfig")],
            "XDG first, ~/.gitconfig later (and so winning)"
        );
    }

    #[test]
    fn stamp_memo_serves_stats_not_reads_and_distrusts_recent_files() {
        let base = tmp("stampmemo");
        let f = base.join("cfg");
        std::fs::write(&f, "one\n").unwrap();
        let ctime = stamp(&f).0.unwrap().4;
        let s = 1_000_000_000i64;
        let key = (base.clone(), 1u64);
        let computes = std::cell::Cell::new(0);
        let run = |cache: &GlobalPrintCache, now_ns: i64| {
            stamp_memoised_at(cache, key.clone(), now_ns, || {
                computes.set(computes.get() + 1);
                Some((computes.get() as u64, vec![f.clone()]))
            })
        };
        // The clock is injected: no sleeping, fully deterministic.
        // 4 s after the file's ctime: settled, cached, then served by stat alone.
        let cache: GlobalPrintCache = Mutex::new(None);
        assert_eq!(run(&cache, ctime + 4 * s), Some(1));
        assert_eq!(run(&cache, ctime + 5 * s), Some(1), "stat-only hit");
        assert_eq!(computes.get(), 1);
        // A changed file (different length) recomputes.
        std::fs::write(&f, "two!!\n").unwrap();
        let ctime2 = stamp(&f).0.unwrap().4;
        assert_eq!(run(&cache, ctime2 + 10 * s), Some(2));
        // Within the 3 s margin the value is returned but NEVER cached, so a
        // write racing the read (or a coarse 1-2 s timestamp) cannot stick.
        let fresh: GlobalPrintCache = Mutex::new(None);
        let before = computes.get();
        run(&fresh, ctime2 + s);
        run(&fresh, ctime2 + 2 * s);
        assert_eq!(computes.get(), before + 2, "uncached inside the margin");
        run(&fresh, ctime2 + 4 * s);
        run(&fresh, ctime2 + 4 * s);
        assert_eq!(computes.get(), before + 3, "cached once outside it");
    }

    #[test]
    fn unprovable_excludes_and_attributes_values_give_no_print() {
        let base = tmp("unprovable");
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let h = home.to_str().unwrap();
        let env = env_of(&[("HOME", h), ("GIT_CONFIG_NOSYSTEM", "1")]);
        for (key, val) in [
            ("excludesFile", "relative/ignore"),
            ("attributesFile", "relative/attrs"),
            ("excludesFile", "~bob/ignore"),
            ("attributesFile", "%(prefix)/etc/attrs"),
        ] {
            std::fs::write(
                home.join(".gitconfig"),
                format!("[core]\n\t{key} = {val}\n"),
            )
            .unwrap();
            assert_eq!(
                global_git_print_with(None, &env),
                None,
                "{key} = {val} cannot be resolved, so no snapshot"
            );
        }
        // An absolute path and ~/ are fine.
        std::fs::write(home.join(".gitconfig"), "[core]\n\texcludesFile = ~/ig\n").unwrap();
        assert!(global_git_print_with(None, &env).is_some());
        let abs = format!(
            "[core]\n\texcludesFile = {}\n",
            home.join("abs-ignore").display()
        );
        std::fs::write(home.join(".gitconfig"), abs).unwrap();
        assert!(global_git_print_with(None, &env).is_some());
        // Config smuggled through the environment cannot be fingerprinted.
        std::fs::write(home.join(".gitconfig"), "").unwrap();
        for k in ["GIT_CONFIG_PARAMETERS", "GIT_CONFIG_COUNT"] {
            let env2 = env_of(&[
                ("HOME", h),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                (k, "'core.excludesfile=x'"),
            ]);
            assert_eq!(global_git_print_with(None, &env2), None, "{k}");
        }
        // COUNT=0 is the explicit "nothing injected" form thegn sets itself.
        let zero = env_of(&[
            ("HOME", h),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_COUNT", "0"),
        ]);
        assert!(global_git_print_with(None, &zero).is_some());
        let two = env_of(&[
            ("HOME", h),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_COUNT", "2"),
        ]);
        assert_eq!(global_git_print_with(None, &two), None);
        // Includes that cannot be resolved fail closed instead of reading as absent.
        for inc in ["%(prefix)/etc/extra", ":(optional)extra", "~bob/extra"] {
            std::fs::write(
                home.join(".gitconfig"),
                format!("[include]\n\tpath = {inc}\n"),
            )
            .unwrap();
            assert_eq!(global_git_print_with(None, &env), None, "include {inc}");
        }
    }

    #[test]
    fn memo_is_bounded_and_evicts_oldest() {
        let mut m: Memo<u32> = Memo::new(2);
        let fp = Fingerprint::Missing;
        m.put(Path::new("/a"), fp.clone(), 1);
        m.put(Path::new("/b"), fp.clone(), 2);
        m.put(Path::new("/c"), fp.clone(), 3);
        assert_eq!(m.len(), 2);
        assert!(!m.is_empty());
        assert_eq!(m.get(Path::new("/a"), &fp), None);
        assert_eq!(m.get(Path::new("/c"), &fp), Some(3));
        // Overwriting an existing key does not grow the queue.
        m.put(Path::new("/c"), fp.clone(), 4);
        assert_eq!(m.len(), 2);
        assert_eq!(m.get(Path::new("/c"), &fp), Some(4));
        assert_eq!(
            m.get(
                Path::new("/b"),
                &Fingerprint::DotGitDir {
                    dot_git: Stamp(None),
                    head: Stamp(None)
                }
            ),
            None
        );
    }

    /// A hit refreshes its entry: a cyclic working set that fits the cap keeps
    /// hitting, and the entry evicted is the one used least recently, not the
    /// one inserted first.
    #[test]
    fn memo_evicts_the_least_recently_used_entry() {
        let mut m: Memo<u32> = Memo::new(2);
        let fp = Fingerprint::Missing;
        m.put(Path::new("/a"), fp.clone(), 1);
        m.put(Path::new("/b"), fp.clone(), 2);
        assert_eq!(m.get(Path::new("/a"), &fp), Some(1));
        m.put(Path::new("/c"), fp.clone(), 3);
        assert_eq!(m.get(Path::new("/b"), &fp), None, "/b was least recent");
        assert_eq!(m.get(Path::new("/a"), &fp), Some(1));
        assert_eq!(m.get(Path::new("/c"), &fp), Some(3));
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn memoised_computes_once_per_fingerprint_and_bypasses_when_unprintable() {
        let base = tmp("memoised");
        let memo: Mutex<Option<Memo<u32>>> = Mutex::new(None);
        let calls = std::cell::Cell::new(0);
        let run = |dir: &Path| {
            memoised(&memo, 4, dir, || {
                calls.set(calls.get() + 1);
                calls.get()
            })
        };
        let gone = base.join("gone");
        assert_eq!(run(&gone), 1);
        assert_eq!(run(&gone), 1, "failure memoised while the path is missing");
        std::fs::create_dir_all(gone.join(".git")).unwrap();
        assert_eq!(run(&gone), 2, "retried the moment the path appears");
        assert_eq!(run(&gone), 2);
        // A dir with no .git cannot be fingerprinted: always recomputed.
        assert_eq!(run(&base), 3);
        assert_eq!(run(&base), 4);
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_config_env_bypasses_both_memos() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let base = tmp("nonutf8env");
        let repo = repo_with_config(&base, "[remote \"origin\"]\n\turl = a\n");
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let bad = OsString::from_vec(b"/nonexistent/\xff".to_vec());
        let env_with = |bad_key: Option<&'static str>| {
            let (home, bad) = (home.clone(), bad.clone());
            move |k: &str| -> Option<OsString> {
                if Some(k) == bad_key {
                    return Some(bad.clone());
                }
                match k {
                    "HOME" => Some(home.clone().into_os_string()),
                    "GIT_CONFIG_NOSYSTEM" => Some("1".into()),
                    _ => None,
                }
            }
        };
        let origin_calls = |raw: &dyn Fn(&str) -> Option<OsString>| {
            let calls = std::cell::Cell::new(0);
            for _ in 0..2 {
                origin_url_os(&repo, raw, || {
                    calls.set(calls.get() + 1);
                    (Some("a".into()), true)
                });
            }
            calls.get()
        };
        for key in [
            "HOME",
            "XDG_CONFIG_HOME",
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_SYSTEM",
        ] {
            let raw = env_with(Some(key));
            let cache: GlobalPrintCache = Mutex::new(None);
            assert_eq!(
                global_git_print_from(&cache, &repo, &raw),
                None,
                "non-UTF-8 {key} is not unset: no print"
            );
            assert_eq!(
                origin_calls(&raw),
                2,
                "non-UTF-8 {key} bypasses the origin memo"
            );
        }
        // Control: the same environment in UTF-8 prints and memoises.
        let ok = env_with(None);
        let cache: GlobalPrintCache = Mutex::new(None);
        assert!(global_git_print_from(&cache, &repo, &ok).is_some());
        assert_eq!(origin_calls(&ok), 1, "UTF-8 env is memoised");
    }

    #[test]
    fn origin_config_count_past_the_fold_limit_bypasses() {
        let base = tmp("countlimit");
        let repo = repo_with_config(&base, "");
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let h = home.to_str().unwrap().to_string();
        let env_for = |count: usize, last: &str| {
            let key = format!("GIT_CONFIG_KEY_{}", count - 1);
            env_of(&[
                ("HOME", h.as_str()),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_CONFIG_COUNT", &count.to_string()),
                (key.as_str(), last),
            ])
        };
        // At the limit every pair is folded in: the last key still counts.
        let a = origin_inputs(&repo, &env_for(MAX_ENV_CONFIG_PAIRS, "url.x.insteadOf"));
        let b = origin_inputs(&repo, &env_for(MAX_ENV_CONFIG_PAIRS, "url.y.insteadOf"));
        assert!(a.is_some() && b.is_some());
        assert_ne!(a, b, "the last announced pair is fingerprinted");
        // Past it the print would be partial (GIT_CONFIG_KEY_299 unseen): none.
        assert_eq!(origin_inputs(&repo, &env_for(300, "url.x.insteadOf")), None);
        let whitespace_count = env_of(&[
            ("HOME", h.as_str()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_COUNT", " 300"),
            ("GIT_CONFIG_KEY_299", "url.x.insteadOf"),
        ]);
        assert_eq!(
            origin_inputs(&repo, &whitespace_count),
            None,
            "Git accepts leading whitespace in the announced count"
        );
        let malformed_count = env_of(&[
            ("HOME", h.as_str()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_COUNT", "not-a-count"),
        ]);
        assert_eq!(
            origin_inputs(&repo, &malformed_count),
            None,
            "a present count that cannot be parsed bypasses the memo"
        );
    }

    #[cfg(unix)]
    #[test]
    fn global_print_memo_follows_a_rewritten_dot_git_file() {
        let base = tmp("dotgitretarget");
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let env = env_of(&[
            ("HOME", home.to_str().unwrap()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ]);
        let ignore_a = base.join("ignore-a");
        let ignore_b = base.join("ignore-b");
        std::fs::write(&ignore_a, "a\n").unwrap();
        std::fs::write(&ignore_b, "b\n").unwrap();
        let make_repo = |name: &str, ignore: &Path| {
            let common = base.join(name).join(".git");
            let gitdir = common.join("worktrees/wt");
            std::fs::create_dir_all(&gitdir).unwrap();
            std::fs::write(
                common.join("config"),
                format!("[core]\n\texcludesFile = {}\n", ignore.display()),
            )
            .unwrap();
            std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();
            gitdir
        };
        let gd_a = make_repo("repo-a", &ignore_a);
        let gd_b = make_repo("repo-b", &ignore_b);
        let wt = base.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", gd_a.display())).unwrap();
        let cache: GlobalPrintCache = Mutex::new(None);
        let calls = std::cell::Cell::new(0);
        let run_counted = || {
            let now_ns = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos() as i64
                + 60_000_000_000;
            stamp_memoised_at(&cache, (wt.clone(), 0), now_ns, || {
                calls.set(calls.get() + 1);
                global_git_print_inner(Some(&wt), &env)
            })
        };
        let a = run_counted().expect("computable");
        assert!(
            cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(|memo| memo.contains_key(&(wt.clone(), 0))),
            "the first print populated the cache"
        );
        assert_eq!(run_counted(), Some(a));
        assert_eq!(calls.get(), 1, "the second print was a cache hit");
        // Retarget the worktree at another repository; repo-a stays untouched.
        // Replace the file (new inode): an in-place same-length rewrite inside
        // one coarse timestamp tick keeps the whole stamp, and this test's
        // clock is pushed 60 s ahead, so the settle margin cannot cover it.
        let tmp_git = wt.join(".git.tmp");
        std::fs::write(&tmp_git, format!("gitdir: {}\n", gd_b.display())).unwrap();
        std::fs::rename(&tmp_git, wt.join(".git")).unwrap();
        let fresh = global_git_print_with(Some(&wt), &env).unwrap();
        assert_ne!(a, fresh, "the other repository's configs print differently");
        assert_eq!(
            run_counted(),
            Some(fresh),
            "a rewritten .git file invalidates"
        );
        assert_eq!(calls.get(), 2, "retarget recomputed the print");
        // A rewritten commondir (same .git file) invalidates too.
        let b = fresh;
        std::fs::write(
            gd_b.join("commondir"),
            format!("{}\n", base.join("repo-a/.git").display()),
        )
        .unwrap();
        assert_ne!(run_counted(), Some(b), "a rewritten commondir invalidates");
        assert_eq!(calls.get(), 3, "commondir rewrite recomputed the print");
    }

    #[cfg(unix)]
    #[test]
    fn global_print_rejects_discovery_retarget_during_cache_fill() {
        let base = tmp("dotgit-race");
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let env = env_of(&[
            ("HOME", home.to_str().unwrap()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ]);
        let ignore_a = base.join("ignore-a");
        let ignore_b = base.join("ignore-b");
        std::fs::write(&ignore_a, "a\n").unwrap();
        std::fs::write(&ignore_b, "b\n").unwrap();
        let make_repo = |name: &str, ignore: &Path| {
            let common = base.join(name).join(".git");
            let gitdir = common.join("worktrees/wt");
            std::fs::create_dir_all(&gitdir).unwrap();
            std::fs::write(
                common.join("config"),
                format!("[core]\n\texcludesFile = {}\n", ignore.display()),
            )
            .unwrap();
            std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();
            gitdir
        };
        let gd_a = make_repo("repo-a", &ignore_a);
        let gd_b = make_repo("repo-b", &ignore_b);
        let wt = base.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let dot_git = wt.join(".git");
        std::fs::write(&dot_git, format!("gitdir: {}\n", gd_a.display())).unwrap();
        let cache: GlobalPrintCache = Mutex::new(None);
        let key = (wt.clone(), 0);
        let now_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i64
            + 60_000_000_000;
        let raced = stamp_memoised_at(&cache, key.clone(), now_ns, || {
            global_git_print_inner_with_hook(Some(&wt), &env, || {
                std::fs::remove_file(&dot_git).unwrap();
                std::fs::write(&dot_git, format!("gitdir: {}\n", gd_b.display())).unwrap();
            })
        });
        assert_eq!(raced, None, "discovery changed during the config read");
        assert!(
            cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_none_or(|memo| !memo.contains_key(&key)),
            "the raced result was not cached"
        );
        let fresh = global_git_print_inner(Some(&wt), &env).map(|(hash, _)| hash);
        assert!(fresh.is_some(), "the retargeted repository is readable");
    }
}
