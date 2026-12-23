//! SSH client-file and identity plumbing for sandboxes.
//!
//! Two problems keep ssh-based git from working inside a sandbox on
//! NixOS/home-manager hosts, and both are solved here on the (unsandboxed)
//! host side:
//!
//! 1. **Config ownership.** ssh refuses a config file — or any file it
//!    `Include`s — unless it is owned by the invoking user or root. Under
//!    unprivileged bwrap the whole nix store (where home-manager keeps
//!    `~/.ssh/config` and its includes) is owned by `nobody` (the
//!    user-namespace overflow uid), so ssh rejects it with "Bad owner or
//!    permissions". [`prepare_ssh_config`] flattens top-level includes into
//!    a single user-owned `0600` file under the state dir. Configs with a
//!    conditional include are declined because flattening would change its
//!    scope. Git-only fallbacks point sandboxed git at it via
//!    `GIT_SSH_COMMAND='ssh -F <file>'`. Standard (read-only root) bwrap
//!    launches instead bind the complete securely published snapshot from
//!    [`prepare_ssh_dir_at`] over `~/.ssh`. A file-only bind cannot replace a
//!    symlinked `~/.ssh/config`: bwrap follows the symlink onto the read-only
//!    store and fails with "Can't create file".
//!
//! 2. **Dangling identity keys.** Secret managers (agenix, sops-nix) keep
//!    private keys on a tmpfs outside `$HOME` — e.g. `~/.ssh/id_rsa` is a
//!    symlink to `/run/agenix/<name>` — and we deliberately do NOT bind those
//!    secret trees wholesale into the sandbox. [`identity_mounts`] enumerates
//!    the identity files a sandboxed ssh would actually use, resolves each
//!    symlink chain, and returns a read-only [`Mount`] for just the referenced
//!    key files at their symlink-target paths, so the `$HOME`-mounted symlinks
//!    resolve inside the sandbox without exposing any other secret.

use crate::fsperm::ensure_private_dir_beneath;
use crate::sandbox::Mount;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static SSH_SNAPSHOT_ID: AtomicU64 = AtomicU64::new(0);

/// Materialize a flattened, user-owned copy of `~/.ssh/config` under the
/// state dir. Returns its path (which is also its in-sandbox path, since it
/// lives under the rw-bound `$HOME`), or `None` if there is no usable
/// `~/.ssh/config`.
pub fn prepare_ssh_config() -> Option<String> {
    let home = std::env::var("HOME").ok().filter(|h| !h.is_empty())?;
    let state = std::env::var("XDG_STATE_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(&home).join(".local/state"));
    prepare_ssh_config_at(Path::new(&home), &state)
}

/// Host-environment wrapper for [`prepare_ssh_dir_at`].
pub fn prepare_ssh_dir() -> Option<PathBuf> {
    prepare_ssh_dir_for_mounts(&[])
}

/// Host-environment wrapper that stages target placeholders for mounts under
/// `~/.ssh`, so explicit bwrap binds can follow the read-only directory bind.
pub fn prepare_ssh_dir_for_mounts(mounts: &[Mount]) -> Option<PathBuf> {
    let home = std::env::var("HOME").ok().filter(|h| !h.is_empty())?;
    let state = std::env::var("XDG_STATE_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(&home).join(".local/state"));
    prepare_ssh_dir_at_with_mounts(Path::new(&home), &state, mounts)
}

/// Testable core of [`prepare_ssh_config`]: explicit home and state dirs.
pub fn prepare_ssh_config_at(home: &Path, state: &Path) -> Option<String> {
    let flattened = flattened_config(home)?;
    std::fs::create_dir_all(state).ok()?;
    let dir = ensure_private_dir_beneath(state, Path::new("thegn/sandbox")).ok()?;
    let out = dir
        .write_owner_only_atomic("ssh_config", flattened.as_bytes())
        .ok()?;
    Some(out.to_string_lossy().into_owned())
}

/// Materialize SSH config, known_hosts, public identities and configured
/// certificates in a private snapshot for a standard bwrap `.ssh` bind.
/// Private keys are never copied; authentication continues through the
/// forwarded agent socket.
pub fn prepare_ssh_dir_at(home: &Path, state: &Path) -> Option<PathBuf> {
    prepare_ssh_dir_at_with_mounts(home, state, &[])
}

fn prepare_ssh_dir_at_with_mounts(home: &Path, state: &Path, mounts: &[Mount]) -> Option<PathBuf> {
    let flattened = flattened_config(home)?;
    let ssh_dir = home.join(".ssh");
    let mut files = std::collections::BTreeMap::new();
    let mut directories = Vec::new();
    files.insert(PathBuf::from("config"), flattened.into_bytes());

    let known_hosts = ssh_dir.join("known_hosts");
    if known_hosts.is_file() {
        files.insert(
            PathBuf::from("known_hosts"),
            std::fs::read(known_hosts).ok()?,
        );
    }
    // Preserve public identities and certificates that OpenSSH may need for
    // IdentitiesOnly selection. Private key files are never copied.
    if let Ok(entries) = std::fs::read_dir(&ssh_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".pub") && entry.path().is_file() {
                files.insert(PathBuf::from(name), std::fs::read(entry.path()).ok()?);
            }
        }
    }
    let config = String::from_utf8(files.get(Path::new("config"))?.clone()).ok()?;
    for identity in config_identity_paths(&config, home) {
        if ssh_relative_file(&identity, &ssh_dir).is_some()
            && identity.extension().is_some_and(|ext| ext == "pub")
            && identity.is_file()
        {
            files.insert(
                ssh_relative_file(&identity, &ssh_dir)?,
                std::fs::read(identity).ok()?,
            );
        }
    }
    for certificate in config_certificate_paths(&config, home) {
        if let Some(relative) = ssh_relative_file(&certificate, &ssh_dir)
            && certificate.is_file()
        {
            files.insert(relative, std::fs::read(certificate).ok()?);
        }
    }
    for mount in mounts {
        let dest = Path::new(&mount.dest);
        if let Some(relative) = ssh_relative_file(dest, &ssh_dir)
            && let Ok(metadata) = std::fs::metadata(&mount.host)
        {
            if metadata.is_dir() {
                directories.push(relative);
            } else {
                files.entry(relative).or_insert_with(Vec::new);
            }
        }
    }

    // A `.pub`, certificate or known_hosts path may be a symlink to a private
    // key (one a sandbox could plant even when the key itself is hidden from
    // it). Never publish key material into the snapshot.
    files.retain(|relative, bytes| {
        relative == Path::new("config") || !looks_like_private_key(bytes)
    });

    std::fs::create_dir_all(state).ok()?;
    let tick = SSH_SNAPSHOT_ID.fetch_add(1, Ordering::Relaxed);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    let snapshot = PathBuf::from(format!(
        "thegn/sandbox/ssh-{}-{nonce:x}-{tick:x}",
        std::process::id()
    ));
    let dir = crate::fsperm::ensure_private_dir_beneath(state, &snapshot).ok()?;
    if std::fs::read_dir(dir.path()).ok()?.next().is_some() {
        return None;
    }
    for (relative, bytes) in files {
        let name = relative.file_name().and_then(|name| name.to_str())?;
        if let Some(parent) = relative
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            let nested =
                crate::fsperm::ensure_private_dir_beneath(state, &snapshot.join(parent)).ok()?;
            nested.write_owner_only_atomic(name, &bytes).ok()?;
        } else {
            dir.write_owner_only_atomic(name, &bytes).ok()?;
        }
    }
    directories.sort();
    directories.dedup();
    for relative in directories {
        crate::fsperm::ensure_private_dir_beneath(state, &snapshot.join(relative)).ok()?;
    }
    Some(dir.path().to_path_buf())
}

/// Whether `bytes` carry private key material in a format OpenSSH, OpenSSL
/// or PuTTY writes.
fn looks_like_private_key(bytes: &[u8]) -> bool {
    const MARKERS: [&[u8]; 2] = [b"PRIVATE KEY-----", b"PuTTY-User-Key-File-"];
    MARKERS
        .iter()
        .any(|marker| bytes.windows(marker.len()).any(|window| window == *marker))
}

/// Read `<home>/.ssh/config` and inline its `Include` directives.
fn flattened_config(home: &Path) -> Option<String> {
    let ssh_dir = home.join(".ssh");
    let content = std::fs::read_to_string(ssh_dir.join("config")).ok()?;
    let home_s = home.to_string_lossy().into_owned();
    let flattened =
        flatten_ssh_config(&content, &|tok| read_ssh_include(&ssh_dir, &home_s, tok), 0);
    if flattened.is_none() {
        tracing::warn!(target: "thegn::sandbox", "could not safely flatten ssh config includes");
    }
    flattened
}

/// Read-only mounts for identity keys whose symlink chains leave the paths
/// already reachable inside the sandbox (`covered_dests`: every mount dest
/// plus any backend-hardcoded binds; `"/"` covers everything).
pub fn identity_mounts(covered_dests: &[String]) -> Vec<Mount> {
    match std::env::var("HOME").ok().filter(|h| !h.is_empty()) {
        Some(home) => identity_mounts_at(Path::new(&home), covered_dests),
        None => Vec::new(),
    }
}

/// Testable core of [`identity_mounts`]: explicit home dir.
pub fn identity_mounts_at(home: &Path, covered: &[String]) -> Vec<Mount> {
    identity_mounts_at_with(home, covered, &canonicalize_path)
}

fn canonicalize_path(path: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(path)
}

fn identity_mounts_at_with(
    home: &Path,
    covered: &[String],
    canonicalize: &Canonicalize<'_>,
) -> Vec<Mount> {
    let original = std::fs::read_to_string(home.join(".ssh/config")).ok();
    let flattened = flattened_config(home);
    let config = flattened.as_deref().or(original.as_deref());
    // Resolve each covered prefix lazily and at most once, only when a
    // symlink hop consults it.
    let mut covered = CoveredRoots::new(covered, canonicalize);
    let mut out: Vec<Mount> = Vec::new();
    for cand in identity_candidates(home, config) {
        if let Some((dest, host)) = out_of_tree_target_in(&cand, &mut covered)
            && !out.iter().any(|m| m.dest == dest)
        {
            out.push(Mount {
                host,
                dest,
                ro: true,
                cache: false,
            });
        }
    }
    out
}

/// The identity files a sandboxed ssh would use: every `~/.ssh/id_*` entry
/// (default key names, including `.pub` companions) plus any
/// `IdentityFile`/`CertificateFile` paths named in the flattened config.
fn identity_candidates(home: &Path, flattened: Option<&str>) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(home.join(".ssh")) {
        let mut names: Vec<PathBuf> = rd
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("id_"))
            .map(|e| e.path())
            .collect();
        names.sort();
        v.extend(names);
    }
    if let Some(cfg) = flattened {
        for p in config_identity_paths(cfg, home) {
            if !v.contains(&p) {
                v.push(p);
            }
        }
    }
    v
}

/// `IdentityFile`/`CertificateFile` values from a flattened ssh config.
/// Handles `~/` and absolute paths and the `%d` (home) token; values using
/// other `%` tokens or relative paths are skipped (ssh resolves those at
/// connect time and we cannot know the expansion here).
fn config_identity_paths(flattened: &str, home: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for line in flattened.lines() {
        let t = line.trim_start();
        if t.starts_with('#') {
            continue;
        }
        let Some((key, val)) = split_keyword(t) else {
            continue;
        };
        if !key.eq_ignore_ascii_case("identityfile") && !key.eq_ignore_ascii_case("certificatefile")
        {
            continue;
        }
        let val = val.trim().trim_matches('"');
        let path = if let Some(rest) = val.strip_prefix("~/") {
            home.join(rest)
        } else if let Some(rest) = val.strip_prefix("%d/") {
            home.join(rest)
        } else if val.starts_with('/') {
            PathBuf::from(val)
        } else {
            continue;
        };
        if path.to_string_lossy().contains('%') {
            continue;
        }
        if !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

/// `CertificateFile` values from a flattened config, limited to paths beneath
/// `~/.ssh` because the staged directory bind cannot expose other locations.
fn config_certificate_paths(flattened: &str, home: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for line in flattened.lines() {
        let t = line.trim_start();
        if t.starts_with('#') {
            continue;
        }
        let Some((key, value)) = split_keyword(t) else {
            continue;
        };
        if !key.eq_ignore_ascii_case("certificatefile") {
            continue;
        }
        let value = value.trim().trim_matches('"');
        let path = if let Some(rest) = value.strip_prefix("~/") {
            home.join(rest)
        } else if let Some(rest) = value.strip_prefix("%d/") {
            home.join(rest)
        } else if value.starts_with('/') {
            PathBuf::from(value)
        } else {
            continue;
        };
        if !path.to_string_lossy().contains('%') && !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

fn ssh_relative_file(path: &Path, ssh_dir: &Path) -> Option<PathBuf> {
    use std::path::Component;

    let relative = path.strip_prefix(ssh_dir).ok()?;
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return None;
    }
    Some(relative.to_path_buf())
}

/// Walk the symlink chain from `link`. Hops whose targets stay inside a
/// `covered` prefix keep walking (they will resolve inside the sandbox); the
/// first hop that leaves every covered prefix yields
/// `(dest = that as-referenced path, host = canonicalized final target)`.
/// Returns `None` for non-symlinks, dangling or cyclic chains, chains that
/// resolve entirely inside covered prefixes, or final targets that are not
/// regular files. `covered` resolves its prefixes lazily and memoizes them.
fn out_of_tree_target_in(
    link: &Path,
    covered: &mut CoveredRoots<'_, '_>,
) -> Option<(String, String)> {
    let mut cur = link.to_path_buf();
    for _ in 0..16 {
        // Not a symlink: a regular covered file (or a dangling path) — either
        // way there is nothing to mount.
        let target = std::fs::read_link(&cur).ok()?;
        let referenced = if target.is_absolute() {
            target
        } else {
            cur.parent()?.join(target)
        };
        // Canonicalize its parent so symlinked directory components are
        // resolved before `..`, without following a symlink at the final
        // component. Retain the spelling ssh follows for later hops and the
        // mount destination.
        let resolved = std::fs::canonicalize(referenced.parent()?)
            .ok()?
            .join(referenced.file_name()?);
        if covered.is_covered_resolved(&referenced, &resolved) {
            cur = referenced;
            continue;
        }
        let host = std::fs::canonicalize(&referenced).ok()?;
        if !host.is_file() {
            return None;
        }
        return Some((
            referenced.to_string_lossy().into_owned(),
            host.to_string_lossy().into_owned(),
        ));
    }
    None // hop cap: symlink cycle
}

/// Split one (left-trimmed) ssh_config line into keyword and argument text.
/// ssh_config(5) separates them by whitespace, or by optional whitespace and
/// exactly one `=` (`Key value`, `Key=value`, `Key = value`).
fn split_keyword(line: &str) -> Option<(&str, &str)> {
    let end = line.find(|c: char| c.is_whitespace() || c == '=')?;
    let (key, rest) = line.split_at(end);
    if key.is_empty() {
        return None;
    }
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('=').unwrap_or(rest).trim_start();
    Some((key, rest))
}

/// Test shorthand: `out_of_tree_target_in` over unresolved prefixes.
#[cfg(all(test, unix))]
fn out_of_tree_target(link: &Path, covered: &[String]) -> Option<(String, String)> {
    let mut roots = CoveredRoots::new(covered, &canonicalize_path);
    out_of_tree_target_in(link, &mut roots)
}

type Canonicalize<'c> = dyn Fn(&Path) -> std::io::Result<PathBuf> + 'c;

/// Covered prefixes for one identity scan, each canonicalized lazily on first
/// consultation and memoized (including a failed canonicalization).
struct CoveredRoots<'a, 'c> {
    paths: &'a [String],
    resolved: Vec<Option<Option<PathBuf>>>,
    canonicalize: &'c Canonicalize<'c>,
}

impl<'a, 'c> CoveredRoots<'a, 'c> {
    fn new(paths: &'a [String], canonicalize: &'c Canonicalize<'c>) -> Self {
        Self {
            paths,
            resolved: vec![None; paths.len()],
            canonicalize,
        }
    }

    /// True when `resolved` lies under a covered prefix or, for a prefix that
    /// cannot be canonicalized, `referenced` matches it by spelling. Prefixes
    /// are checked in order and stop at the first match.
    fn is_covered_resolved(&mut self, referenced: &Path, resolved: &Path) -> bool {
        for i in 0..self.paths.len() {
            if self.resolved[i].is_none() {
                let canonical = (self.canonicalize)(Path::new(&self.paths[i])).ok();
                self.resolved[i] = Some(canonical);
            }
            let matched = match &self.resolved[i] {
                Some(Some(canonical)) => resolved.starts_with(canonical),
                _ => referenced.starts_with(Path::new(&self.paths[i])),
            };
            if matched {
                return true;
            }
        }
        false
    }
}

/// True when `path` is a connectable unix socket. Used to drop a dead
/// `SSH_AUTH_SOCK` from the sandbox env instead of forwarding a socket path
/// every ssh connection would fail to reach (`AddKeysToAgent` noise).
#[cfg(unix)]
pub fn unix_socket_alive(path: &str) -> bool {
    std::os::unix::net::UnixStream::connect(path).is_ok()
}

#[cfg(not(unix))]
pub fn unix_socket_alive(_path: &str) -> bool {
    true // no cheap probe off-unix; keep the passthrough
}

/// Read the contents of every file an ssh `Include` token expands to (host
/// side), honoring `~`, absolute paths, paths relative to `~/.ssh`, and simple
/// `*`/`?` globs.
fn read_ssh_include(ssh_dir: &Path, home: &str, token: &str) -> Vec<String> {
    let path = if let Some(rest) = token.strip_prefix("~/") {
        Path::new(home).join(rest)
    } else if token.starts_with('/') {
        PathBuf::from(token)
    } else {
        ssh_dir.join(token)
    };
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();
    if name.contains('*') || name.contains('?') {
        let parent = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| ssh_dir.to_path_buf());
        let mut paths: Vec<PathBuf> = std::fs::read_dir(&parent)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| {
                let entry = e.file_name();
                let entry = entry.to_string_lossy();
                // glob(3), which ssh uses, never matches a leading `.` with a
                // wildcard: hidden files are only included when named so.
                (!entry.starts_with('.') || name.starts_with('.')) && wildcard_match(&name, &entry)
            })
            .map(|e| e.path())
            .collect();
        paths.sort();
        paths
            .iter()
            .filter_map(|p| std::fs::read_to_string(p).ok())
            .collect()
    } else {
        std::fs::read_to_string(&path).ok().into_iter().collect()
    }
}

/// Inline ssh `Include` directives so the output is a single self-contained
/// config. `read` returns the contents of every file an include token expands
/// to. Scoped includes and excessive recursive expansion fail closed.
fn flatten_ssh_config(
    content: &str,
    read: &dyn Fn(&str) -> Vec<String>,
    depth: u8,
) -> Option<String> {
    flatten_ssh_config_inner(content, read, depth)
}

fn flatten_ssh_config_inner(
    content: &str,
    read: &dyn Fn(&str) -> Vec<String>,
    depth: u8,
) -> Option<String> {
    let mut out = String::new();
    let mut conditional = false;
    for line in content.lines() {
        let parsed = split_keyword(line.trim_start());
        if parsed.is_some_and(|(key, _)| {
            key.eq_ignore_ascii_case("host") || key.eq_ignore_ascii_case("match")
        }) {
            conditional = true;
        }
        let include_args = parsed
            .filter(|(key, _)| key.eq_ignore_ascii_case("include"))
            .map(|(_, args)| args.trim());
        if let Some(args) = include_args {
            if conditional {
                return None;
            }
            if depth >= 16 {
                return None;
            }
            let Some(tokens) = parse_include_args(args) else {
                // Preserve syntax we cannot safely tokenize for OpenSSH.
                out.push_str(line);
                out.push('\n');
                continue;
            };
            writeln!(out, "# thegn: inlined `Include {args}`")
                .expect("writing to String cannot fail");
            for token in tokens {
                for body in read(&token) {
                    out.push_str(&flatten_ssh_config_inner(&body, read, depth + 1)?);
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                    // OpenSSH restores the enclosing scope after each
                    // included file, including individual glob matches.
                    out.push_str("Host *\n");
                }
            }
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    Some(out)
}

/// Parse whitespace-separated ssh_config include arguments, respecting
/// double-quoted paths (which may contain spaces). Return `None` for malformed
/// quoting so OpenSSH can parse the original directive itself.
fn parse_include_args(args: &str) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut token = String::new();
    let mut quoted = false;
    let mut escaped = false;
    for ch in args.chars() {
        if escaped {
            token.push(ch);
            escaped = false;
        } else if ch == '\\' && quoted {
            escaped = true;
        } else if ch == '"' {
            quoted = !quoted;
        } else if ch.is_whitespace() && !quoted {
            if !token.is_empty() {
                tokens.push(std::mem::take(&mut token));
            }
        } else {
            token.push(ch);
        }
    }
    if quoted || escaped {
        return None;
    }
    if !token.is_empty() {
        tokens.push(token);
    }
    Some(tokens)
}

/// Minimal shell-style glob matcher supporting `*` and `?` (no char classes),
/// byte-wise. Greedy with a single backtrack point, so it runs in
/// O(pattern × name) time however many `*` the pattern holds.
fn wildcard_match(pat: &str, name: &str) -> bool {
    let (p, n) = (pat.as_bytes(), name.as_bytes());
    let (mut pi, mut ni) = (0, 0);
    // The most recent `*` and the name position it is currently matched up to.
    let mut star: Option<(usize, usize)> = None;
    while ni < n.len() {
        match p.get(pi) {
            Some(b'*') => {
                star = Some((pi, ni));
                pi += 1;
            }
            Some(&c) if c == b'?' || c == n[ni] => {
                pi += 1;
                ni += 1;
            }
            _ => match star {
                Some((sp, sn)) => {
                    star = Some((sp, sn + 1));
                    pi = sp + 1;
                    ni = sn + 1;
                }
                None => return false,
            },
        }
    }
    p[pi..].iter().all(|&c| c == b'*')
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    /// Fresh scratch dir per test (house pattern: no tempfile dev-dep).
    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tg-sshcreds-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn s(p: &Path) -> String {
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn flatten_ssh_inlines_includes_and_guards() {
        let read = |tok: &str| -> Vec<String> {
            match tok {
                "inc" => vec!["Host foo\n  User bar\n".to_string()],
                "multi" => vec!["A\n".to_string(), "B\n".to_string()],
                _ => vec![],
            }
        };
        let out =
            flatten_ssh_config("Include inc\nHost *\n  AddKeysToAgent yes\n", &read, 0).unwrap();
        assert!(out.contains("AddKeysToAgent yes"));
        assert!(out.contains("Host foo") && out.contains("User bar"));
        // No live (non-comment) Include directive should remain.
        assert!(!out.lines().any(|l| {
            let t = l.trim_start();
            !t.starts_with('#')
                && t.get(..8)
                    .is_some_and(|h| h.eq_ignore_ascii_case("include "))
        }));
        // Multiple expansions of one token are concatenated.
        let multi = flatten_ssh_config("Include multi\n", &read, 0).unwrap();
        assert!(multi.contains("A") && multi.contains("B"));
        // Unknown include leaves only the marker comment (no panic).
        assert!(
            flatten_ssh_config("Include missing\n", &read, 0)
                .unwrap()
                .contains("inlined")
        );
    }

    #[test]
    fn flatten_ssh_ignores_include_substrings() {
        let read = |_: &str| Vec::new();
        let out = flatten_ssh_config("  IncludeFoo bar\n  Includes x\n", &read, 0).unwrap();
        assert!(out.contains("IncludeFoo bar"));
        assert!(out.contains("Includes x"));
    }

    #[test]
    fn wildcard_match_handles_star_and_question() {
        assert!(wildcard_match("*.conf", "a.conf"));
        assert!(wildcard_match("h?st", "host"));
        assert!(wildcard_match("*", "anything"));
        assert!(!wildcard_match("*.conf", "a.txt"));
        assert!(!wildcard_match("h?st", "ht"));
    }

    #[test]
    fn wildcard_match_backtracks_correctly() {
        for (pat, name, want) in [
            ("", "", true),
            ("", "a", false),
            ("*", "", true),
            ("**", "ab", true),
            ("a*", "a", true),
            ("*a", "ba", true),
            ("*a", "ab", false),
            ("a*b*c", "aXbYbZc", true),
            ("a*b*c", "aXbYbZ", false),
            ("*.conf", "a.conf.conf", true),
            ("*.conf", "a.conf.bak", false),
            ("?*?", "ab", true),
            ("?*?", "a", false),
            ("*ab", "aab", true),
            ("x*?y", "xy", false),
            ("x*?y", "xzy", true),
        ] {
            assert_eq!(wildcard_match(pat, name), want, "{pat:?} vs {name:?}");
        }
    }

    /// A many-star `Include` glob against a long file name finishes at once.
    /// The old recursive matcher tried every split of the name between the
    /// stars, about C(64, 11) attempts here, and never returned.
    #[test]
    fn wildcard_match_is_not_exponential_in_stars() {
        let name = "a".repeat(64);
        let pat = format!("{}b", "*a".repeat(11));
        let started = std::time::Instant::now();
        assert!(!wildcard_match(&pat, &name));
        assert!(wildcard_match(&format!("{}*", "*a".repeat(11)), &name));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn read_ssh_include_expands_tilde_relative_and_globs() {
        let root = scratch("include");
        let home = root.join("home");
        let ssh = home.join(".ssh");
        fs::create_dir_all(&ssh).unwrap();
        fs::write(ssh.join("rel"), "REL\n").unwrap();
        fs::write(home.join("tilde"), "TILDE\n").unwrap();
        fs::write(ssh.join("a.conf"), "GA\n").unwrap();
        fs::write(ssh.join("b.conf"), "GB\n").unwrap();
        let home_s = s(&home);
        assert_eq!(read_ssh_include(&ssh, &home_s, "rel"), vec!["REL\n"]);
        assert_eq!(read_ssh_include(&ssh, &home_s, "~/tilde"), vec!["TILDE\n"]);
        assert_eq!(
            read_ssh_include(&ssh, &home_s, &s(&ssh.join("rel"))),
            vec!["REL\n"]
        );
        assert_eq!(
            read_ssh_include(&ssh, &home_s, "*.conf"),
            vec!["GA\n", "GB\n"]
        );
        assert!(read_ssh_include(&ssh, &home_s, "missing").is_empty());
    }

    #[test]
    fn read_ssh_include_globs_skip_hidden_files_like_ssh() {
        let root = scratch("include-hidden");
        let ssh = root.join("home/.ssh");
        fs::create_dir_all(ssh.join("config.d")).unwrap();
        fs::write(ssh.join("config.d/work"), "WORK\n").unwrap();
        fs::write(ssh.join("config.d/.disabled"), "HIDDEN\n").unwrap();
        let home_s = s(&root.join("home"));
        assert_eq!(
            read_ssh_include(&ssh, &home_s, "config.d/*"),
            vec!["WORK\n"]
        );
        // A pattern that names the leading dot still reaches hidden files.
        assert_eq!(
            read_ssh_include(&ssh, &home_s, "config.d/.*"),
            vec!["HIDDEN\n"]
        );
    }

    #[test]
    fn flatten_ssh_inlines_include_written_with_equals() {
        let read = |tok: &str| -> Vec<String> {
            match tok {
                "inc" => vec!["Host foo\n".to_string()],
                _ => vec![],
            }
        };
        for form in ["Include=inc\n", "Include = inc\n", "  include =inc\n"] {
            let out = flatten_ssh_config(form, &read, 0).unwrap();
            assert!(out.contains("Host foo"), "{form:?} → {out:?}");
            assert!(
                out.lines().all(|l| l.trim_start().starts_with('#')
                    || !l.trim_start().to_ascii_lowercase().starts_with("include")),
                "{form:?} left a live Include: {out:?}"
            );
        }
    }

    #[test]
    fn flatten_ssh_preserves_quoted_include_paths() {
        let seen = std::cell::RefCell::new(Vec::new());
        let out = flatten_ssh_config(
            "Include=\"config.d/team keys.conf\"\n",
            &|tok| {
                seen.borrow_mut().push(tok.to_string());
                vec!["Host team\n  User alice\n".to_string()]
            },
            0,
        )
        .unwrap();
        assert_eq!(*seen.borrow(), vec!["config.d/team keys.conf"]);
        assert!(out.contains("Host team") && out.contains("User alice"));
    }

    #[test]
    fn flatten_ssh_refuses_conditional_includes() {
        let out = flatten_ssh_config(
            "Host a\nInclude=extra\nPort 2222\n",
            &|_| vec!["Host *\nUser included\n".to_string()],
            0,
        );
        assert!(out.is_none());
    }

    #[test]
    fn flatten_ssh_restores_top_level_scope_after_included_host_blocks() {
        let out = flatten_ssh_config(
            "Include extra\nPort 2222\n",
            &|_| {
                vec![
                    "Host a\nUser alice\n".to_string(),
                    "Host b\nUser bob\n".to_string(),
                ]
            },
            0,
        )
        .unwrap();
        let resets: Vec<usize> = out
            .match_indices("Host *")
            .map(|(index, _)| index)
            .collect();
        let port = out.find("Port 2222").unwrap();
        assert_eq!(resets.len(), 2, "each glob match restores scope: {out:?}");
        assert!(
            resets[1] < port,
            "top-level directive remained scoped: {out:?}"
        );
    }

    #[test]
    fn flatten_ssh_bounds_self_referential_include_globs() {
        let reads = std::cell::Cell::new(0usize);
        let flattened = flatten_ssh_config(
            "Include *\n",
            &|_| {
                reads.set(reads.get() + 1);
                vec!["Include *\n".to_string()]
            },
            0,
        );
        assert!(flattened.is_none());
        assert!(reads.get() <= 16);
    }

    #[test]
    fn flatten_ssh_stops_sibling_glob_branches_after_depth_overflow() {
        let sibling_reads = std::cell::Cell::new(0usize);
        let flattened = flatten_ssh_config(
            "Include multi sibling\n",
            &|token| match token {
                "multi" => vec![
                    "Include recurse\n".to_string(),
                    "Include leaf\n".to_string(),
                ],
                "recurse" => vec!["Include recurse\n".to_string()],
                "sibling" | "leaf" => {
                    sibling_reads.set(sibling_reads.get() + 1);
                    vec!["User unexpected\n".to_string()]
                }
                _ => Vec::new(),
            },
            0,
        );
        assert!(flattened.is_none());
        assert_eq!(sibling_reads.get(), 0);
    }

    #[test]
    fn flatten_ssh_accepts_more_than_256_nonrecursive_include_bodies() {
        let flattened = flatten_ssh_config(
            "Include many\n",
            &|_| (0..257).map(|n| format!("User user{n}\n")).collect(),
            0,
        );
        assert!(flattened.is_some());
    }

    #[test]
    fn config_identity_paths_accepts_equals_separator() {
        let home = PathBuf::from("/home/build-host-1");
        let cfg = "IdentityFile = ~/.ssh/eq_spaced\n\
                   IdentityFile=~/.ssh/eq_tight\n\
                   CertificateFile\t=\t/abs/cert\n";
        assert_eq!(
            config_identity_paths(cfg, &home),
            vec![
                home.join(".ssh/eq_spaced"),
                home.join(".ssh/eq_tight"),
                PathBuf::from("/abs/cert"),
            ]
        );
    }

    #[test]
    fn config_certificate_paths_accepts_spaced_equals_separator() {
        let home = PathBuf::from("/home/build-host-1");
        let cfg = "CertificateFile = ~/.ssh/certs/spaced\n\
                   CertificateFile\t=\t%d/.ssh/certs/tabbed\n\
                   CertificateFile=~/.ssh/certs/tight\n\
                   CertificateFile ~/.ssh/certs/plain\n";
        assert_eq!(
            config_certificate_paths(cfg, &home),
            vec![
                home.join(".ssh/certs/spaced"),
                home.join(".ssh/certs/tabbed"),
                home.join(".ssh/certs/tight"),
                home.join(".ssh/certs/plain"),
            ]
        );
    }

    #[test]
    fn prepare_ssh_dir_stages_a_certificate_named_with_spaced_equals() {
        let root = scratch("prepare-ssh-dir-cert-equals");
        let home = root.join("home");
        let ssh = home.join(".ssh");
        fs::create_dir_all(ssh.join("certs")).unwrap();
        fs::write(
            ssh.join("config"),
            "Host build-host\n  CertificateFile = ~/.ssh/certs/build-cert\n",
        )
        .unwrap();
        fs::write(
            ssh.join("certs/build-cert"),
            "ssh-ed25519-cert-v01@openssh.com certificate\n",
        )
        .unwrap();

        let staged = prepare_ssh_dir_at(&home, &root.join("state")).unwrap();
        assert_eq!(
            fs::read_to_string(staged.join("certs/build-cert")).unwrap(),
            "ssh-ed25519-cert-v01@openssh.com certificate\n"
        );
    }

    #[test]
    fn prepare_ssh_config_writes_flattened_0600() {
        let root = scratch("prepare");
        let home = root.join("home");
        let ssh = home.join(".ssh");
        fs::create_dir_all(&ssh).unwrap();
        fs::write(
            ssh.join("config"),
            "Include extra\nHost *\n  AddKeysToAgent yes\n",
        )
        .unwrap();
        fs::write(ssh.join("extra"), "Host pantheon\n  User dev\n").unwrap();
        let state = root.join("state");
        let out = prepare_ssh_config_at(&home, &state).unwrap();
        let body = fs::read_to_string(&out).unwrap();
        assert!(body.contains("Host pantheon"));
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&out).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        fs::write(ssh.join("config"), "Host a\nInclude extra\nUser alice\n").unwrap();
        assert!(prepare_ssh_config_at(&home, &state).is_none());
        // No ~/.ssh/config at all → None.
        assert!(prepare_ssh_config_at(&root.join("nohome"), &state).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn prepare_ssh_dir_stages_client_files_with_private_modes() {
        use std::os::unix::fs::PermissionsExt;

        let root = scratch("prepare-ssh-dir");
        let home = root.join("home");
        let ssh = home.join(".ssh");
        fs::create_dir_all(&ssh).unwrap();
        fs::write(
            ssh.join("config"),
            "Host build-host\n  User build\n  IdentitiesOnly yes\n  IdentityFile ~/.ssh/build.pub\n  CertificateFile ~/.ssh/certs/build-cert\n",
        )
        .unwrap();
        fs::write(ssh.join("known_hosts"), "build-host ssh-ed25519 key\n").unwrap();
        fs::write(ssh.join("id_ed25519"), "private key").unwrap();
        fs::write(ssh.join("build.pub"), "ssh-ed25519 public-key\n").unwrap();
        fs::create_dir_all(ssh.join("certs")).unwrap();
        fs::write(
            ssh.join("certs/build-cert"),
            "ssh-ed25519-cert-v01@openssh.com certificate\n",
        )
        .unwrap();

        let staged = prepare_ssh_dir_at(&home, &root.join("state")).unwrap();
        assert_eq!(fs::read_dir(&staged).unwrap().count(), 4);
        for (path, mode) in [
            (staged.clone(), 0o700),
            (staged.join("config"), 0o600),
            (staged.join("known_hosts"), 0o600),
            (staged.join("build.pub"), 0o600),
            (staged.join("certs"), 0o700),
            (staged.join("certs/build-cert"), 0o600),
        ] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                mode
            );
        }
        assert_eq!(
            fs::read_to_string(staged.join("build.pub")).unwrap(),
            "ssh-ed25519 public-key\n"
        );
        assert_eq!(
            fs::read_to_string(staged.join("certs/build-cert")).unwrap(),
            "ssh-ed25519-cert-v01@openssh.com certificate\n"
        );
        assert!(!staged.join("id_ed25519").exists());
    }

    #[cfg(unix)]
    #[test]
    fn ssh_snapshot_never_copies_a_private_key_behind_a_public_name() {
        let root = scratch("ssh-snapshot-private-key");
        let home = root.join("home");
        let ssh = home.join(".ssh");
        fs::create_dir_all(ssh.join("certs")).unwrap();
        fs::write(
            ssh.join("config"),
            "Host *\n  IdentityFile ~/.ssh/planted.pub\n  CertificateFile ~/.ssh/certs/cert\n",
        )
        .unwrap();
        let armor = ["-----BEGIN OPENSSH ", "PRIVATE", " KEY-----\nsecret\n"].concat();
        fs::write(ssh.join("id_ed25519"), armor).unwrap();
        symlink(ssh.join("id_ed25519"), ssh.join("planted.pub")).unwrap();
        symlink(ssh.join("id_ed25519"), ssh.join("certs/cert")).unwrap();
        symlink(ssh.join("id_ed25519"), ssh.join("known_hosts")).unwrap();
        fs::write(ssh.join("real.pub"), "ssh-ed25519 public-key\n").unwrap();

        let staged = prepare_ssh_dir_at(&home, &root.join("state")).unwrap();
        assert!(!staged.join("planted.pub").exists());
        assert!(!staged.join("certs/cert").exists());
        assert!(!staged.join("known_hosts").exists());
        assert_eq!(
            fs::read_to_string(staged.join("real.pub")).unwrap(),
            "ssh-ed25519 public-key\n"
        );
    }

    #[test]
    fn ssh_snapshot_ignores_preexisting_entries_and_failed_refresh_keeps_old_snapshot() {
        let root = scratch("ssh-snapshot-refresh");
        let home = root.join("home");
        let ssh = home.join(".ssh");
        fs::create_dir_all(&ssh).unwrap();
        fs::write(ssh.join("config"), "Host build-host\n  User build\n").unwrap();
        fs::write(ssh.join("known_hosts"), "build-host ssh-ed25519 key\n").unwrap();

        let state = root.join("state");
        let legacy = state.join("thegn/sandbox/ssh");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("unrelated"), "must not enter the mount").unwrap();
        symlink(root.join("outside"), legacy.join("outside-link")).unwrap();

        let first = prepare_ssh_dir_at(&home, &state).unwrap();
        assert_ne!(first, legacy);
        assert!(!first.join("unrelated").exists());
        assert!(!first.join("outside-link").exists());
        assert_eq!(
            fs::read_to_string(first.join("config")).unwrap(),
            "Host build-host\n  User build\n"
        );
        assert_eq!(
            fs::read_to_string(first.join("known_hosts")).unwrap(),
            "build-host ssh-ed25519 key\n"
        );

        fs::remove_file(ssh.join("config")).unwrap();
        symlink(root.join("missing-config"), ssh.join("config")).unwrap();
        assert!(prepare_ssh_dir_at(&home, &state).is_none());
        assert_eq!(
            fs::read_to_string(first.join("config")).unwrap(),
            "Host build-host\n  User build\n"
        );
        assert_eq!(
            fs::read_to_string(first.join("known_hosts")).unwrap(),
            "build-host ssh-ed25519 key\n"
        );
    }

    #[test]
    fn prepare_ssh_config_replaces_hostile_leaf_without_following_it() {
        let root = scratch("prepare-replacement");
        let home = root.join("home");
        let ssh = home.join(".ssh");
        fs::create_dir_all(&ssh).unwrap();
        fs::write(ssh.join("config"), "Host *\nUser safe\n").unwrap();
        let state = root.join("state");
        let sandbox_state = state.join("thegn/sandbox");
        fs::create_dir_all(&sandbox_state).unwrap();
        let victim = root.join("victim");
        fs::write(&victim, "Host *\nProxyCommand unsafe\n").unwrap();
        symlink(&victim, sandbox_state.join("ssh_config")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&sandbox_state, fs::Permissions::from_mode(0o777)).unwrap();

        let out = prepare_ssh_config_at(&home, &state).unwrap();
        assert_eq!(fs::read_to_string(&out).unwrap(), "Host *\nUser safe\n");
        assert_eq!(
            fs::read_to_string(victim).unwrap(),
            "Host *\nProxyCommand unsafe\n"
        );
        assert_eq!(
            fs::metadata(&sandbox_state).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(out).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn config_identity_paths_parses_supported_forms() {
        let root = scratch("cfgpaths");
        let home = root.join("home");
        let cfg = "# IdentityFile ~/.ssh/commented\n\
                   Host *.drush.in\n\
                   \x20 IdentityFile ~/.ssh/pantheon\n\
                   \x20 identityfile /abs/key\n\
                   \x20 CertificateFile %d/.ssh/cert\n\
                   \x20 IdentityFile ~/.ssh/%r-key\n\
                   \x20 IdentityFile relative/key\n\
                   \x20 IdentityFile ~/.ssh/pantheon\n\
                   Host other\n";
        let got = config_identity_paths(cfg, &home);
        assert_eq!(
            got,
            vec![
                home.join(".ssh/pantheon"),
                PathBuf::from("/abs/key"),
                home.join(".ssh/cert"),
            ]
        );
    }

    #[test]
    fn identity_candidates_globs_ids_and_merges_config() {
        let root = scratch("cands");
        let home = root.join("home");
        let ssh = home.join(".ssh");
        fs::create_dir_all(&ssh).unwrap();
        for f in ["id_ed25519", "id_ed25519.pub", "id_rsa", "known_hosts"] {
            fs::write(ssh.join(f), "x").unwrap();
        }
        let cfg = format!(
            "IdentityFile ~/.ssh/pantheon\nIdentityFile {}\n",
            s(&ssh.join("id_rsa")) // duplicate of the glob hit
        );
        let got = identity_candidates(&home, Some(&cfg));
        assert_eq!(
            got,
            vec![
                ssh.join("id_ed25519"),
                ssh.join("id_ed25519.pub"),
                ssh.join("id_rsa"),
                ssh.join("pantheon"),
            ]
        );
        // No .ssh dir: only config-derived candidates.
        assert!(identity_candidates(&root.join("nohome"), None).is_empty());
    }

    #[test]
    fn out_of_tree_target_resolves_agenix_shape() {
        // home/.ssh/id_rsa -> run/agenix/key, run/agenix -> run/agenix.d/1,
        // real file at run/agenix.d/1/key. Covered: home only.
        let root = scratch("agenix");
        let ssh = root.join("home/.ssh");
        let agenix_d = root.join("run/agenix.d/1");
        fs::create_dir_all(&ssh).unwrap();
        fs::create_dir_all(&agenix_d).unwrap();
        fs::write(agenix_d.join("key"), "SECRET").unwrap();
        symlink(root.join("run/agenix.d/1"), root.join("run/agenix")).unwrap();
        symlink(root.join("run/agenix/key"), ssh.join("id_rsa")).unwrap();
        let covered = vec![s(&root.join("home"))];
        let (dest, host) = out_of_tree_target(&ssh.join("id_rsa"), &covered).unwrap();
        // dest is the as-referenced (first out-of-tree) path so the $HOME
        // symlink resolves; host is the fully-resolved real file.
        assert_eq!(dest, s(&root.join("run/agenix/key")));
        assert_eq!(host, s(&fs::canonicalize(agenix_d.join("key")).unwrap()));
    }

    /// `identity_mounts_at` resolves each consulted covered prefix at most
    /// once per scan: repeated across identities and hops, zero times for
    /// regular keys, and never past the first matching prefix.
    #[test]
    fn identity_mounts_resolves_covered_roots_lazily_and_once() {
        use std::cell::Cell;

        let root = scratch("covered-lazy");
        let home = root.join("home");
        let ssh = home.join(".ssh");
        let secrets = home.join("secrets");
        fs::create_dir_all(&ssh).unwrap();
        fs::create_dir_all(&secrets).unwrap();
        fs::write(secrets.join("key2"), "SECRET").unwrap();
        symlink("key2", secrets.join("key")).unwrap();

        let calls = Cell::new(0usize);
        let canonicalize = |path: &Path| {
            calls.set(calls.get() + 1);
            std::fs::canonicalize(path)
        };

        // A regular on-disk key is not a symlink: read_link returns before
        // any covered prefix is consulted.
        fs::write(ssh.join("id_rsa"), "PLAIN").unwrap();
        let covered = vec![s(&home)];
        assert!(identity_mounts_at_with(&home, &covered, &canonicalize).is_empty());
        assert_eq!(calls.get(), 0);

        // Two identities, each with two covered symlink hops, share the one
        // canonicalized root.
        calls.set(0);
        fs::remove_file(ssh.join("id_rsa")).unwrap();
        symlink(Path::new("../secrets/key"), ssh.join("id_rsa")).unwrap();
        symlink(Path::new("../secrets/key"), ssh.join("id_ed25519")).unwrap();
        assert!(identity_mounts_at_with(&home, &covered, &canonicalize).is_empty());
        assert_eq!(calls.get(), 1);

        // The first matching prefix short-circuits: the second, never needed
        // prefix is not canonicalized.
        calls.set(0);
        let short_circuit = vec![s(&home), s(&root.join("unused"))];
        assert!(identity_mounts_at_with(&home, &short_circuit, &canonicalize).is_empty());
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn covered_roots_fall_back_to_spelling_and_memoize_failures() {
        use std::cell::Cell;

        let root = scratch("covered-fallback");
        let missing = root.join("missing");
        let referenced = missing.join("x");
        let resolved = root.join("other/x");
        let calls = Cell::new(0usize);
        let canonicalize = |_path: &Path| -> std::io::Result<PathBuf> {
            calls.set(calls.get() + 1);
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        };
        let covered = vec![s(&missing)];
        let mut roots = CoveredRoots::new(&covered, &canonicalize);
        assert!(roots.is_covered_resolved(&referenced, &resolved));
        // A failed canonicalization is memoized too: no retry on the next hop.
        assert!(roots.is_covered_resolved(&referenced, &resolved));
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn out_of_tree_target_walks_through_covered_hops() {
        // id -> home/secrets/key (covered) -> out/key (uncovered, real).
        let root = scratch("hops");
        let home = root.join("home");
        let ssh = home.join(".ssh");
        let out = root.join("out");
        fs::create_dir_all(&ssh).unwrap();
        fs::create_dir_all(home.join("secrets")).unwrap();
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("key"), "SECRET").unwrap();
        symlink(out.join("key"), home.join("secrets/key")).unwrap();
        // Relative target exercises lexical normalization ("../secrets/key").
        symlink(Path::new("../secrets/key"), ssh.join("id_ed25519")).unwrap();
        let covered = vec![s(&home)];
        let (dest, host) = out_of_tree_target(&ssh.join("id_ed25519"), &covered).unwrap();
        assert_eq!(dest, s(&out.join("key")));
        assert_eq!(host, s(&fs::canonicalize(out.join("key")).unwrap()));
    }

    #[test]
    fn out_of_tree_target_resolves_relative_target_from_real_symlink_parent() {
        let root = scratch("symlink-parent");
        let home = root.join("home");
        let ssh_real = root.join("ssh-real");
        let secrets = root.join("secrets");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&ssh_real).unwrap();
        fs::create_dir_all(&secrets).unwrap();
        fs::write(secrets.join("key"), "SECRET").unwrap();
        symlink(&ssh_real, home.join(".ssh")).unwrap();
        symlink(Path::new("../secrets/key"), ssh_real.join("id_rsa")).unwrap();

        let covered = vec![s(&home)];
        let (dest, host) = out_of_tree_target(&home.join(".ssh/id_rsa"), &covered).unwrap();
        assert_eq!(dest, s(&home.join(".ssh/../secrets/key")));
        assert_eq!(host, s(&fs::canonicalize(secrets.join("key")).unwrap()));
    }

    #[test]
    fn out_of_tree_target_preserves_symlinked_tmp_spelling_for_covered_hops() {
        let root = scratch("symlinked-parent-covered");
        let physical = root.join("physical");
        let alias = root.join("tmp");
        let home = alias.join("home");
        let out = alias.join("outside");
        fs::create_dir_all(physical.join("home/.ssh")).unwrap();
        fs::create_dir_all(physical.join("home/secrets")).unwrap();
        fs::create_dir_all(physical.join("outside")).unwrap();
        symlink(&physical, &alias).unwrap();
        fs::write(out.join("key"), "SECRET").unwrap();
        symlink(out.join("key"), home.join("secrets/key")).unwrap();
        symlink(Path::new("../secrets/key"), home.join(".ssh/id_ed25519")).unwrap();

        let covered = vec![s(&home)];
        let (dest, host) = out_of_tree_target(&home.join(".ssh/id_ed25519"), &covered).unwrap();
        assert_eq!(dest, s(&out.join("key")));
        assert_eq!(
            host,
            s(&fs::canonicalize(physical.join("outside/key")).unwrap())
        );
    }

    #[test]
    fn out_of_tree_target_resolves_dotdot_after_symlinked_directory_components() {
        let root = scratch("symlink-component-dotdot");
        let ssh = root.join("home/.ssh");
        let other = root.join("other");
        fs::create_dir_all(&ssh).unwrap();
        fs::create_dir_all(&other).unwrap();
        fs::write(root.join("key"), "SECRET").unwrap();
        fs::write(ssh.join("key"), "WRONG").unwrap();
        symlink(&other, ssh.join("jump")).unwrap();
        symlink(Path::new("jump/../key"), ssh.join("id_rsa")).unwrap();

        let (dest, host) = out_of_tree_target(&ssh.join("id_rsa"), &[]).unwrap();
        assert_eq!(dest, s(&ssh.join("jump/../key")));
        assert_eq!(host, s(&fs::canonicalize(root.join("key")).unwrap()));
    }

    #[test]
    fn out_of_tree_target_rejects_nonlinks_covered_dangling_cycles() {
        let root = scratch("reject");
        let home = root.join("home");
        let ssh = home.join(".ssh");
        fs::create_dir_all(&ssh).unwrap();
        let covered = vec![s(&home)];
        // Regular file: nothing to mount.
        fs::write(ssh.join("plain"), "x").unwrap();
        assert!(out_of_tree_target(&ssh.join("plain"), &covered).is_none());
        // Chain fully inside covered prefixes.
        fs::write(home.join("real"), "x").unwrap();
        symlink(home.join("real"), ssh.join("inside")).unwrap();
        assert!(out_of_tree_target(&ssh.join("inside"), &covered).is_none());
        // Dangling out-of-tree target.
        symlink(root.join("gone/key"), ssh.join("dangling")).unwrap();
        assert!(out_of_tree_target(&ssh.join("dangling"), &covered).is_none());
        // Out-of-tree target that is a directory, not a file.
        symlink(&root, ssh.join("dir")).unwrap();
        assert!(out_of_tree_target(&ssh.join("dir"), &covered).is_none());
        // Symlink cycle inside covered space hits the hop cap.
        symlink(home.join("b"), home.join("a")).unwrap();
        symlink(home.join("a"), home.join("b")).unwrap();
        assert!(out_of_tree_target(&home.join("a"), &covered).is_none());
        // "/" covers everything → always None (FileAccess::All/Host no-op).
        let agx = root.join("agx");
        fs::create_dir_all(&agx).unwrap();
        fs::write(agx.join("key"), "x").unwrap();
        symlink(agx.join("key"), ssh.join("id_all")).unwrap();
        assert!(out_of_tree_target(&ssh.join("id_all"), &["/".to_string()]).is_none());
        assert!(out_of_tree_target(&ssh.join("id_all"), &covered).is_some());
    }

    #[test]
    fn identity_mounts_at_are_ro_and_deduped() {
        let root = scratch("mounts");
        let home = root.join("home");
        let ssh = home.join(".ssh");
        let agx = root.join("agenix");
        fs::create_dir_all(&ssh).unwrap();
        fs::create_dir_all(&agx).unwrap();
        fs::write(agx.join("key"), "SECRET").unwrap();
        // Two links to the same secret → one mount.
        symlink(agx.join("key"), ssh.join("id_rsa")).unwrap();
        symlink(agx.join("key"), ssh.join("id_dup")).unwrap();
        // A plain on-disk key produces no mount.
        fs::write(ssh.join("id_plain"), "x").unwrap();
        let covered = vec![s(&home)];
        let mounts = identity_mounts_at(&home, &covered);
        assert_eq!(mounts.len(), 1);
        assert!(mounts[0].ro && !mounts[0].cache);
        assert_eq!(mounts[0].dest, s(&agx.join("key")));
        // Missing .ssh dir → empty.
        assert!(identity_mounts_at(&root.join("nohome"), &covered).is_empty());
    }

    #[test]
    fn identity_mounts_discover_direct_identity_when_scoped_include_declines() {
        let root = scratch("identity-declined-include");
        let home = root.join("home");
        let ssh = home.join(".ssh");
        let secret = root.join("secrets/work-key");
        fs::create_dir_all(&ssh).unwrap();
        fs::create_dir_all(secret.parent().unwrap()).unwrap();
        fs::write(&secret, "SECRET").unwrap();
        symlink(&secret, ssh.join("work-key")).unwrap();
        fs::write(
            ssh.join("config"),
            "IdentityFile ~/.ssh/work-key\nHost work\nInclude extra\n",
        )
        .unwrap();
        fs::write(ssh.join("extra"), "User alice\n").unwrap();

        let mounts = identity_mounts_at(&home, &[s(&home)]);
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].dest, s(&secret));
        assert_eq!(mounts[0].host, s(&fs::canonicalize(secret).unwrap()));
    }

    #[test]
    fn unix_socket_alive_probes_connectability() {
        let root = scratch("sock");
        let path = root.join("live.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert!(unix_socket_alive(&s(&path)));
        assert!(!unix_socket_alive(&s(&root.join("missing.sock"))));
        let plain = root.join("plain");
        fs::write(&plain, "x").unwrap();
        assert!(!unix_socket_alive(&s(&plain)));
    }
}
