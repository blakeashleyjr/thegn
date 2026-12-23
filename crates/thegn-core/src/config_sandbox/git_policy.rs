//! Pure `[sandbox.git]` policy: ref-glob matching, pull/push ref checks, the
//! bind-mount plan for the git common dir, and config warnings (THE-2009,
//! THE-2021).
//!
//! Nothing here touches the filesystem: callers pass the paths in and act on
//! the returned plan (the bwrap wiring lives in `sandbox.rs`).

use std::path::{Path, PathBuf};

use super::{GitCredential, SandboxGitConfig, SandboxGitMode};

/// Does `refname` match `pattern`?
///
/// Supported forms: an exact ref (`refs/heads/main`), a trailing `/*` (exactly
/// one more path component: `refs/heads/tg/*` matches `refs/heads/tg/a` but not
/// `refs/heads/tg/a/b`) and a trailing `/**` (one or more components at any
/// depth). No other wildcard is recognized, so a `*` anywhere else never
/// matches. Empty inputs and anything containing `..` never match.
pub fn ref_glob_matches(pattern: &str, refname: &str) -> bool {
    if pattern.is_empty() || refname.is_empty() || pattern.contains("..") || refname.contains("..")
    {
        return false;
    }
    if let Some(prefix) = pattern.strip_suffix("/**") {
        if prefix.contains('*') {
            return false;
        }
        return refname
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix('/'))
            .is_some_and(|rest| !rest.is_empty() && !rest.split('/').any(str::is_empty));
    }
    if let Some(prefix) = pattern.strip_suffix("/*") {
        if prefix.contains('*') {
            return false;
        }
        return refname
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix('/'))
            .is_some_and(|rest| !rest.is_empty() && !rest.contains('/'));
    }
    !pattern.contains('*') && pattern == refname
}

/// Why `pattern` is not a usable ref glob, or `None` when it is.
pub fn ref_glob_error(pattern: &str) -> Option<String> {
    if pattern.is_empty() {
        return Some("empty ref glob".to_string());
    }
    if pattern.contains("..") {
        return Some(format!("ref glob {pattern:?} contains \"..\""));
    }
    if !pattern.starts_with("refs/") {
        return Some(format!("ref glob {pattern:?} must start with \"refs/\""));
    }
    let stem = pattern
        .strip_suffix("/**")
        .or_else(|| pattern.strip_suffix("/*"))
        .unwrap_or(pattern);
    if stem.contains('*') {
        return Some(format!(
            "ref glob {pattern:?}: only a trailing \"/*\" or \"/**\" wildcard is supported"
        ));
    }
    if stem.split('/').any(str::is_empty) {
        return Some(format!("ref glob {pattern:?} has an empty path component"));
    }
    // A component git's `check-ref-format` refuses can never name a real ref,
    // so the glob would silently match nothing (a `deny_refs` entry with a
    // stray space protects no branch).
    if stem.contains("@{")
        || pattern.ends_with('.')
        || stem
            .chars()
            .any(|c| c.is_ascii_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '[' | '\\'))
        || stem
            .split('/')
            .any(|part| part.starts_with('.') || part.ends_with(".lock"))
    {
        return Some(format!(
            "ref glob {pattern:?} is not a valid git ref name (see git check-ref-format)"
        ));
    }
    None
}

/// The fully-qualified branch ref of a merge target / default branch: a
/// leading `refs/heads/` is normalised away, then `refs/heads/<name>` is
/// rebuilt. Blank names yield `None` (unknown).
fn branch_ref(branch: Option<&str>) -> Option<String> {
    let name = branch.map(str::trim).filter(|b| !b.is_empty())?;
    let name = name.strip_prefix("refs/heads/").unwrap_or(name);
    (!name.is_empty()).then(|| format!("refs/heads/{name}"))
}

/// The implicitly protected branch refs: the merge target and the default
/// branch (each when known), labelled for error messages.
fn protected_refs(
    target_branch: Option<&str>,
    default_branch: Option<&str>,
) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    if let Some(target) = branch_ref(target_branch) {
        out.push(("merge target", target));
    }
    if let Some(default) = branch_ref(default_branch)
        && !out.iter().any(|(_, r)| *r == default)
    {
        out.push(("default branch", default));
    }
    out
}

/// Is `refname` a well-formed `refs/heads/<branch>` ref? Applies git's
/// `check-ref-format` rules: no empty component, no component starting with
/// `.` or ending in `.lock`, no `..`, `@{`, control characters or any of
/// `` ~^:?*[\`` and space, and no trailing `.` or `/`.
fn is_branch_ref(refname: &str) -> bool {
    let Some(branch) = refname.strip_prefix("refs/heads/") else {
        return false;
    };
    !branch.is_empty()
        && !refname.contains("..")
        && !refname.contains("@{")
        && !refname.ends_with('.')
        && !refname.ends_with('/')
        && !refname.chars().any(|c| {
            c.is_ascii_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        })
        && refname
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

/// `s` ASCII-lowercased when `ignore_case`, unchanged otherwise.
fn fold_case(s: &str, ignore_case: bool) -> String {
    if ignore_case {
        s.to_ascii_lowercase()
    } else {
        s.to_string()
    }
}

/// May `refname` be accepted back from a sandbox? Only a well-formed
/// `refs/heads/` branch is; the merge target and the default branch are an
/// implicit deny regardless of `deny_refs`, and anything matching a
/// `deny_refs` glob is refused.
///
/// `ignore_case` is the repository's `core.ignorecase` (the caller reads it;
/// this module does no I/O). On a case-insensitive filesystem the loose refs
/// `refs/heads/MAIN` and `refs/heads/main` are one file, so the protected-ref
/// and `deny_refs` comparisons are then ASCII case-insensitive (THE-3355).
pub fn check_pull_ref(
    cfg: &SandboxGitConfig,
    refname: &str,
    target_branch: Option<&str>,
    default_branch: Option<&str>,
    ignore_case: bool,
) -> Result<(), String> {
    if !is_branch_ref(refname) {
        return Err(format!(
            "refusing ref {refname:?}: only well-formed refs/heads/ branches are accepted from a sandbox"
        ));
    }
    let folded = fold_case(refname, ignore_case);
    if let Some((what, _)) = protected_refs(target_branch, default_branch)
        .into_iter()
        .find(|(_, r)| fold_case(r, ignore_case) == folded)
    {
        return Err(format!(
            "refusing {refname}: it is the {what}; sandbox work lands through the queue"
        ));
    }
    if let Some(pattern) = cfg
        .deny_refs
        .iter()
        .find(|pattern| ref_glob_matches(&fold_case(pattern, ignore_case), &folded))
    {
        return Err(format!(
            "refusing {refname}: matches sandbox.git.deny_refs entry {pattern:?}"
        ));
    }
    Ok(())
}

/// May a sandbox push `refname`? Every pull refusal applies; `read-only` and
/// `commit-only` never push; `push-lane` additionally requires a `push_refs`
/// match; `full` is bounded by the deny list only. `ignore_case` is as for
/// [`check_pull_ref`].
pub fn check_push_ref(
    cfg: &SandboxGitConfig,
    refname: &str,
    target_branch: Option<&str>,
    default_branch: Option<&str>,
    ignore_case: bool,
) -> Result<(), String> {
    check_pull_ref(cfg, refname, target_branch, default_branch, ignore_case)?;
    match cfg.mode {
        SandboxGitMode::ReadOnly | SandboxGitMode::CommitOnly => Err(format!(
            "refusing push of {refname}: sandbox.git.mode = \"{}\" does not push",
            cfg.mode
        )),
        SandboxGitMode::PushLane => {
            if cfg
                .push_refs
                .iter()
                .any(|pattern| ref_glob_matches(pattern, refname))
            {
                Ok(())
            } else {
                Err(format!(
                    "refusing push of {refname}: no sandbox.git.push_refs entry matches"
                ))
            }
        }
        SandboxGitMode::Full => Ok(()),
    }
}

/// Bind plan for the git common dir of a sandboxed linked worktree.
///
/// Apply in order: every `ro` bind, then every `rw` carve-out, then every
/// `ro_after` re-pin (bwrap applies binds in argument order, so a later bind
/// over a subpath wins). `ro_after` must be applied after the worktree's own
/// bind (it re-pins `<worktree>/.git` over it). Before launch the host creates each `mkdirs` entry
/// (a bind target must exist) and must create any missing `ro_after` file
/// empty, so the re-pin always applies and the sandbox cannot create it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitMountPlan {
    pub ro: Vec<PathBuf>,
    pub rw: Vec<PathBuf>,
    pub ro_after: Vec<PathBuf>,
    pub mkdirs: Vec<PathBuf>,
    /// The caller must also bind the worktree itself read-only.
    pub worktree_ro: bool,
    /// The mode wants a git credential (`full`). `repo-token` / `user-token`
    /// hand over the host GitHub token (see
    /// [`SandboxGitConfig::admits_git_token`]); `deploy-key` binds the
    /// configured key read-only on local placements (see
    /// [`SandboxGitConfig::wants_deploy_key`]); `none` and `github-app` hand none.
    pub credential_wanted: bool,
}

/// Filesystem facts used to validate one git control pin without making the
/// policy planner perform I/O.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PinTargetFacts {
    pub directory: bool,
    pub regular_file: bool,
    pub symlink: bool,
    pub inside_common: bool,
}

/// Whether a git control pin target is safe to bind read-only.
pub fn pin_target_ok(path: &Path, common: &Path, facts: PinTargetFacts) -> bool {
    if facts.symlink {
        return false;
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    match name {
        "hooks" | "info" => facts.directory,
        "config.worktree" => facts.regular_file && facts.inside_common,
        "config" | "commondir" | "gitdir" | ".git" => {
            facts.regular_file || (name == ".git" && path == common && facts.directory)
        }
        _ => false,
    }
}

/// Git control paths that must be re-pinned read-only after git carve-outs.
///
/// When `admin` is the common dir itself (read-only mode, a main checkout or
/// any structural fallback) there is no per-worktree admin dir: the
/// `commondir`/`gitdir`/`config.worktree` pins are skipped, because the common
/// dir is bound read-only already and a caller that creates missing pin
/// targets must never plant an empty `commondir` in the main git dir (git
/// refuses to run on an unreadable one). A main checkout's `<worktree>/.git`
/// is the common dir itself and is skipped too.
pub fn control_pins(common: &Path, admin: &Path, worktree: &Path) -> Vec<PathBuf> {
    let gitfile = worktree.join(".git");
    let mut pins = vec![
        common.join("hooks"),
        common.join("config"),
        common.join("info"),
    ];
    if admin != common {
        pins.extend(
            ["config.worktree", "commondir", "gitdir"]
                .iter()
                .map(|name| admin.join(name)),
        );
    }
    if gitfile != common {
        pins.push(gitfile);
    }
    pins
}

/// Directories of the common dir holding OTHER repositories' git control
/// files: sibling worktrees' admin dirs (`<common>/worktrees`) and submodule
/// git dirs (`<common>/modules`). Host git executes their `config`, `hooks`
/// and `commondir` when it later runs in that sibling worktree or submodule,
/// so a caller that binds the common dir read-write (the legacy binds) must
/// bind these read-only and re-open only the current worktree's admin dir
/// (THE-3653). The planned modes need nothing extra: their common dir is
/// read-only and only the current admin dir is carved out.
pub fn shared_admin_fences(common: &Path) -> [PathBuf; 2] {
    [common.join("worktrees"), common.join("modules")]
}

/// The directory under `refs/heads/` holding `branch`'s loose ref, or an error
/// for a branch that cannot be confined (top level, malformed).
///
/// The parent becomes a filesystem path under the common dir, so the branch
/// must be a name git itself accepts (the same rules as refs accepted back
/// from a sandbox). In particular a `.` component is refused: `./x` would
/// otherwise carve out `refs/heads/.`, which is `refs/heads/` itself.
fn branch_parent(branch: &str) -> Result<&str, String> {
    let branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    if !is_branch_ref(&format!("refs/heads/{branch}")) {
        return Err(format!("malformed lane branch {branch:?}"));
    }
    match branch.rsplit_once('/') {
        Some((parent, _)) => Ok(parent),
        None => Err(format!(
            "commit-only needs a namespaced lane branch (e.g. tg/<name>); {branch} would expose every top-level branch"
        )),
    }
}

/// Does the writable `carve` (`refs/heads/<parent>`) also contain the merge
/// target, the default branch or anything a `deny_refs` entry protects?
/// Returns what it exposes. An unknown merge target fails closed: the carve-out
/// cannot be shown not to contain it. With `ignore_case` (`core.ignorecase`)
/// every comparison is ASCII case-insensitive: `refs/heads/TG/` and
/// `refs/heads/tg/` are one directory there.
fn carve_out_conflict(
    cfg: &SandboxGitConfig,
    carve: &str,
    target_branch: Option<&str>,
    default_branch: Option<&str>,
    ignore_case: bool,
) -> Option<String> {
    let carve = fold_case(carve, ignore_case);
    let carve = carve.as_str();
    let dir = format!("{carve}/");
    if branch_ref(target_branch).is_none() {
        return Some("an unknown merge target".to_string());
    }
    if let Some((what, r)) = protected_refs(target_branch, default_branch)
        .into_iter()
        .find(|(_, r)| fold_case(r, ignore_case).starts_with(&dir))
    {
        return Some(format!("the {what} {r}"));
    }
    cfg.deny_refs.iter().find_map(|pattern| {
        let p = fold_case(pattern, ignore_case);
        let p = p.as_str();
        let conflict = if let Some(s) = p.strip_suffix("/**") {
            s == carve || s.starts_with(&dir) || carve.starts_with(&format!("{s}/"))
        } else if let Some(s) = p.strip_suffix("/*") {
            s == carve || s.starts_with(&dir)
        } else {
            p.starts_with(&dir)
        };
        conflict.then(|| format!("sandbox.git.deny_refs entry {pattern:?}"))
    })
}

/// Plan the git common-dir binds for `cfg.mode`.
///
/// - `read-only`: the common dir read-only and `worktree_ro` set.
/// - `commit-only`: the common dir read-only, then read-write `objects/`,
///   `admin_dir` (`<common>/worktrees/<name>`: per-worktree HEAD, index,
///   logs/HEAD, ORIG_HEAD), `refs/heads/<branch parent>/` and
///   `logs/refs/heads/<branch parent>/`; then `commondir`, `gitdir` and
///   `config.worktree` inside `admin_dir` re-pinned read-only (a writable
///   `commondir` would point host git at a sandbox-planted common dir with its
///   own config and hooks). `hooks/`, `config`, `packed-refs`,
///   `refs/heads/main` and every other ref stay read-only. The object store's
///   `objects/info/alternates` and `objects/info/http-alternates` are re-pinned
///   read-only too (created empty when missing), so a sandbox cannot redirect
///   object lookups to a planted directory (THE-2148).
/// - `push-lane`: the same binds (pushes go through thegn, not `.git` writes).
/// - `full`: the same binds plus `credential_wanted`.
///
/// The writable modes refuse an `admin_dir` equal to `common_dir` (a main
/// checkout has no git dir of its own to carve out).
///
/// Residuals (accepted, documented for the sandbox.rs caller):
/// - lanes share the `refs/heads/tg/` directory, so commit-only protects
///   `main`, tags and non-`tg/` branches, not sibling lanes; a sibling ref can
///   even be rewritten into a symref (`ref: refs/heads/main`), so host code
///   that later updates a lane ref must not dereference symrefs;
/// - the object store is shared and writable, so ref protection is not
///   content integrity for objects the host later reads;
/// - deleting a branch whose ref is packed fails (`packed-refs` is read-only);
/// - `admin_dir/HEAD` is writable, so the sandbox can make it a symref to
///   `refs/heads/main`; host code that later commits, merges or fast-forwards
///   in that worktree must verify `HEAD` is the lane branch first;
/// - the rw index plus the rw worktree let the sandbox plant a gitlink plus
///   `<sub>/.git` pointing at its own git dir; host Git reads must not recurse
///   into submodules or allow repository-controlled config to execute filters,
///   fsmonitor hooks, textconv, or diff drivers;
/// - the object store is rw, so existing object files (including main's
///   blobs) can be rewritten in place.
///
/// Every mode re-pins git control paths read-only in `ro_after`, including the
/// shared hooks/config/info and the per-worktree gitfile and control files.
/// Callers validate pin targets without following symlinks; if any target is
/// unsafe or cannot be created, they fail closed by keeping the common dir
/// read-only.
///
/// A top-level branch (no `/`) is refused: its loose ref lives directly in
/// `refs/heads/`, so the carve-out would expose every top-level branch. The
/// caller warns and keeps today's read-write common dir.
///
/// The writable `refs/heads/<parent>/` carve-out is also refused when it would
/// contain the merge target, the default branch or a `deny_refs` entry, and
/// when `target_branch` is unknown (`None` or blank: fail closed). For that
/// error the caller must fall back to read-only git, not read-write.
/// `ignore_case` is the repository's `core.ignorecase`: the conflict check is
/// then ASCII case-insensitive, as the filesystem is.
#[allow(clippy::too_many_arguments)]
pub fn plan_git_mounts(
    cfg: &SandboxGitConfig,
    common_dir: &Path,
    admin_dir: &Path,
    worktree: &Path,
    branch: &str,
    target_branch: Option<&str>,
    default_branch: Option<&str>,
    ignore_case: bool,
) -> Result<GitMountPlan, String> {
    if cfg.mode == SandboxGitMode::ReadOnly {
        return Ok(GitMountPlan {
            ro: vec![common_dir.to_path_buf()],
            ro_after: control_pins(common_dir, admin_dir, worktree),
            worktree_ro: true,
            ..GitMountPlan::default()
        });
    }
    // The admin dir becomes a writable carve-out: when it is the common dir
    // itself (a main checkout) that would re-open every ref, `packed-refs`
    // and the other worktrees' admin dirs.
    if admin_dir == common_dir {
        return Err(
            "the worktree has no git dir of its own (a writable one would be the whole common dir)"
                .to_string(),
        );
    }
    let parent = branch_parent(branch)?;
    let carve = format!("refs/heads/{parent}");
    if let Some(what) = carve_out_conflict(cfg, &carve, target_branch, default_branch, ignore_case)
    {
        return Err(format!(
            "commit-only cannot confine {branch}: the writable {carve}/ would also expose {what}"
        ));
    }
    let heads = common_dir.join("refs/heads").join(parent);
    let logs = common_dir.join("logs/refs/heads").join(parent);
    Ok(GitMountPlan {
        ro: vec![common_dir.to_path_buf()],
        rw: vec![
            common_dir.join("objects"),
            admin_dir.to_path_buf(),
            heads.clone(),
            logs.clone(),
        ],
        ro_after: control_pins(common_dir, admin_dir, worktree)
            .into_iter()
            .chain(
                ["alternates", "http-alternates"]
                    .iter()
                    .map(|name| common_dir.join("objects/info").join(name)),
            )
            .collect(),
        mkdirs: vec![heads, logs],
        worktree_ro: false,
        credential_wanted: cfg.mode == SandboxGitMode::Full,
    })
}

/// Config warnings for `[sandbox.git]` (wired into `config validate` by the
/// sandbox.rs lane).
pub fn validate(cfg: &SandboxGitConfig) -> Vec<String> {
    let mut out = Vec::new();
    if cfg.credential != GitCredential::None {
        if cfg.mode != SandboxGitMode::Full {
            out.push(format!(
                "sandbox.git.credential = \"{}\" is only used in mode = \"full\"",
                cfg.credential
            ));
        }
        match cfg.credential {
            GitCredential::DeployKey if cfg.deploy_key.trim().is_empty() => out.push(
                "sandbox.git.credential = \"deploy-key\" needs sandbox.git.deploy_key (a private key path); the sandbox gets no git credential"
                    .to_string(),
            ),
            GitCredential::GithubApp => out.push(
                "sandbox.git.credential = \"github-app\" is not implemented yet; the sandbox gets no git credential"
                    .to_string(),
            ),
            _ => {}
        }
    }
    for (key, list) in [("push_refs", &cfg.push_refs), ("deny_refs", &cfg.deny_refs)] {
        out.extend(
            list.iter()
                .filter_map(|pattern| ref_glob_error(pattern))
                .map(|e| format!("sandbox.git.{key}: {e}")),
        );
    }
    out
}

/// Fixed in-sandbox path a `credential = "deploy-key"` key is bound to on
/// backends with their own mount namespace (bwrap, OCI).
pub const DEPLOY_KEY_DEST: &str = "/run/thegn-deploy-key";

/// What a deploy key file is on the host, read with `symlink_metadata` (never
/// following a symlink). `mode` is `None` on platforms without mode bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeployKeyFacts {
    pub regular: bool,
    pub symlink: bool,
    pub owned_by_user: bool,
    pub mode: Option<u32>,
}

/// Is a key with these facts safe to hand a sandbox? A regular file (not a
/// symlink, not a directory) owned by the user with no group/world bits.
/// `Err` carries the reason, worded for the launch warning.
pub fn check_deploy_key(facts: Option<DeployKeyFacts>) -> Result<(), String> {
    let Some(facts) = facts else {
        return Err("the key file does not exist or cannot be read".to_string());
    };
    if facts.symlink {
        return Err("the key path is a symlink (point deploy_key at the file itself)".to_string());
    }
    if !facts.regular {
        return Err("the key path is not a regular file".to_string());
    }
    if !facts.owned_by_user {
        return Err("the key file is not owned by the current user".to_string());
    }
    if facts.mode.is_some_and(|mode| mode & 0o077 != 0) {
        return Err("the key file is group/world accessible (chmod 600 it)".to_string());
    }
    Ok(())
}

/// The `GIT_SSH_COMMAND` selecting the key at `dest` inside the sandbox.
pub fn deploy_key_ssh_command(dest: &str) -> String {
    format!(
        "ssh -i {} -o IdentitiesOnly=yes",
        crate::util::sh_quote(dest)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, GitTransport, SandboxConfig, SandboxGitOverlay, SandboxOverlay};

    #[test]
    fn glob_table() {
        let cases = [
            ("refs/heads/tg/*", "refs/heads/tg/a", true),
            ("refs/heads/tg/*", "refs/heads/tg/a/b", false),
            ("refs/heads/tg/*", "refs/heads/tgx", false),
            ("refs/heads/tg/*", "refs/heads/tg/", false),
            ("refs/heads/tg/*", "refs/heads/tg", false),
            ("refs/tags/**", "refs/tags/v1", true),
            ("refs/tags/**", "refs/tags/a/b/c", true),
            ("refs/tags/**", "refs/tags", false),
            ("refs/tags/**", "refs/tags/", false),
            ("refs/tags/**", "refs/tags/a//b", false),
            ("refs/tags/**", "refs/tagsx/a", false),
            ("refs/heads/main", "refs/heads/main", true),
            ("refs/heads/main", "refs/heads/main2", false),
            ("refs/heads/m*", "refs/heads/main", false),
            ("refs/*/x/*", "refs/a/x/b", false),
            ("refs/*/**", "refs/a/b", false),
            ("", "refs/heads/main", false),
            ("refs/heads/main", "", false),
            ("refs/heads/**", "refs/heads/../main", false),
            ("refs/heads/../x/*", "refs/heads/../x/a", false),
        ];
        for (pattern, refname, want) in cases {
            assert_eq!(
                ref_glob_matches(pattern, refname),
                want,
                "{pattern} vs {refname}"
            );
        }
    }

    #[test]
    fn glob_errors() {
        assert_eq!(ref_glob_error("refs/heads/tg/*"), None);
        assert_eq!(ref_glob_error("refs/tags/**"), None);
        assert_eq!(ref_glob_error("refs/heads/main"), None);
        for bad in [
            "",
            "refs/../x",
            "heads/main",
            "refs/heads/m*",
            "refs/*/x",
            "refs//x/*",
        ] {
            assert!(ref_glob_error(bad).is_some(), "{bad:?} should be invalid");
        }
    }

    /// HUNT-core-23: a glob whose fixed part is not a legal git ref name can
    /// never match a ref `check_pull_ref` accepts, so a `deny_refs` typo such
    /// as a trailing space silently protected nothing and passed validation.
    #[test]
    fn glob_errors_reject_names_git_refuses() {
        for bad in [
            "refs/heads/main ",
            "refs/heads/release /*",
            "refs/heads/a\tb",
            "refs/heads/a~1",
            "refs/heads/a^",
            "refs/heads/a:b",
            "refs/heads/a?",
            "refs/heads/a[b/**",
            "refs/heads/a\\b",
            "refs/heads/a@{1}",
            "refs/heads/a.",
            "refs/heads/.hidden/*",
            "refs/heads/x.lock",
        ] {
            assert!(ref_glob_error(bad).is_some(), "{bad:?} should be invalid");
            let refname = bad.trim_end_matches("/**").trim_end_matches("/*");
            assert!(
                check_pull_ref(&SandboxGitConfig::default(), refname, None, None, false).is_err()
                    || !refname.starts_with("refs/heads/"),
                "{refname:?}"
            );
        }
        for good in [
            "refs/heads/tg/a.b@c",
            "refs/heads/release-1.2/*",
            "refs/heads/release./*",
            "refs/heads/release./**",
            "refs/tags/**",
        ] {
            assert_eq!(ref_glob_error(good), None, "{good:?}");
        }
        assert!(ref_glob_matches(
            "refs/heads/release./*",
            "refs/heads/release./candidate"
        ));
        assert!(ref_glob_matches(
            "refs/heads/release./**",
            "refs/heads/release./candidate/next"
        ));
        assert!(ref_glob_error("refs/heads/release.").is_some());
        let warns = validate(&SandboxGitConfig {
            deny_refs: vec!["refs/heads/main ".into()],
            ..SandboxGitConfig::default()
        });
        assert_eq!(warns.len(), 1, "{warns:?}");
    }

    #[test]
    fn pull_denies_implicit_target_and_deny_list() {
        let cfg = SandboxGitConfig::default();
        assert!(check_pull_ref(&cfg, "refs/heads/tg/lane", Some("main"), None, false).is_ok());
        assert!(check_pull_ref(&cfg, "refs/heads/tg/lane", None, None, false).is_ok());
        // Implicit target deny, even when the deny list is empty.
        let open = SandboxGitConfig {
            deny_refs: Vec::new(),
            ..SandboxGitConfig::default()
        };
        let err =
            check_pull_ref(&open, "refs/heads/develop", Some("develop"), None, false).unwrap_err();
        assert!(err.contains("merge target"), "{err}");
        assert!(
            check_pull_ref(
                &open,
                "refs/heads/develop",
                Some("refs/heads/develop"),
                None,
                false
            )
            .is_err()
        );
        assert!(check_pull_ref(&open, "refs/heads/develop", Some("  "), None, false).is_ok());
        // Default deny list.
        let err = check_pull_ref(&cfg, "refs/heads/main", None, None, false).unwrap_err();
        assert!(err.contains("deny_refs"), "{err}");
        assert!(check_pull_ref(&cfg, "refs/tags/v1", None, None, false).is_err());
        // Malformed refs.
        for bad in [
            "",
            "heads/x",
            "refs/heads/../main",
            "refs/heads//main",
            "refs/heads/tg/a.lock",
            "refs/heads/",
            "refs/remotes/origin/x",
            "refs/replace/x",
            "refs/notes/x",
            "refs/stash",
            "refs/tags/x",
            "refs/heads/a b",
            "refs/heads/a~1",
            "refs/heads/a^",
            "refs/heads/a:b",
            "refs/heads/a?",
            "refs/heads/a*",
            "refs/heads/a[b",
            "refs/heads/a\\b",
            "refs/heads/a\tb",
            "refs/heads/a\u{7f}",
            "refs/heads/a@{1}",
            "refs/heads/a.",
            "refs/heads/a/",
            "refs/heads/.hidden",
            "refs/heads/tg/.x",
        ] {
            assert!(
                check_pull_ref(&cfg, bad, None, None, false).is_err(),
                "{bad:?}"
            );
        }
        assert!(check_pull_ref(&open, "refs/heads/tg/a.b@c", None, None, false).is_ok());
    }

    #[test]
    fn pull_denies_default_branch_distinct_from_target() {
        let open = SandboxGitConfig {
            deny_refs: Vec::new(),
            ..SandboxGitConfig::default()
        };
        let err = check_pull_ref(
            &open,
            "refs/heads/trunk",
            Some("develop"),
            Some("trunk"),
            false,
        )
        .unwrap_err();
        assert!(err.contains("default branch"), "{err}");
        // A `refs/heads/` prefix on either name is normalised.
        assert!(
            check_pull_ref(
                &open,
                "refs/heads/trunk",
                None,
                Some("refs/heads/trunk"),
                false
            )
            .is_err()
        );
        assert!(
            check_pull_ref(
                &open,
                "refs/heads/develop",
                Some("refs/heads/develop"),
                Some("trunk"),
                false
            )
            .is_err()
        );
        assert!(
            check_pull_ref(
                &open,
                "refs/heads/tg/a",
                Some("develop"),
                Some("trunk"),
                false
            )
            .is_ok()
        );
        let lane = SandboxGitConfig {
            mode: SandboxGitMode::PushLane,
            push_refs: vec!["refs/heads/*".into()],
            deny_refs: Vec::new(),
            ..SandboxGitConfig::default()
        };
        assert!(
            check_push_ref(
                &lane,
                "refs/heads/trunk",
                Some("develop"),
                Some("trunk"),
                false
            )
            .is_err()
        );
        assert!(
            check_push_ref(
                &lane,
                "refs/heads/other",
                Some("develop"),
                Some("trunk"),
                false
            )
            .is_ok()
        );
    }

    #[test]
    fn push_rules_per_mode() {
        let with = |mode| SandboxGitConfig {
            mode,
            ..SandboxGitConfig::default()
        };
        for mode in [SandboxGitMode::ReadOnly, SandboxGitMode::CommitOnly] {
            let err = check_push_ref(&with(mode), "refs/heads/tg/a", Some("main"), None, false)
                .unwrap_err();
            assert!(err.contains("does not push"), "{err}");
        }
        let lane = with(SandboxGitMode::PushLane);
        assert!(check_push_ref(&lane, "refs/heads/tg/a", Some("main"), None, false).is_ok());
        let err =
            check_push_ref(&lane, "refs/heads/feature", Some("main"), None, false).unwrap_err();
        assert!(err.contains("push_refs"), "{err}");
        assert!(check_push_ref(&lane, "refs/heads/main", Some("main"), None, false).is_err());
        let full = with(SandboxGitMode::Full);
        assert!(check_push_ref(&full, "refs/heads/feature", Some("main"), None, false).is_ok());
        assert!(check_push_ref(&full, "refs/tags/v1", Some("main"), None, false).is_err());
        assert!(check_push_ref(&full, "refs/heads/main", None, None, false).is_err());
    }

    fn fixture() -> (PathBuf, PathBuf) {
        let common = PathBuf::from("/repo/.git");
        let admin = common.join("worktrees/lane");
        (common, admin)
    }

    fn mode_cfg(mode: SandboxGitMode) -> SandboxGitConfig {
        SandboxGitConfig {
            mode,
            ..SandboxGitConfig::default()
        }
    }

    fn plan_for(
        cfg: &SandboxGitConfig,
        branch: &str,
        target: Option<&str>,
    ) -> Result<GitMountPlan, String> {
        let (common, admin) = fixture();
        plan_git_mounts(
            cfg,
            &common,
            &admin,
            Path::new("/wt"),
            branch,
            target,
            None,
            false,
        )
    }

    /// THE-3355: on a case-insensitive filesystem (`core.ignorecase`)
    /// `refs/heads/MAIN` is the loose-ref file of `refs/heads/main`, so the
    /// protected-ref and deny-glob checks must fold ASCII case.
    #[test]
    fn ignore_case_protects_refs_spelled_in_another_case() {
        let open = SandboxGitConfig {
            deny_refs: Vec::new(),
            ..SandboxGitConfig::default()
        };
        // Merge target and default branch.
        let err = check_pull_ref(&open, "refs/heads/MAIN", Some("main"), None, true).unwrap_err();
        assert!(err.contains("merge target"), "{err}");
        let err = check_pull_ref(
            &open,
            "refs/heads/Trunk",
            Some("develop"),
            Some("trunk"),
            true,
        )
        .unwrap_err();
        assert!(err.contains("default branch"), "{err}");
        // deny_refs globs, exact and wildcard.
        let deny = SandboxGitConfig {
            deny_refs: vec!["refs/heads/release/*".into(), "refs/heads/prod".into()],
            ..SandboxGitConfig::default()
        };
        for refname in ["refs/heads/RELEASE/1.0", "refs/heads/Prod"] {
            let err = check_pull_ref(&deny, refname, Some("main"), None, true).unwrap_err();
            assert!(err.contains("deny_refs"), "{refname}: {err}");
        }
        // Push-lane pushes are refused the same way.
        let lane = SandboxGitConfig {
            mode: SandboxGitMode::PushLane,
            push_refs: vec!["refs/heads/*".into()],
            deny_refs: Vec::new(),
            ..SandboxGitConfig::default()
        };
        assert!(check_push_ref(&lane, "refs/heads/MAIN", Some("main"), None, true).is_err());
        assert!(check_push_ref(&lane, "refs/heads/other", Some("main"), None, true).is_ok());
        // A case-sensitive repository keeps the exact comparison.
        assert!(check_pull_ref(&open, "refs/heads/MAIN", Some("main"), None, false).is_ok());
        assert!(check_pull_ref(&deny, "refs/heads/Prod", Some("main"), None, false).is_ok());
    }

    /// THE-3355: a lane on `TG/x` must not get a carve-out of `refs/heads/TG/`
    /// that is, on a case-insensitive filesystem, the target's `tg/` directory.
    #[test]
    fn ignore_case_carve_out_conflicts_fold_case() {
        let (common, admin) = fixture();
        let cfg = SandboxGitConfig {
            deny_refs: vec!["refs/heads/Ops/**".into()],
            ..mode_cfg(SandboxGitMode::CommitOnly)
        };
        let plan = |branch: &str, target: &str, ignore_case: bool| {
            plan_git_mounts(
                &cfg,
                &common,
                &admin,
                Path::new("/wt"),
                branch,
                Some(target),
                None,
                ignore_case,
            )
        };
        let err = plan("TG/x", "tg/main", true).unwrap_err();
        assert!(err.contains("merge target"), "{err}");
        let err = plan("ops/x", "main", true).unwrap_err();
        assert!(err.contains("deny_refs"), "{err}");
        assert!(plan("tg/x", "main", true).is_ok());
        // Case-sensitive: distinct directories, so the carve-out is allowed.
        assert!(plan("TG/x", "tg/main", false).is_ok());
        assert!(plan("ops/x", "main", false).is_ok());
    }

    #[test]
    fn read_only_plan() {
        let (common, _) = fixture();
        let plan =
            plan_for(&mode_cfg(SandboxGitMode::ReadOnly), "main", Some("main")).expect("plan");
        assert_eq!(plan.ro, [common]);
        assert!(plan.rw.is_empty());
        assert_eq!(
            plan.ro_after,
            [
                PathBuf::from("/repo/.git/hooks"),
                PathBuf::from("/repo/.git/config"),
                PathBuf::from("/repo/.git/info"),
                PathBuf::from("/repo/.git/worktrees/lane/config.worktree"),
                PathBuf::from("/repo/.git/worktrees/lane/commondir"),
                PathBuf::from("/repo/.git/worktrees/lane/gitdir"),
                PathBuf::from("/wt/.git"),
            ]
        );
        assert!(plan.mkdirs.is_empty());
        assert!(plan.worktree_ro);
        assert!(!plan.credential_wanted);
    }

    #[test]
    fn full_mode_plan_pins_hooks() {
        let (common, admin) = fixture();
        let plan = plan_git_mounts(
            &mode_cfg(SandboxGitMode::Full),
            &common,
            &admin,
            Path::new("/wt"),
            "tg/lane",
            Some("main"),
            None,
            false,
        )
        .expect("plan");
        assert!(plan.ro_after.contains(&common.join("hooks")));
    }

    #[test]
    fn read_only_mode_pins_info() {
        let (common, admin) = fixture();
        let plan = plan_git_mounts(
            &mode_cfg(SandboxGitMode::ReadOnly),
            &common,
            &admin,
            Path::new("/wt"),
            "tg/lane",
            None,
            None,
            false,
        )
        .expect("plan");
        assert!(plan.ro_after.contains(&common.join("info")));
    }

    #[test]
    fn control_pins_skip_admin_files_without_an_admin_dir() {
        let common = Path::new("/repo/.git");
        // Read-only mode / structural fallback: admin is the common dir.
        let pins = control_pins(common, common, Path::new("/wt"));
        assert_eq!(
            pins,
            [
                common.join("hooks"),
                common.join("config"),
                common.join("info"),
                PathBuf::from("/wt/.git"),
            ]
        );
        // Main checkout: `<worktree>/.git` is the common dir, not re-bound.
        let pins = control_pins(common, common, Path::new("/repo"));
        assert!(!pins.iter().any(|p| p == common), "{pins:?}");
        assert!(!pins.iter().any(|p| p.ends_with("commondir")), "{pins:?}");
    }

    #[test]
    fn pin_target_requires_real_type_and_containment() {
        let common = Path::new("/repo/.git");
        let hooks = common.join("hooks");
        assert!(pin_target_ok(
            &hooks,
            common,
            PinTargetFacts {
                directory: true,
                ..PinTargetFacts::default()
            }
        ));
        assert!(!pin_target_ok(
            &hooks,
            common,
            PinTargetFacts {
                directory: true,
                symlink: true,
                ..PinTargetFacts::default()
            }
        ));
        assert!(!pin_target_ok(
            &common.join("worktrees/lane/config.worktree"),
            common,
            PinTargetFacts {
                regular_file: true,
                inside_common: false,
                ..PinTargetFacts::default()
            }
        ));
    }

    #[test]
    fn writable_mode_plans() {
        let (common, admin) = fixture();
        for mode in [
            SandboxGitMode::CommitOnly,
            SandboxGitMode::PushLane,
            SandboxGitMode::Full,
        ] {
            let plan = plan_for(&mode_cfg(mode), "tg/lane", Some("main")).expect("plan");
            // The common dir is bound read-only first; carve-outs come after.
            assert_eq!(plan.ro, std::slice::from_ref(&common), "{mode}");
            assert_eq!(
                plan.rw,
                [
                    PathBuf::from("/repo/.git/objects"),
                    admin.clone(),
                    PathBuf::from("/repo/.git/refs/heads/tg"),
                    PathBuf::from("/repo/.git/logs/refs/heads/tg"),
                ],
                "{mode}"
            );
            assert!(
                plan.rw.iter().all(|p| p.starts_with(&common)),
                "every carve-out sits beneath the ro common dir"
            );
            assert_eq!(
                plan.ro_after,
                [
                    common.join("hooks"),
                    common.join("config"),
                    common.join("info"),
                    admin.join("config.worktree"),
                    admin.join("commondir"),
                    admin.join("gitdir"),
                    PathBuf::from("/wt/.git"),
                    PathBuf::from("/repo/.git/objects/info/alternates"),
                    PathBuf::from("/repo/.git/objects/info/http-alternates"),
                ],
                "{mode}"
            );
            assert_eq!(
                plan.mkdirs,
                [
                    PathBuf::from("/repo/.git/refs/heads/tg"),
                    PathBuf::from("/repo/.git/logs/refs/heads/tg"),
                ]
            );
            // hooks, config and packed-refs are never carved out.
            for blocked in ["hooks", "config", "packed-refs", "refs/heads/main"] {
                let path = common.join(blocked);
                assert!(
                    !plan.rw.iter().any(|rw| path.starts_with(rw)),
                    "{blocked} must stay read-only"
                );
            }
            assert!(!plan.worktree_ro);
            assert_eq!(plan.credential_wanted, mode == SandboxGitMode::Full);
        }
    }

    #[test]
    fn nested_and_qualified_branches_use_their_parent_dir() {
        let plan = plan_for(
            &mode_cfg(SandboxGitMode::CommitOnly),
            "refs/heads/tg/b139/lane",
            Some("main"),
        )
        .expect("plan");
        assert_eq!(
            plan.mkdirs[0],
            PathBuf::from("/repo/.git/refs/heads/tg/b139")
        );
    }

    #[test]
    fn top_level_and_malformed_branches_are_refused() {
        let err =
            plan_for(&mode_cfg(SandboxGitMode::CommitOnly), "main", Some("main")).unwrap_err();
        assert_eq!(
            err,
            "commit-only needs a namespaced lane branch (e.g. tg/<name>); main would expose every top-level branch"
        );
        for bad in ["", "tg//x", "tg/../main", "tg/*", "/tg/x", "tg/x/"] {
            assert!(
                plan_for(&mode_cfg(SandboxGitMode::PushLane), bad, Some("main")).is_err(),
                "{bad:?}"
            );
        }
    }

    /// HUNT2-sec-core-23: the branch parent is joined onto the common dir, so
    /// a `.` component must not reach the planner. `./x` used to plan a
    /// read-write bind of `refs/heads/.` (every branch, the merge target
    /// included) because no protected ref starts with `refs/heads/./`.
    #[test]
    fn dot_component_branches_cannot_widen_the_carve_out() {
        for mode in [
            SandboxGitMode::CommitOnly,
            SandboxGitMode::PushLane,
            SandboxGitMode::Full,
        ] {
            for bad in [
                "./x",
                "refs/heads/./x",
                ".git/x",
                "tg/./x",
                "./tg/x",
                ".hidden/x",
                "tg/.x/y",
                "tg/a.lock/x",
                "tg /x",
                "tg/x y/z",
                "tg/a\\b/x",
                "tg/x\n/y",
                "tg/a\nb/x",
                "tg/x.",
            ] {
                let err = plan_for(&mode_cfg(mode), bad, Some("main")).unwrap_err();
                assert!(
                    err.contains("malformed lane branch"),
                    "{mode} {bad:?}: {err}"
                );
            }
        }
        // Ordinary namespaced branches still plan, and never bind refs/heads.
        let (common, _) = fixture();
        for good in ["tg/x", "refs/heads/tg/x", "tg/a.b/x", "team-1/feat_x"] {
            let plan =
                plan_for(&mode_cfg(SandboxGitMode::CommitOnly), good, Some("main")).expect("plan");
            assert!(!plan.rw.contains(&common.join("refs/heads")), "{good}");
        }
        // The plain spelling is refused for exposing the target; the dotted
        // one must not be accepted instead.
        for mode in [
            SandboxGitMode::CommitOnly,
            SandboxGitMode::PushLane,
            SandboxGitMode::Full,
        ] {
            let cfg = mode_cfg(mode);
            assert!(plan_for(&cfg, "tg/lane", Some("tg/integration")).is_err());
            assert!(plan_for(&cfg, "tg/./lane", Some("tg/integration")).is_err());
            assert!(plan_for(&cfg, "tg/lane", Some("main")).is_ok());
        }
    }

    /// HUNT2-bug-core-23: with the common dir as the admin dir (a main
    /// checkout) the writable admin carve-out was the whole common dir, over
    /// the read-only bind: `refs/heads/main` and `packed-refs` were writable.
    #[test]
    fn writable_modes_refuse_the_common_dir_as_admin_dir() {
        let (common, _) = fixture();
        for mode in [
            SandboxGitMode::CommitOnly,
            SandboxGitMode::PushLane,
            SandboxGitMode::Full,
        ] {
            let err = plan_git_mounts(
                &mode_cfg(mode),
                &common,
                &common,
                Path::new("/wt"),
                "tg/lane",
                Some("main"),
                None,
                false,
            )
            .unwrap_err();
            assert!(err.contains("no git dir of its own"), "{mode}: {err}");
        }
        // read-only makes nothing writable and keeps accepting it.
        let plan = plan_git_mounts(
            &mode_cfg(SandboxGitMode::ReadOnly),
            &common,
            &common,
            Path::new("/wt"),
            "",
            None,
            None,
            false,
        )
        .expect("read-only plan");
        assert!(plan.rw.is_empty());
    }
    #[test]
    fn carve_out_refuses_merge_target_and_deny_refs() {
        let cfg = SandboxGitConfig::default();
        assert!(plan_for(&cfg, "tg/lane", Some("main")).is_ok());
        let err = plan_for(&cfg, "tg/lane", Some("tg/b139-integration")).unwrap_err();
        assert!(err.contains("merge target"), "{err}");
        let deny = |refs: &[&str]| SandboxGitConfig {
            deny_refs: refs.iter().map(|r| (*r).to_string()).collect(),
            ..SandboxGitConfig::default()
        };
        for refused in ["refs/heads/tg/release", "refs/heads/**", "refs/heads/tg/*"] {
            let err = plan_for(&deny(&[refused]), "tg/lane", Some("main")).unwrap_err();
            assert!(err.contains("deny_refs"), "{refused}: {err}");
        }
        // One level below refs/heads never reaches refs/heads/tg/x.
        assert!(plan_for(&deny(&["refs/heads/*"]), "tg/lane", Some("main")).is_ok());
    }

    #[test]
    fn carve_out_fails_closed_on_unknown_target() {
        for mode in [
            SandboxGitMode::CommitOnly,
            SandboxGitMode::PushLane,
            SandboxGitMode::Full,
        ] {
            for target in [None, Some(""), Some("  ")] {
                let err = plan_for(&mode_cfg(mode), "tg/lane", target).unwrap_err();
                assert!(
                    err.contains("unknown merge target"),
                    "{mode} {target:?}: {err}"
                );
            }
        }
        // read-only makes nothing writable, so an unknown target is fine.
        assert!(plan_for(&mode_cfg(SandboxGitMode::ReadOnly), "tg/lane", None).is_ok());
    }

    #[test]
    fn carve_out_refuses_default_branch() {
        let (common, admin) = fixture();
        let open = SandboxGitConfig {
            deny_refs: Vec::new(),
            ..SandboxGitConfig::default()
        };
        let plan = |default| {
            plan_git_mounts(
                &open,
                &common,
                &admin,
                Path::new("/wt"),
                "tg/lane",
                Some("main"),
                default,
                false,
            )
        };
        assert!(plan(Some("trunk")).is_ok());
        let err = plan(Some("tg/release")).unwrap_err();
        assert!(
            err.contains("default branch refs/heads/tg/release"),
            "{err}"
        );
        assert!(plan(Some("refs/heads/tg/release")).is_err());
        // A qualified merge target is normalised the same way.
        assert!(
            plan_git_mounts(
                &open,
                &common,
                &admin,
                Path::new("/wt"),
                "tg/lane",
                Some("refs/heads/tg/b139-integration"),
                None,
                false,
            )
            .is_err()
        );
    }

    #[test]
    fn validate_warnings() {
        assert!(validate(&SandboxGitConfig::default()).is_empty());
        let warns = validate(&SandboxGitConfig {
            credential: GitCredential::DeployKey,
            ..SandboxGitConfig::default()
        });
        assert_eq!(warns.len(), 2, "{warns:?}");
        assert!(warns[0].contains("only used in mode = \"full\""));
        assert!(warns[1].contains("needs sandbox.git.deploy_key"));
        let warns = validate(&SandboxGitConfig {
            mode: SandboxGitMode::Full,
            credential: GitCredential::GithubApp,
            push_refs: vec!["refs/heads/x*".into()],
            deny_refs: vec![String::new()],
            ..SandboxGitConfig::default()
        });
        assert_eq!(warns.len(), 3, "{warns:?}");
        assert!(warns[0].contains("github-app") && warns[0].contains("not implemented yet"));
        assert!(warns[1].starts_with("sandbox.git.push_refs:"));
        assert!(warns[2].starts_with("sandbox.git.deny_refs:"));
        assert!(
            validate(&SandboxGitConfig {
                mode: SandboxGitMode::Full,
                credential: GitCredential::RepoToken,
                ..SandboxGitConfig::default()
            })
            .is_empty()
        );
    }

    #[test]
    fn validate_deploy_key_table() {
        // (mode, credential, deploy_key, expected warning substrings)
        let cases: [(SandboxGitMode, GitCredential, &str, &[&str]); 6] = [
            (
                SandboxGitMode::Full,
                GitCredential::DeployKey,
                "",
                &["needs sandbox.git.deploy_key"],
            ),
            (
                SandboxGitMode::Full,
                GitCredential::DeployKey,
                "   ",
                &["needs sandbox.git.deploy_key"],
            ),
            (
                SandboxGitMode::Full,
                GitCredential::DeployKey,
                "~/.ssh/deploy",
                &[],
            ),
            (SandboxGitMode::Full, GitCredential::DeployKey, "/k", &[]),
            (
                SandboxGitMode::PushLane,
                GitCredential::DeployKey,
                "/k",
                &["only used in mode = \"full\""],
            ),
            (
                SandboxGitMode::Full,
                GitCredential::GithubApp,
                "/k",
                &["not implemented yet"],
            ),
        ];
        for (mode, credential, key, want) in cases {
            let warns = validate(&SandboxGitConfig {
                mode,
                credential,
                deploy_key: key.to_string(),
                ..SandboxGitConfig::default()
            });
            assert_eq!(
                warns.len(),
                want.len(),
                "{mode} {credential} {key:?}: {warns:?}"
            );
            for (warn, needle) in warns.iter().zip(want.iter()) {
                assert!(warn.contains(needle), "{warn}");
            }
            assert!(
                !warns.iter().any(
                    |w| credential == GitCredential::DeployKey && w.contains("not implemented")
                ),
                "{warns:?}"
            );
        }
    }

    #[test]
    fn deploy_key_file_checks() {
        let good = DeployKeyFacts {
            regular: true,
            symlink: false,
            owned_by_user: true,
            mode: Some(0o600),
        };
        assert_eq!(check_deploy_key(Some(good)), Ok(()));
        assert_eq!(
            check_deploy_key(Some(DeployKeyFacts {
                mode: Some(0o400),
                ..good
            })),
            Ok(())
        );
        // No mode bits (non-unix): ownership + kind decide.
        assert_eq!(
            check_deploy_key(Some(DeployKeyFacts { mode: None, ..good })),
            Ok(())
        );
        let cases = [
            (None, "does not exist"),
            (
                Some(DeployKeyFacts {
                    symlink: true,
                    regular: false,
                    ..good
                }),
                "symlink",
            ),
            (
                Some(DeployKeyFacts {
                    regular: false,
                    ..good
                }),
                "not a regular file",
            ),
            (
                Some(DeployKeyFacts {
                    owned_by_user: false,
                    ..good
                }),
                "not owned",
            ),
            (
                Some(DeployKeyFacts {
                    mode: Some(0o644),
                    ..good
                }),
                "group/world",
            ),
            (
                Some(DeployKeyFacts {
                    mode: Some(0o640),
                    ..good
                }),
                "group/world",
            ),
            (
                Some(DeployKeyFacts {
                    mode: Some(0o602),
                    ..good
                }),
                "group/world",
            ),
        ];
        for (facts, want) in cases {
            let err = check_deploy_key(facts).expect_err(want);
            assert!(err.contains(want), "{err}");
        }
    }

    #[test]
    fn deploy_key_ssh_command_quotes_the_path() {
        assert_eq!(
            deploy_key_ssh_command(DEPLOY_KEY_DEST),
            "ssh -i /run/thegn-deploy-key -o IdentitiesOnly=yes"
        );
        assert_eq!(
            deploy_key_ssh_command("/h/my key"),
            "ssh -i '/h/my key' -o IdentitiesOnly=yes"
        );
    }

    #[test]
    fn deploy_key_wanted_and_path_expansion() {
        let mut cfg = SandboxGitConfig {
            mode: SandboxGitMode::Full,
            credential: GitCredential::DeployKey,
            ..SandboxGitConfig::default()
        };
        assert!(!cfg.wants_deploy_key());
        assert_eq!(cfg.deploy_key_path(), None);
        cfg.deploy_key = "/abs/key".into();
        assert!(cfg.wants_deploy_key());
        assert_eq!(cfg.deploy_key_path(), Some(PathBuf::from("/abs/key")));
        cfg.deploy_key = "~/.ssh/deploy".into();
        assert_eq!(
            cfg.deploy_key_path(),
            Some(crate::util::home().join(".ssh/deploy"))
        );
        // Deploy key never admits the host token families.
        assert!(!cfg.admits_git_token());
        assert!(!cfg.admits_env("GH_TOKEN"));
        cfg.mode = SandboxGitMode::PushLane;
        assert!(!cfg.wants_deploy_key());
        cfg.mode = SandboxGitMode::Full;
        cfg.credential = GitCredential::RepoToken;
        assert!(!cfg.wants_deploy_key());
    }

    #[test]
    fn git_token_withheld_unless_full_with_token_credential() {
        let tokens = [
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "GITLAB_TOKEN",
            "GITLAB_ACCESS_TOKEN",
            "OAUTH_TOKEN",
        ];
        let default = SandboxGitConfig::default();
        assert!(!default.admits_git_token());
        assert!(default.admits_env("ANTHROPIC_API_KEY") && default.admits_env("TERM"));
        // HUNT2-bug-core-23: `glab` takes its token from GITLAB_TOKEN,
        // GITLAB_ACCESS_TOKEN or OAUTH_TOKEN, so every alias is withheld.
        for key in tokens {
            assert!(!default.admits_env(key), "{key} withheld by default");
        }
        // A token credential outside `full`, or `full` without one, still withholds.
        for (mode, credential) in [
            (SandboxGitMode::PushLane, GitCredential::RepoToken),
            (SandboxGitMode::Full, GitCredential::None),
            (SandboxGitMode::Full, GitCredential::DeployKey),
            (SandboxGitMode::Full, GitCredential::GithubApp),
        ] {
            let cfg = SandboxGitConfig {
                mode,
                credential,
                ..SandboxGitConfig::default()
            };
            for key in tokens {
                assert!(!cfg.admits_env(key), "{mode} {credential} {key}");
            }
        }
        for credential in [GitCredential::RepoToken, GitCredential::UserToken] {
            let cfg = SandboxGitConfig {
                mode: SandboxGitMode::Full,
                credential,
                ..SandboxGitConfig::default()
            };
            assert!(cfg.admits_git_token(), "{credential}");
            for key in tokens {
                assert!(cfg.admits_env(key), "{credential} {key}");
            }
        }
    }

    /// HUNT2-sec-core-23: glab also reads its token from
    /// `GITLAB_ACCESS_TOKEN` and `OAUTH_TOKEN`, and its CI auto-login uses
    /// `CI_JOB_TOKEN`, so a withheld-credential policy must cover them like
    /// `GITLAB_TOKEN`.
    #[test]
    fn every_forge_token_name_is_withheld_by_default() {
        let default = SandboxGitConfig::default();
        for key in [
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "GH_ENTERPRISE_TOKEN",
            "GITHUB_ENTERPRISE_TOKEN",
            "GITLAB_TOKEN",
            "GITLAB_ACCESS_TOKEN",
            "OAUTH_TOKEN",
            "CI_JOB_TOKEN",
            "GL_TOKEN",
        ] {
            assert!(!default.admits_env(key), "{key}");
        }
        let granted = SandboxGitConfig {
            mode: SandboxGitMode::Full,
            credential: GitCredential::UserToken,
            ..SandboxGitConfig::default()
        };
        assert!(
            granted.admits_env("GITLAB_ACCESS_TOKEN")
                && granted.admits_env("OAUTH_TOKEN")
                && granted.admits_env("CI_JOB_TOKEN")
        );
    }

    #[test]
    fn passthrough_env_drops_github_token_by_default() {
        let _env = crate::testenv::EnvGuard::set(&[
            ("GH_TOKEN", "gh-secret"),
            ("GITHUB_TOKEN", "github-secret"),
            ("ANTHROPIC_API_KEY", "agent-key"),
        ]);
        let firewall = crate::profile::CredentialFirewall::inactive();
        let keys = |sb: &SandboxConfig| -> Vec<String> {
            sb.passthrough_env_for(&firewall)
                .into_iter()
                .map(|(k, _)| k)
                .collect()
        };
        // Default `[sandbox.git] credential = "none"`: no GitHub token, even
        // though env_passthrough lists both names.
        // The credential names are listed explicitly to exercise the git gate.
        let listed = |mut sb: SandboxConfig| {
            sb.env_passthrough
                .extend(["GH_TOKEN", "GITHUB_TOKEN", "ANTHROPIC_API_KEY"].map(String::from));
            sb
        };
        let default = listed(SandboxConfig::default());
        assert!(default.env_passthrough.iter().any(|k| k == "GH_TOKEN"));
        let got = keys(&default);
        assert!(
            !got.iter().any(|k| k == "GH_TOKEN" || k == "GITHUB_TOKEN"),
            "{got:?}"
        );
        assert!(got.iter().any(|k| k == "ANTHROPIC_API_KEY"), "{got:?}");
        // `full` + `repo-token` re-enables them.
        let mut granted = listed(SandboxConfig::default());
        granted.git.mode = SandboxGitMode::Full;
        granted.git.credential = GitCredential::RepoToken;
        let got = keys(&granted);
        assert!(got.iter().any(|k| k == "GH_TOKEN"), "{got:?}");
        assert!(got.iter().any(|k| k == "GITHUB_TOKEN"), "{got:?}");
        assert!(got.iter().any(|k| k == "ANTHROPIC_API_KEY"), "{got:?}");
    }

    #[test]
    fn overlay_merge_overrides_present_keys_only() {
        let base = SandboxGitConfig::default();
        let merged = base.merged(&SandboxGitOverlay {
            mode: Some(SandboxGitMode::ReadOnly),
            ..SandboxGitOverlay::default()
        });
        assert_eq!(merged.mode, SandboxGitMode::ReadOnly);
        assert_eq!(merged.transport, GitTransport::Bundle);
        assert_eq!(merged.credential, GitCredential::None);
        assert_eq!(merged.push_refs, base.push_refs);
        assert_eq!(merged.deny_refs, base.deny_refs);
        let all = base.merged(&SandboxGitOverlay {
            mode: Some(SandboxGitMode::Full),
            transport: Some(GitTransport::Clone),
            credential: Some(GitCredential::UserToken),
            push_refs: Some(vec!["refs/heads/x/*".into()]),
            deny_refs: Some(Vec::new()),
            deploy_key: Some("/k".into()),
        });
        assert_eq!(all.deploy_key, "/k");
        assert_eq!(merged.deploy_key, "");
        assert_eq!(all.transport, GitTransport::Clone);
        assert_eq!(all.credential, GitCredential::UserToken);
        assert_eq!(all.push_refs, ["refs/heads/x/*"]);
        assert!(all.deny_refs.is_empty());
        assert!(SandboxGitOverlay::default().is_empty());
        assert!(
            !SandboxGitOverlay {
                deny_refs: Some(Vec::new()),
                ..SandboxGitOverlay::default()
            }
            .is_empty()
        );
    }

    #[test]
    fn sandbox_overlay_applies_and_reports_git() {
        let overlay = SandboxOverlay {
            git: Some(SandboxGitOverlay {
                mode: Some(SandboxGitMode::PushLane),
                ..SandboxGitOverlay::default()
            }),
            ..SandboxOverlay::default()
        };
        assert!(!overlay.is_empty());
        let mut base = SandboxConfig::default();
        overlay.apply(&mut base);
        assert_eq!(base.git.mode, SandboxGitMode::PushLane);
        assert_eq!(base.git.deny_refs, SandboxGitConfig::default().deny_refs);
        let empty = SandboxOverlay {
            git: Some(SandboxGitOverlay::default()),
            ..SandboxOverlay::default()
        };
        assert!(empty.is_empty());
    }

    #[test]
    fn defaults_and_toml_round_trip() {
        let cfg: Config = toml::from_str("").expect("empty config");
        assert_eq!(cfg.sandbox.git, SandboxGitConfig::default());
        assert_eq!(cfg.sandbox.git.mode, SandboxGitMode::CommitOnly);
        assert_eq!(cfg.sandbox.git.push_refs, ["refs/heads/tg/*"]);
        assert_eq!(
            cfg.sandbox.git.deny_refs,
            ["refs/heads/main", "refs/tags/*"]
        );

        let pretty = "[sandbox.git]\nmode = \"read-only\"\n";
        let cfg: Config = toml::from_str(pretty).expect("pretty");
        assert_eq!(cfg.sandbox.git.mode, SandboxGitMode::ReadOnly);
        assert_eq!(cfg.sandbox.git.transport, GitTransport::Bundle);

        let minified = "sandbox={git={mode=\"push_lane\",transport=\"clone\",credential=\"deploy_key\",push_refs=[\"refs/heads/x/*\"],deny_refs=[],deploy_key=\"~/.ssh/d\"}}\n";
        let cfg: Config = toml::from_str(minified).expect("minified");
        assert_eq!(cfg.sandbox.git.mode, SandboxGitMode::PushLane);
        assert_eq!(cfg.sandbox.git.transport, GitTransport::Clone);
        assert_eq!(cfg.sandbox.git.credential, GitCredential::DeployKey);
        assert_eq!(cfg.sandbox.git.push_refs, ["refs/heads/x/*"]);
        assert!(cfg.sandbox.git.deny_refs.is_empty());
        assert_eq!(cfg.sandbox.git.deploy_key, "~/.ssh/d");

        let pretty_key = "[sandbox.git]\nmode = \"full\"\ncredential = \"deploy-key\"\ndeploy_key = \"/srv/keys/deploy\"\n";
        let keyed: Config = toml::from_str(pretty_key).expect("pretty deploy key");
        assert_eq!(keyed.sandbox.git.deploy_key, "/srv/keys/deploy");
        assert!(keyed.sandbox.git.wants_deploy_key());
        let overlay = "[env.ci.sandbox.git]\ndeploy_key = \"/k\"\n";
        let env_cfg: Config = toml::from_str(overlay).expect("overlay deploy key");
        assert_eq!(
            env_cfg.env["ci"]
                .sandbox
                .git
                .as_ref()
                .and_then(|g| g.deploy_key.as_deref()),
            Some("/k")
        );

        // Serialize back to the canonical spellings and re-parse identically.
        let text = toml::to_string(&cfg.sandbox.git).expect("serialize");
        assert!(text.contains("mode = \"push-lane\""), "{text}");
        assert!(text.contains("credential = \"deploy-key\""), "{text}");
        let back: SandboxGitConfig = toml::from_str(&text).expect("reparse");
        assert_eq!(back, cfg.sandbox.git);
    }

    #[test]
    fn alias_spellings_parse() {
        let cases = [
            ("read-only", SandboxGitMode::ReadOnly),
            ("read_only", SandboxGitMode::ReadOnly),
            ("readonly", SandboxGitMode::ReadOnly),
            ("commit-only", SandboxGitMode::CommitOnly),
            ("commit_only", SandboxGitMode::CommitOnly),
            ("push-lane", SandboxGitMode::PushLane),
            ("push_lane", SandboxGitMode::PushLane),
            ("full", SandboxGitMode::Full),
        ];
        for (text, want) in cases {
            assert_eq!(SandboxGitMode::from_str_validated(text), Ok(want), "{text}");
        }
        assert!(SandboxGitMode::from_str_validated("rw").is_err());
        assert_eq!(
            GitTransport::from_str_validated("clone"),
            Ok(GitTransport::Clone)
        );
        for (text, want) in [
            ("off", GitCredential::None),
            ("repo_token", GitCredential::RepoToken),
            ("github-app", GitCredential::GithubApp),
            ("user_token", GitCredential::UserToken),
        ] {
            assert_eq!(GitCredential::from_str_validated(text), Ok(want), "{text}");
        }
    }

    #[test]
    fn env_overlay_mode_only_keeps_defaults() {
        let src = "[sandbox.git]\nmode = \"full\"\n\n[env.ci.sandbox.git]\nmode = \"read-only\"\n";
        let cfg: Config = toml::from_str(src).expect("parse");
        let mut base = cfg.sandbox.clone();
        cfg.env["ci"].sandbox.clone().apply(&mut base);
        assert_eq!(base.git.mode, SandboxGitMode::ReadOnly);
        assert_eq!(base.git.push_refs, SandboxGitConfig::default().push_refs);
        assert_eq!(base.git.deny_refs, SandboxGitConfig::default().deny_refs);
    }
}
