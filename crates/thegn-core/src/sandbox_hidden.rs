//! What the `standard` profile hides from a read-only `$HOME` (THE-2695).
//!
//! `standard` binds `$HOME` read-only so the user's shell, prompt and tools
//! work. Read-only is integrity, not confidentiality, so the resolver also
//! lists the host paths a standard pane must not read
//! (`standard_hidden_paths`): well-known credential locations, the private
//! entries of `~/.ssh`, sibling profiles, and git repositories next to the
//! worktree or its main checkout. Each backend masks them after the bind that exposes
//! them: bwrap and local podman/docker with an empty tmpfs (directory) or a
//! read-only `/dev/null` bind (file), the systemd backend with
//! `InaccessiblePaths=`. A hidden path that holds an explicit sandbox mount is
//! left alone: the user, or a bundle identity, asked for it.
//!
//! `sealed` never mounts `$HOME` and does not use this list.

use std::collections::HashSet;
use std::hash::Hash;
use std::path::{Path, PathBuf};

use crate::sandbox_backend::HostOs;
use crate::sandbox_runtime_escape::{EscapeKind, EscapeMask};

/// `$HOME`-relative credential locations hidden from a `standard` pane: cloud
/// CLI logins, token files, password stores, keyrings, browser profiles and
/// gpg private keys. `~/.ssh` is handled entry by entry with
/// `ssh_entry_is_public`. The agent's own login (`~/.claude`, `~/.codex`)
/// stays readable: the pane's coding agent needs it.
pub const STANDARD_CREDENTIAL_PATHS: &[&str] = &[
    ".aws",
    ".azure",
    ".config/gcloud",
    ".kube",
    ".docker/config.json",
    ".config/containers/auth.json",
    ".netrc",
    ".git-credentials",
    ".config/git/credentials",
    ".config/gh",
    ".config/hub",
    ".config/glab-cli",
    ".config/doctl",
    ".config/hcloud",
    ".config/op",
    ".config/sops",
    ".config/thegn/secrets",
    ".config/thegn/seal.key",
    ".config/age",
    ".config/rclone",
    ".secrets",
    ".keychain",
    ".gnupg",
    ".gnupg/private-keys-v1.d",
    ".gnupg/secring.gpg",
    ".password-store",
    ".vault-token",
    ".npmrc",
    ".pypirc",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".terraform.d/credentials.tfrc.json",
    ".local/share/keyrings",
    ".mozilla",
    ".config/google-chrome",
    ".config/chromium",
    ".config/BraveSoftware",
];

/// macOS `$HOME`-relative credential and private-data locations hidden from a
/// `standard` pane. Keychain access is controlled separately by mach-service
/// policy, so the agent's own login remains usable.
const MACOS_CREDENTIAL_PATHS: &[&str] = &[
    "Library/Keychains",
    "Library/Cookies",
    "Library/Safari",
    "Library/Mail",
    "Library/Messages",
    "Library/Calendars",
    "Library/Application Support/AddressBook",
    "Library/Application Support/Google/Chrome",
    "Library/Application Support/Chromium",
    "Library/Application Support/BraveSoftware",
    "Library/Application Support/Firefox",
    "Library/Application Support/Microsoft Edge",
    "Library/Application Support/Arc",
    "Library/Containers/com.apple.Safari",
    "Library/Application Support/1Password",
    "Library/Containers/com.bitwarden.desktop",
    "Library/Application Support/gh",
    "Library/Application Support/com.docker.docker",
];

/// Most directory entries read from one directory (`~/.ssh` or a repository
/// parent). A directory larger than this is only partly scanned.
const MAX_SCAN: usize = 4096;

/// Entries of `~/.ssh` that hold no secret and stay readable, so git over ssh
/// works through the ssh agent: host keys, the client config and public keys.
/// Every other entry (private keys, sockets, anything unrecognised) is hidden.
pub fn ssh_entry_is_public(name: &str) -> bool {
    matches!(
        name,
        "known_hosts" | "known_hosts.old" | "config" | "authorized_keys"
    ) || name.ends_with(".pub")
}

/// The canonical host path to hide for `path`, or `None` when it is missing or
/// must not be hidden: a Nix store path (world-readable and not a secret), or
/// `home` itself and its ancestors (that would be the `sealed` profile).
fn hide_target(path: &Path, home_canon: &Path) -> Option<PathBuf> {
    std::fs::symlink_metadata(path).ok()?;
    let canon = path.canonicalize().ok()?;
    if canon.starts_with("/nix/store") || home_canon.starts_with(&canon) {
        return None;
    }
    Some(canon)
}

/// Whether `dir` is a git repository or worktree: it has a `.git` entry, or it
/// is a bare repository (`HEAD` file plus `objects` directory).
fn is_repository(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(".git")).is_ok()
        || (dir.join("HEAD").is_file() && dir.join("objects").is_dir())
}

/// The host paths a `standard` pane must not read, canonical and de-duplicated:
///
/// - each [`STANDARD_CREDENTIAL_PATHS`] entry that exists under `home`, and
///   the registry login named by `REGISTRY_AUTH_FILE` or `DOCKER_CONFIG`;
/// - sibling Thegn and Claude profiles, leaving the active profiles visible;
/// - `$XDG_STATE_HOME/thegn` and `$XDG_DATA_HOME/thegn`, including their
///   top-level entries so explicit mounts inside them do not expose siblings;
/// - on macOS, each `MACOS_CREDENTIAL_PATHS` entry and matching 1Password
///   group containers;
/// - each non-public entry of `~/.ssh` ([`ssh_entry_is_public`]);
/// - each git repository (not dot-named) in the parent directory of the
///   worktree or of the main checkout, other than the worktree, its main
///   checkout and its git common dir.
///
/// A symlinked credential is hidden at its resolved target. Paths outside
/// `home` that no sandbox bind exposes produce no mask at launch.
pub fn standard_hidden_paths(
    home: &Path,
    os: HostOs,
    worktree: &Path,
    git_common: Option<&Path>,
    active_profile: Option<&str>,
    claude_config_dir: Option<&Path>,
) -> Vec<PathBuf> {
    standard_hidden_paths_with_env(
        home,
        os,
        worktree,
        git_common,
        active_profile,
        claude_config_dir,
        &|key| std::env::var_os(key),
    )
}

/// Like `standard_hidden_paths`, with an injectable environment lookup for
/// Atuin's configurable data roots.
pub fn standard_hidden_paths_with_env(
    home: &Path,
    os: HostOs,
    worktree: &Path,
    git_common: Option<&Path>,
    active_profile: Option<&str>,
    claude_config_dir: Option<&Path>,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<PathBuf> {
    if !home.is_absolute() {
        return Vec::new();
    }
    let Ok(home_canon) = home.canonicalize() else {
        return Vec::new();
    };
    // `seen` keeps de-duplication O(1) per path: the sibling-repository scan
    // alone can push up to `2 * MAX_SCAN` entries, and a `Vec::contains`
    // check made the whole walk quadratic. `hidden` keeps first-seen order.
    let mut hidden: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut push = |path: PathBuf| push_unique(&mut hidden, &mut seen, path);

    for rel in STANDARD_CREDENTIAL_PATHS {
        if let Some(target) = hide_target(&home.join(rel), &home_canon) {
            push(target);
        }
    }
    // Registry logins at an env-selected location: podman and skopeo read
    // `REGISTRY_AUTH_FILE`, docker reads `$DOCKER_CONFIG/config.json`.
    for (variable, child) in [
        ("REGISTRY_AUTH_FILE", None),
        ("DOCKER_CONFIG", Some("config.json")),
    ] {
        if let Some(raw) = env(variable) {
            let root = PathBuf::from(raw);
            if root.is_absolute() {
                let path = child.map_or(root.clone(), |child| root.join(child));
                if let Some(target) = hide_target(&path, &home_canon) {
                    push(target);
                }
            }
        }
    }
    let managed_secrets = crate::util::thegn_config_dir_for(os, env).join("secrets");
    if let Some(target) = hide_target(&managed_secrets, &home_canon) {
        push(target);
    }

    let env_home = |key: &str| {
        env(key).or_else(|| (key == "HOME").then(|| home.as_os_str().to_owned()))
    };
    let xdg_env = |key: &str| {
        if key == crate::util::THEGN_STATE_DIR_ENV {
            None
        } else {
            env_home(key)
        }
    };
    let mut thegn_roots = vec![
        crate::util::xdg_state_home_for(os, &env_home).join("thegn"),
        crate::util::xdg_state_home_for(os, &xdg_env).join("thegn"),
        crate::util::xdg_data_home_for(os, &env_home).join("thegn"),
    ];
    if let Some(data_home) = crate::util::instance_root_for(
        os,
        &env_home,
        crate::util::THEGN_DATA_DIR_ENV,
    ) {
        thegn_roots.push(data_home.join("thegn"));
    }
    for root in thegn_roots {
        hide_thegn_tree(&root, &home_canon, &mut push);
    }

    let mut atuin_roots = vec![home.join(".atuin"), home.join(".atuin/data")];
    if let Some(data) = crate::sandbox_mounts::atuin_data_dir(home, env) {
        atuin_roots.push(data);
    }
    for (variable, child) in [
        ("ATUIN_HOME", Some("data")),
        ("ATUIN_DATA_DIR", None),
        ("XDG_DATA_HOME", Some("atuin")),
    ] {
        if let Some(raw) = env(variable) {
            let root = PathBuf::from(raw);
            if root.is_absolute() {
                atuin_roots.push(child.map_or(root.clone(), |child| root.join(child)));
                if variable == "ATUIN_HOME" {
                    atuin_roots.push(root);
                }
            }
        }
    }
    atuin_roots.push(home.join(".local/share/atuin"));
    for root in atuin_roots {
        for name in ["key", "session", "meta.db"] {
            push_sqlite_credential(&mut push, &root.join(name), &home_canon);
        }
    }
    let config_path = crate::sandbox_mounts::atuin_config_path(home, env);
    let config = config_path
        .as_ref()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|contents| toml::from_str::<toml::Value>(&contents).ok());
    let config_base = config_path
        .as_deref()
        .and_then(Path::parent)
        .unwrap_or(home);
    let configured_key = config
        .as_ref()
        .and_then(|value| value.get("key_path"))
        .and_then(toml::Value::as_str)
        .map(PathBuf::from);
    for path in [env("ATUIN_KEY_PATH").map(PathBuf::from), configured_key]
        .into_iter()
        .flatten()
    {
        push_sqlite_credential(
            &mut push,
            &resolve_atuin_path(path, config_base, home),
            &home_canon,
        );
    }
    let configured_meta = config
        .as_ref()
        .and_then(|value| value.get("meta"))
        .and_then(|meta| meta.get("db_path"))
        .and_then(toml::Value::as_str)
        .map(PathBuf::from);
    for path in [
        env("ATUIN_META__DB_PATH").map(PathBuf::from),
        configured_meta,
    ]
    .into_iter()
    .flatten()
    {
        push_sqlite_credential(
            &mut push,
            &resolve_atuin_path(path, config_base, home),
            &home_canon,
        );
    }

    let active_profile = active_profile.map(crate::profile::normalize_name);
    for root in [".config/thegn/profiles", ".thegn/profiles"] {
        hide_profile_siblings(
            &home.join(root),
            active_profile.as_deref(),
            None,
            &home_canon,
            &mut push,
        );
    }
    hide_profile_siblings(
        &home.join(".claude-profiles"),
        None,
        claude_config_dir,
        &home_canon,
        &mut push,
    );

    if os == HostOs::MacOs {
        for rel in MACOS_CREDENTIAL_PATHS {
            if let Some(target) = hide_target(&home.join(rel), &home_canon) {
                push(target);
            }
        }

        let groups = home.join("Library/Group Containers");
        if let Ok(entries) = std::fs::read_dir(&groups) {
            for entry in entries.flatten().take(MAX_SCAN) {
                if !entry
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".com.1password")
                    || !entry
                        .file_type()
                        .is_ok_and(|kind| kind.is_dir() && !kind.is_symlink())
                {
                    continue;
                }
                if let Some(target) = hide_target(&entry.path(), &home_canon) {
                    push(target);
                }
            }
        }
    }

    let ssh = home.join(".ssh");
    if let Ok(entries) = std::fs::read_dir(&ssh) {
        for entry in entries.flatten().take(MAX_SCAN) {
            let name = entry.file_name();
            if ssh_entry_is_public(&name.to_string_lossy()) {
                continue;
            }
            if let Some(target) = hide_target(&ssh.join(&name), &home_canon) {
                push(target);
            }
        }
    }

    let canon = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let worktree = canon(worktree);
    let common = git_common.map(canon);
    let repo_root = common.as_ref().map(|common| {
        if common.file_name().is_some_and(|name| name == ".git") {
            common
                .parent()
                .map_or_else(|| common.clone(), Path::to_path_buf)
        } else {
            common.clone()
        }
    });
    let mut keep: Vec<&Path> = vec![worktree.as_path()];
    keep.extend(common.as_deref());
    keep.extend(repo_root.as_deref());
    let mut parents: Vec<&Path> = Vec::new();
    for parent in [
        worktree.parent(),
        repo_root.as_deref().and_then(Path::parent),
    ]
    .into_iter()
    .flatten()
    {
        if parent.starts_with(&home_canon) && !parents.contains(&parent) {
            parents.push(parent);
        }
    }
    for parent in parents {
        let Ok(entries) = std::fs::read_dir(parent) else {
            continue;
        };
        for entry in entries.flatten().take(MAX_SCAN) {
            // Dot-named entries are dotfiles (a git-managed `~/.config`, shell
            // plugin clones), never sibling projects; hiding them would break
            // the shell.
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let path = entry.path();
            if !path.is_dir() || !is_repository(&path) {
                continue;
            }
            let Some(target) = hide_target(&path, &home_canon) else {
                continue;
            };
            // The worktree, its main checkout and its common dir stay visible,
            // and so does any directory that contains one of them.
            if keep.iter().any(|kept| kept.starts_with(&target)) {
                continue;
            }
            push(target);
        }
    }

    hidden
}

// Append `item` only if it is new, keeping first-seen order in `items` while
// keeping de-duplication O(1) via `seen`.
fn push_unique<T>(items: &mut Vec<T>, seen: &mut HashSet<T>, item: T)
where
    T: Clone + Eq + Hash,
{
    if seen.insert(item.clone()) {
        items.push(item);
    }
}

fn resolve_atuin_path(path: PathBuf, base: &Path, home: &Path) -> PathBuf {
    if path == Path::new("~") {
        home.to_path_buf()
    } else if let Ok(relative) = path.strip_prefix("~/") {
        home.join(relative)
    } else if path.is_absolute() {
        path
    } else {
        base.join(path)
    }
}

fn push_sqlite_credential(push: &mut impl FnMut(PathBuf), path: &Path, home_canon: &Path) {
    // Append the suffix to the native OS string: `Path::display` is lossy, so
    // a non-UTF-8 path would name a sidecar that does not exist.
    let sidecar = |suffix: &str| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    for candidate in [
        path.to_path_buf(),
        sidecar("-wal"),
        sidecar("-shm"),
        sidecar("-journal"),
    ] {
        if let Some(target) = hide_target(&candidate, home_canon) {
            push(target);
        }
    }
}

fn hide_profile_siblings(
    root: &Path,
    active_name: Option<&str>,
    active_path: Option<&Path>,
    home_canon: &Path,
    push: &mut impl FnMut(PathBuf),
) {
    let active_path = active_path.and_then(|path| path.canonicalize().ok());
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten().take(MAX_SCAN) {
        let name = entry.file_name();
        let path = entry.path();
        let Some(target) = hide_target(&path, home_canon) else {
            continue;
        };
        let is_active_name = active_name.is_some_and(|active| name.to_string_lossy() == active);
        let is_active_path = active_path
            .as_deref()
            .is_some_and(|active| active.starts_with(&target));
        if !is_active_name && !is_active_path {
            push(target);
        }
    }
}

/// Entries below a thegn root hidden one level deeper, because a pane's
/// explicit mount can live inside them: `accounts/<provider>/<account>` and
/// `lead-harness/<id>`.
const THEGN_NESTED_MOUNT_ROOTS: &[(&str, usize)] = &[("accounts", 2), ("lead-harness", 1)];

fn hide_thegn_tree(root: &Path, home_canon: &Path, push: &mut impl FnMut(PathBuf)) {
    if let Some(target) = hide_target(root, home_canon) {
        push(target);
    }
    if !std::fs::symlink_metadata(root).is_ok_and(|metadata| metadata.file_type().is_dir()) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten().take(MAX_SCAN) {
        if let Some(target) = hide_target(&entry.path(), home_canon) {
            push(target);
        }
    }
    for (name, depth) in THEGN_NESTED_MOUNT_ROOTS {
        let mut level = vec![root.join(*name)];
        for _ in 1..=*depth {
            let mut next = Vec::new();
            for dir in level {
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for entry in entries.flatten().take(MAX_SCAN) {
                    let Ok(kind) = entry.file_type() else {
                        continue;
                    };
                    if kind.is_symlink() {
                        continue;
                    }
                    if let Some(target) = hide_target(&entry.path(), home_canon) {
                        push(target);
                    }
                    if kind.is_dir() {
                        next.push(entry.path());
                    }
                }
            }
            level = next;
        }
    }
}

/// The masks for `hidden` (canonical host paths) as seen through `mounts`
/// (`(host, dest)` pairs), reading each path's kind from the host and
/// canonicalizing each mount host, so a `$HOME` reached through a system link
/// (`/home -> /var/home`) still matches. A hidden path at or above an explicit
/// mount destination is not masked (see the module docs). Shared by the bwrap
/// argv and the local OCI argv.
pub(crate) fn host_hidden_masks(
    hidden: &[PathBuf],
    mounts: &[(&Path, &Path)],
    explicit_dests: &[&Path],
) -> Vec<EscapeMask> {
    if hidden.is_empty() {
        return Vec::new();
    }
    let paths: Vec<(PathBuf, EscapeKind)> = hidden
        .iter()
        .filter_map(|path| {
            let kind = crate::sandbox_runtime_escape::kind_from_metadata(
                std::fs::symlink_metadata(path).ok().as_ref(),
            )?;
            Some((path.clone(), kind))
        })
        .collect();
    let canonical_hosts: Vec<PathBuf> = mounts
        .iter()
        .map(|(host, _)| std::fs::canonicalize(host).unwrap_or_else(|_| host.to_path_buf()))
        .collect();
    let canonical_refs: Vec<(&Path, &Path)> = canonical_hosts
        .iter()
        .zip(mounts)
        .map(|(host, (_, dest))| (host.as_path(), *dest))
        .collect();
    // `seen` mirrors `masks` so de-duplication stays linear: one mask per
    // hidden path, and `hidden` can hold thousands of sibling repositories.
    let mut masks = Vec::new();
    let mut seen: HashSet<EscapeMask> = HashSet::new();
    for (path, kind) in &paths {
        for (index, (host, dest)) in canonical_refs.iter().enumerate() {
            let Ok(relative) = path.strip_prefix(host) else {
                continue;
            };
            let translated = if relative.as_os_str().is_empty() {
                dest.to_path_buf()
            } else {
                dest.join(relative)
            };
            // A later directory bind can completely cover this translation.
            // Skip only this route; another bind that exposes the same host
            // credential still gets its own mask below.
            if canonical_refs
                .iter()
                .skip(index + 1)
                .any(|(_, later_dest)| {
                    later_dest != dest
                        && translated.starts_with(later_dest)
                        && later_dest.starts_with(dest)
                })
            {
                continue;
            }
            let route = [(*host, *dest)];
            for mask in crate::sandbox_runtime_escape::plan_escape_masks(
                &[(path.clone(), *kind)],
                &route,
                explicit_dests,
            ) {
                push_unique(&mut masks, &mut seen, mask);
            }
        }
    }
    masks
}

/// The `systemd-run` properties hiding `hidden`: one `InaccessiblePaths=` per
/// path, skipping a path that contains the worktree or a mount destination
/// (making it inaccessible would hide them) or that systemd cannot parse.
/// `hidden` is canonical, so the worktree and each destination are compared
/// both as given and canonicalized: a `$HOME` reached through a system link
/// (`/home -> /var/home`) still keeps its explicit mounts visible.
pub(crate) fn systemd_hidden_props(
    hidden: &[PathBuf],
    worktree: &Path,
    mount_dests: &[&Path],
) -> Vec<String> {
    let mut kept: Vec<PathBuf> = Vec::with_capacity(2 * (mount_dests.len() + 1));
    for path in std::iter::once(worktree).chain(mount_dests.iter().copied()) {
        kept.push(path.to_path_buf());
        if let Ok(canon) = std::fs::canonicalize(path) {
            kept.push(canon);
        }
    }
    hidden
        .iter()
        .filter(|path| {
            path.to_str()
                .is_some_and(|path| crate::sandbox_mounts::systemd_path_refusal(path).is_none())
        })
        .filter(|path| !kept.iter().any(|kept| kept.starts_with(path.as_path())))
        .filter_map(|path| {
            path.to_str()
                .map(|path| format!("InaccessiblePaths=-{path}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        HostOs, MACOS_CREDENTIAL_PATHS, MAX_SCAN, STANDARD_CREDENTIAL_PATHS, host_hidden_masks,
        push_unique, ssh_entry_is_public, standard_hidden_paths, standard_hidden_paths_with_env,
        systemd_hidden_props,
    };
    use crate::sandbox_runtime_escape::EscapeMask;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture {
        _temp: tempfile::TempDir,
        home: PathBuf,
        worktree: PathBuf,
        common: PathBuf,
    }

    /// A home with credentials, an `~/.ssh`, a main checkout `code/app` with a
    /// linked worktree under `wt/app/lane`, and sibling repositories in both
    /// parents.
    fn fixture() -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap().join("home");
        for dir in [
            ".aws",
            ".config/gcloud",
            ".config/gh",
            ".config/thegn/profiles/other",
            ".thegn/profiles/other",
            ".keychain",
            "Library/Keychains",
            ".gnupg/private-keys-v1.d",
            ".claude-profiles/other",
            ".ssh",
            ".claude/todos",
            ".config/nvim/.git",
            "code/app/.git",
            "code/other/.git",
            "code/notes",
            "code/bare.git/objects",
            "wt/app/lane",
            "wt/app/other-lane",
        ] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        for file in [
            ".netrc",
            ".docker/config.json",
            ".ssh/id_ed25519",
            ".ssh/id_ed25519.pub",
            ".ssh/known_hosts",
            ".ssh/config",
            "code/bare.git/HEAD",
            "wt/app/lane/.git",
            "wt/app/other-lane/.git",
        ] {
            let path = home.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"x").unwrap();
        }
        Fixture {
            worktree: home.join("wt/app/lane"),
            common: home.join("code/app/.git"),
            home,
            _temp: temp,
        }
    }

    fn hidden(f: &Fixture) -> Vec<PathBuf> {
        standard_hidden_paths(
            &f.home,
            HostOs::Linux,
            &f.worktree,
            Some(f.common.as_path()),
            None,
            None,
        )
    }

    #[test]
    fn thegn_state_and_data_roots_are_hidden() {
        let f = fixture();
        let state = f.home.join(".local/state/thegn");
        let data = f.home.join(".local/share/thegn");
        std::fs::create_dir_all(state.join("run")).unwrap();
        std::fs::create_dir_all(data.join("voice")).unwrap();
        std::fs::write(state.join("thegn.db"), b"credential").unwrap();
        let hidden = standard_hidden_paths_with_env(
            &f.home,
            HostOs::Linux,
            &f.worktree,
            Some(&f.common),
            None,
            None,
            &|_: &str| None,
        );
        for path in [&state, &state.join("thegn.db"), &data] {
            assert!(hidden.contains(path), "{path:?} not hidden: {hidden:?}");
        }
    }

    #[test]
    fn relocated_xdg_state_home_thegn_is_hidden() {
        let f = fixture();
        let state = f.home.join("st/thegn");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("x"), b"credential").unwrap();
        let env = |key: &str| -> Option<std::ffi::OsString> {
            (key == "XDG_STATE_HOME").then(|| f.home.join("st").into_os_string())
        };
        let hidden = standard_hidden_paths_with_env(
            &f.home,
            HostOs::Linux,
            &f.worktree,
            Some(&f.common),
            None,
            None,
            &env,
        );
        assert!(hidden.contains(&state), "{hidden:?}");
    }

    #[test]
    fn instance_and_shell_state_thegn_roots_are_hidden() {
        let f = fixture();
        let instance_state = f.home.join("instances/dev/state");
        let shell_state = f.home.join(".local/state/thegn");
        std::fs::create_dir_all(&instance_state.join("thegn")).unwrap();
        std::fs::create_dir_all(&shell_state).unwrap();
        let env = |key: &str| -> Option<std::ffi::OsString> {
            (key == "THEGN_STATE_DIR").then(|| instance_state.clone().into_os_string())
        };
        let hidden = standard_hidden_paths_with_env(
            &f.home,
            HostOs::Linux,
            &f.worktree,
            Some(&f.common),
            None,
            None,
            &env,
        );
        for path in [instance_state.join("thegn"), shell_state] {
            assert!(hidden.contains(&path), "{path:?} not hidden: {hidden:?}");
        }
    }

    #[test]
    fn managed_account_siblings_hidden_one_level_down() {
        let f = fixture();
        let state = f.home.join(".local/state/thegn");
        for path in [
            "accounts/claude/work",
            "accounts/claude/personal",
            "accounts/codex/work",
        ] {
            std::fs::create_dir_all(state.join(path)).unwrap();
        }
        let hidden = standard_hidden_paths_with_env(
            &f.home,
            HostOs::Linux,
            &f.worktree,
            Some(&f.common),
            None,
            None,
            &|_: &str| None,
        );
        for path in [
            "accounts/claude",
            "accounts/codex",
            "accounts/claude/work",
            "accounts/claude/personal",
            "accounts/codex/work",
        ] {
            assert!(hidden.contains(&state.join(path)), "{path}: {hidden:?}");
        }
    }

    /// An environment lookup with only a fixture-local `THEGN_CONFIG_DIR`, so
    /// host environment overrides cannot add paths to a hidden list.
    fn isolated_env(home: &Path) -> impl Fn(&str) -> Option<std::ffi::OsString> + 'static {
        let config_dir = home.join(".config/thegn").into_os_string();
        move |key| {
            if key == "THEGN_CONFIG_DIR" {
                Some(config_dir.clone())
            } else {
                None
            }
        }
    }

    #[test]
    fn credential_locations_are_hidden() {
        let f = fixture();
        std::fs::create_dir_all(f.home.join(".config/thegn/secrets")).unwrap();
        std::fs::write(f.home.join(".config/thegn/seal.key"), b"seal-key").unwrap();
        let h = hidden(&f);
        for rel in [
            ".aws",
            ".config/gcloud",
            ".config/gh",
            ".netrc",
            ".docker/config.json",
            ".keychain",
            ".gnupg",
            ".config/thegn/secrets",
            ".config/thegn/seal.key",
        ] {
            assert!(h.contains(&f.home.join(rel)), "{rel} missing from {h:?}");
        }
        // Absent entries add nothing; the agent's own login stays readable.
        assert!(!h.contains(&f.home.join(".kube")));
        assert!(
            !h.iter().any(|p| p.starts_with(f.home.join(".claude"))),
            "{h:?}"
        );
        assert!(!STANDARD_CREDENTIAL_PATHS.contains(&".claude"));
        for rel in [
            ".config/thegn/profiles/other",
            ".thegn/profiles/other",
            ".claude-profiles/other",
        ] {
            assert!(h.contains(&f.home.join(rel)), "{rel} missing from {h:?}");
        }
    }

    #[test]
    fn active_profiles_stay_visible_and_sibling_profiles_are_hidden() {
        let f = fixture();
        for rel in [
            ".config/thegn/profiles/work",
            ".thegn/profiles/work",
            ".claude-profiles/work",
        ] {
            std::fs::create_dir_all(f.home.join(rel)).unwrap();
        }
        let claude_home = f.home.join(".claude-profiles/work");
        let h = standard_hidden_paths(
            &f.home,
            HostOs::Linux,
            &f.worktree,
            Some(f.common.as_path()),
            Some(" WORK "),
            Some(&claude_home),
        );
        for rel in [
            ".config/thegn/profiles/work",
            ".thegn/profiles/work",
            ".claude-profiles/work",
        ] {
            assert!(!h.contains(&f.home.join(rel)), "active {rel} hidden: {h:?}");
        }
        for rel in [
            ".config/thegn/profiles/other",
            ".thegn/profiles/other",
            ".claude-profiles/other",
        ] {
            assert!(
                h.contains(&f.home.join(rel)),
                "sibling {rel} not hidden: {h:?}"
            );
        }
    }

    #[test]
    fn mounting_one_profile_does_not_unmask_other_profiles() {
        let f = fixture();
        let h = hidden(&f);
        let home = f.home.as_path();
        let active = f.home.join(".config/thegn/profiles/other");
        let masks = host_hidden_masks(&h, &[(home, home)], &[home, active.as_path()]);
        assert!(
            masks.contains(&EscapeMask::Tmpfs(f.home.join(".thegn/profiles/other"))),
            "explicit mount of one profile removed sibling masks: {masks:?}"
        );
        assert!(
            masks.contains(&EscapeMask::Tmpfs(f.home.join(".claude-profiles/other"))),
            "explicit mount of one profile removed Claude sibling masks: {masks:?}"
        );
    }

    #[test]
    fn macos_hidden_paths_include_library_keychains() {
        let f = fixture();
        let expected = [
            "Library/Keychains",
            "Library/Cookies",
            "Library/Safari",
            "Library/Mail",
            "Library/Messages",
            "Library/Calendars",
            "Library/Application Support/AddressBook",
            "Library/Application Support/Google/Chrome",
            "Library/Application Support/Chromium",
            "Library/Application Support/BraveSoftware",
            "Library/Application Support/Firefox",
            "Library/Application Support/Microsoft Edge",
            "Library/Application Support/Arc",
            "Library/Containers/com.apple.Safari",
            "Library/Application Support/1Password",
            "Library/Containers/com.bitwarden.desktop",
            "Library/Application Support/gh",
            "Library/Application Support/com.docker.docker",
        ];
        for rel in expected {
            std::fs::create_dir_all(f.home.join(rel)).unwrap();
        }
        let h = standard_hidden_paths(
            &f.home,
            HostOs::MacOs,
            &f.worktree,
            Some(f.common.as_path()),
            None,
            None,
        );
        for rel in expected {
            assert!(h.contains(&f.home.join(rel)), "{rel} missing from {h:?}");
        }
        let home = f.home.as_path();
        let masks = host_hidden_masks(&h, &[(home, home)], &[]);
        assert!(
            masks.contains(&EscapeMask::Tmpfs(
                f.home.join("Library/Application Support/Google/Chrome")
            )),
            "Application Support path was not preserved: {masks:?}"
        );
    }

    #[test]
    fn macos_hidden_paths_scan_group_containers_bounded() {
        let f = fixture();
        let groups = f.home.join("Library/Group Containers");
        std::fs::create_dir_all(&groups).unwrap();
        for index in 0..=MAX_SCAN {
            std::fs::create_dir(groups.join(format!("{index}.com.1password"))).unwrap();
        }
        #[cfg(unix)]
        {
            let outside = f.home.join("outside.com.1password");
            std::fs::create_dir(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, groups.join("linked.com.1password")).unwrap();
        }
        let h = standard_hidden_paths(
            &f.home,
            HostOs::MacOs,
            &f.worktree,
            Some(f.common.as_path()),
            None,
            None,
        );
        let group_paths = h
            .iter()
            .filter(|path| {
                path.to_string_lossy()
                    .contains("/Library/Group Containers/")
            })
            .count();
        assert!(group_paths <= MAX_SCAN, "scanned {group_paths} groups");
        #[cfg(unix)]
        assert!(!h.contains(&f.home.join("outside.com.1password")));
    }

    #[test]
    fn linux_hidden_paths_unchanged() {
        let f = fixture();
        for rel in MACOS_CREDENTIAL_PATHS {
            std::fs::create_dir_all(f.home.join(rel)).unwrap();
        }
        let group = f.home.join("Library/Group Containers/team.com.1password");
        std::fs::create_dir_all(&group).unwrap();
        let h = standard_hidden_paths(
            &f.home,
            HostOs::Linux,
            &f.worktree,
            Some(f.common.as_path()),
            None,
            None,
        );
        for rel in MACOS_CREDENTIAL_PATHS {
            assert!(!h.contains(&f.home.join(rel)), "{rel} hidden on Linux");
        }
        assert!(!h.contains(&group));
        assert!(h.contains(&f.home.join(".aws")));
    }

    #[test]
    fn standard_hides_atuin_credentials_in_modern_legacy_and_env_selected_data() {
        let f = fixture();
        let modern = f.home.join(".atuin/data");
        let legacy = f.home.join(".local/share/atuin");
        let custom = f.home.join("custom-atuin");
        for root in [&modern, &legacy, &custom] {
            std::fs::create_dir_all(root).unwrap();
            std::fs::write(root.join("key"), "secret").unwrap();
            std::fs::write(root.join("session"), "token").unwrap();
        }
        let configured_key = f.home.join("configured-key.bin");
        let configured_meta = f.home.join("configured-meta.sqlite");
        let env_key = f.home.join("env-key.bin");
        let env_meta = f.home.join("env-meta.sqlite");
        std::fs::write(&configured_key, "private-key").unwrap();
        std::fs::write(&configured_meta, "private-meta").unwrap();
        std::fs::write(&env_key, "env-private-key").unwrap();
        std::fs::write(&env_meta, "env-private-meta").unwrap();
        std::fs::write(format!("{}-wal", configured_meta.display()), "sidecar").unwrap();
        std::fs::write(
            f.home.join(".atuin/config.toml"),
            "key_path = \"~/configured-key.bin\"\n[meta]\ndb_path = \"~/configured-meta.sqlite\"\n",
        )
        .unwrap();
        let env = |key: &str| match key {
            "ATUIN_DATA_DIR" => Some(custom.as_os_str().to_owned()),
            "ATUIN_KEY_PATH" => Some(env_key.as_os_str().to_owned()),
            "ATUIN_META__DB_PATH" => Some(env_meta.as_os_str().to_owned()),
            _ => None,
        };
        let hidden = standard_hidden_paths_with_env(
            &f.home,
            HostOs::Linux,
            &f.worktree,
            Some(&f.common),
            None,
            None,
            &env,
        );
        for path in [
            modern.join("key"),
            modern.join("session"),
            legacy.join("key"),
            legacy.join("session"),
            custom.join("key"),
            custom.join("session"),
            configured_key.clone(),
            configured_meta.clone(),
            env_key.clone(),
            env_meta.clone(),
            f.home.join("configured-meta.sqlite-wal"),
        ] {
            assert!(hidden.contains(&path), "{path:?} not hidden");
        }
        let home = f.home.as_path();
        let masks = host_hidden_masks(&hidden, &[(home, home)], &[]);
        assert!(masks.contains(&EscapeMask::NullBind(modern.join("key"))));
        assert!(masks.contains(&EscapeMask::NullBind(legacy.join("session"))));
        assert!(masks.contains(&EscapeMask::NullBind(configured_key)));
        assert!(masks.contains(&EscapeMask::NullBind(configured_meta)));
        assert!(
            !hidden.contains(&modern),
            "history directory must remain accessible"
        );
    }

    #[test]
    fn container_registry_logins_are_hidden_at_default_and_env_locations() {
        let f = fixture();
        let podman = f.home.join(".config/containers/auth.json");
        std::fs::create_dir_all(podman.parent().unwrap()).unwrap();
        std::fs::write(&podman, b"{\"auths\":{}}").unwrap();
        let h = hidden(&f);
        assert!(h.contains(&podman), "{h:?}");
        let home = f.home.as_path();
        let masks = host_hidden_masks(&h, &[(home, home)], &[]);
        assert!(masks.contains(&EscapeMask::NullBind(podman)), "{masks:?}");

        let registry_auth = f.home.join("registry/auth.json");
        let docker_dir = f.home.join("docker-alt");
        std::fs::create_dir_all(registry_auth.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&docker_dir).unwrap();
        std::fs::write(&registry_auth, b"{}").unwrap();
        std::fs::write(docker_dir.join("config.json"), b"{}").unwrap();
        let env = |key: &str| match key {
            "REGISTRY_AUTH_FILE" => Some(registry_auth.as_os_str().to_owned()),
            "DOCKER_CONFIG" => Some(docker_dir.as_os_str().to_owned()),
            _ => None,
        };
        let h = standard_hidden_paths_with_env(
            &f.home,
            HostOs::Linux,
            &f.worktree,
            Some(&f.common),
            None,
            None,
            &env,
        );
        assert!(h.contains(&registry_auth), "{h:?}");
        assert!(h.contains(&docker_dir.join("config.json")), "{h:?}");
        assert!(!h.contains(&docker_dir), "only the login file is hidden");
    }

    #[test]
    fn ssh_private_entries_are_hidden_and_public_ones_stay() {
        let f = fixture();
        let h = hidden(&f);
        assert!(h.contains(&f.home.join(".ssh/id_ed25519")), "{h:?}");
        for public in ["id_ed25519.pub", "known_hosts", "config"] {
            assert!(!h.contains(&f.home.join(".ssh").join(public)), "{public}");
        }
        assert!(!h.contains(&f.home.join(".ssh")));
        assert!(ssh_entry_is_public("known_hosts.old"));
        assert!(ssh_entry_is_public("work.pub"));
        assert!(!ssh_entry_is_public("id_rsa"));
        assert!(!ssh_entry_is_public("agent.sock"));
    }

    #[test]
    fn sibling_repositories_are_hidden_but_the_worktree_and_checkout_stay() {
        let f = fixture();
        let h = hidden(&f);
        assert!(h.contains(&f.home.join("code/other")), "{h:?}");
        assert!(h.contains(&f.home.join("code/bare.git")), "{h:?}");
        assert!(h.contains(&f.home.join("wt/app/other-lane")), "{h:?}");
        for kept in ["code/app", "wt/app/lane", "code/notes", ".config/nvim"] {
            assert!(!h.contains(&f.home.join(kept)), "{kept} hidden: {h:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sibling_repository_with_non_utf8_name_stays_lossless_through_mask_planning() {
        use std::os::unix::ffi::OsStrExt;

        let f = fixture();
        let sibling = f
            .home
            .join("code")
            .join(std::ffi::OsStr::from_bytes(b"caf\xff"));
        std::fs::create_dir_all(sibling.join(".git")).unwrap();
        let h = hidden(&f);
        assert!(h.contains(&sibling), "non-UTF-8 path was lost: {h:?}");

        let home = f.home.as_path();
        let masks = host_hidden_masks(&h, &[(home, home)], &[]);
        assert!(
            masks.contains(&EscapeMask::Tmpfs(sibling)),
            "non-UTF-8 path was not masked: {masks:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn hidden_credentials_under_non_utf8_home_keep_their_native_paths() {
        use std::os::unix::ffi::OsStrExt;

        let f = fixture();
        let home = f
            .home
            .parent()
            .unwrap()
            .join(std::ffi::OsStr::from_bytes(b"home-\xff"));
        std::fs::create_dir_all(home.join(".aws")).unwrap();
        let worktree = home.join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();

        let hidden = standard_hidden_paths(&home, HostOs::Linux, &worktree, None, None, None);
        assert!(
            hidden.contains(&home.join(".aws")),
            "path was lost: {hidden:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn atuin_sqlite_sidecars_under_non_utf8_home_are_hidden() {
        use std::os::unix::ffi::OsStrExt;

        let f = fixture();
        let home = f
            .home
            .parent()
            .unwrap()
            .join(std::ffi::OsStr::from_bytes(b"home-\xfe"));
        let data = home.join(".atuin/data");
        std::fs::create_dir_all(&data).unwrap();
        for name in ["meta.db", "meta.db-wal", "meta.db-shm", "key-journal"] {
            std::fs::write(data.join(name), b"secret").unwrap();
        }
        let worktree = home.join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();

        let hidden = standard_hidden_paths_with_env(
            &home,
            HostOs::Linux,
            &worktree,
            None,
            None,
            None,
            &|_: &str| None,
        );
        for name in ["meta.db", "meta.db-wal", "meta.db-shm", "key-journal"] {
            assert!(
                hidden.contains(&data.join(name)),
                "{name} not hidden: {hidden:?}"
            );
        }
    }

    #[test]
    fn a_worktree_directly_in_home_hides_only_non_dot_sibling_repos() {
        let f = fixture();
        std::fs::create_dir_all(f.home.join("proj/.git")).unwrap();
        std::fs::create_dir_all(f.home.join("neighbour/.git")).unwrap();
        let proj = f.home.join("proj");
        let proj_git = proj.join(".git");
        let h = standard_hidden_paths(
            &f.home,
            HostOs::Linux,
            &proj,
            Some(proj_git.as_path()),
            None,
            None,
        );
        assert!(h.contains(&f.home.join("neighbour")), "{h:?}");
        assert!(!h.contains(&f.home.join("proj")));
        assert!(!h.contains(&f.home.join(".config/nvim")));
        assert!(!h.contains(&f.home));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_credential_is_hidden_at_its_target_and_home_never() {
        let f = fixture();
        let elsewhere = f.home.join("vault/aws");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::remove_dir_all(f.home.join(".aws")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, f.home.join(".aws")).unwrap();
        // A credential link to home itself must not hide home.
        std::os::unix::fs::symlink(&f.home, f.home.join(".azure")).unwrap();
        let h = hidden(&f);
        assert!(h.contains(&elsewhere), "{h:?}");
        assert!(!h.contains(&f.home), "{h:?}");
    }

    #[test]
    fn a_relative_home_hides_nothing() {
        assert!(
            standard_hidden_paths(
                Path::new("home"),
                HostOs::Linux,
                Path::new("/wt"),
                None,
                None,
                None,
            )
            .is_empty()
        );
    }

    #[test]
    fn masks_translate_through_the_home_bind_and_honour_explicit_mounts() {
        let f = fixture();
        let h = hidden(&f);
        let home = f.home.as_path();
        let gh = f.home.join(".config/gh");
        let wt = f.worktree.as_path();
        let masks = host_hidden_masks(&h, &[(home, home)], &[home, wt]);
        assert!(
            masks.contains(&EscapeMask::Tmpfs(f.home.join(".aws"))),
            "{masks:?}"
        );
        assert!(masks.contains(&EscapeMask::NullBind(f.home.join(".netrc"))));
        assert!(masks.contains(&EscapeMask::NullBind(f.home.join(".ssh/id_ed25519"))));
        assert!(masks.contains(&EscapeMask::Tmpfs(gh.clone())));
        assert!(masks.contains(&EscapeMask::Tmpfs(f.home.join("code/other"))));
        // An explicit mount of `~/.config/gh` (a bundle identity) keeps it.
        let honoured = host_hidden_masks(&h, &[(home, home)], &[home, wt, gh.as_path()]);
        assert!(!honoured.contains(&EscapeMask::Tmpfs(gh)), "{honoured:?}");
        // Nothing binds the home: nothing to mask.
        let other = Path::new("/nonexistent-bind");
        assert!(host_hidden_masks(&h, &[(other, other)], &[]).is_empty());
        assert!(host_hidden_masks(&[], &[(home, home)], &[]).is_empty());
    }

    #[test]
    fn systemd_props_skip_paths_holding_the_worktree_or_a_mount() {
        let hidden = vec![
            PathBuf::from("/home/u/.aws"),
            PathBuf::from("/home/u/code/other"),
            PathBuf::from("/home/u/code"),
            PathBuf::from("/home/u/bad path"),
        ];
        let props = systemd_hidden_props(
            &hidden,
            Path::new("/home/u/code/app"),
            &[Path::new("/home/u/code/other/lib")],
        );
        assert_eq!(props, vec!["InaccessiblePaths=-/home/u/.aws".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn systemd_props_keep_a_mount_reached_through_a_linked_home() {
        // `/home -> /var/home`: hidden paths are canonical, the worktree and
        // mount destinations are spelled through the link.
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().canonicalize().unwrap().join("var-home");
        std::fs::create_dir_all(real.join("code/other/lib")).unwrap();
        std::fs::create_dir_all(real.join("code/app")).unwrap();
        std::fs::create_dir_all(real.join(".aws")).unwrap();
        let link = temp.path().canonicalize().unwrap().join("home");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let hidden = vec![real.join(".aws"), real.join("code/other")];
        let dest = link.join("code/other/lib");
        let props = systemd_hidden_props(&hidden, &link.join("code/app"), &[dest.as_path()]);
        assert_eq!(
            props,
            vec![format!(
                "InaccessiblePaths=-{}",
                real.join(".aws").display()
            )],
            "an explicit mount under a hidden sibling repo was made inaccessible"
        );
    }

    #[test]
    fn many_sibling_repositories_stay_linear_and_unique() {
        // Both scanned parents full (`2 * MAX_SCAN` sibling repositories): the
        // walk must keep one entry per sibling repository; `push_unique` usage
        // is pinned deterministically by `unique_insertion_stays_linear`.
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap().join("home");
        for parent in ["code", "wt"] {
            for index in 0..MAX_SCAN {
                std::fs::create_dir_all(home.join(parent).join(format!("repo-{index}/.git")))
                    .unwrap();
            }
        }
        let worktree = home.join("wt/repo-0");
        let common = home.join("code/repo-0/.git");
        let env = isolated_env(&home);
        let h = standard_hidden_paths_with_env(
            &home,
            HostOs::Linux,
            &worktree,
            Some(common.as_path()),
            None,
            None,
            &env,
        );
        let masks = host_hidden_masks(&h, &[(home.as_path(), home.as_path())], &[]);
        assert_eq!(h.len(), 2 * (MAX_SCAN - 1), "{} hidden", h.len());
        let unique: std::collections::HashSet<&PathBuf> = h.iter().collect();
        assert_eq!(unique.len(), h.len(), "duplicate hidden paths");
        assert_eq!(masks.len(), h.len());
    }

    #[derive(Clone, Eq)]
    struct CountingKey(usize);

    impl PartialEq for CountingKey {
        fn eq(&self, other: &Self) -> bool {
            EQUALITY_CHECKS.fetch_add(1, Ordering::Relaxed);
            self.0 == other.0
        }
    }

    impl std::hash::Hash for CountingKey {
        fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
            std::hash::Hash::hash(&self.0, state);
        }
    }

    static EQUALITY_CHECKS: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn unique_insertion_stays_linear() {
        // A `Vec::contains` de-duplication compares every new key with all
        // earlier keys, so inserting 2_000 unique keys costs ~2M equality
        // checks. The hash-set path compares only on the duplicate pass.
        const N: usize = 2_000;
        EQUALITY_CHECKS.store(0, Ordering::Relaxed);
        let mut items = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for value in (0..N).chain(0..N) {
            push_unique(&mut items, &mut seen, CountingKey(value));
        }
        assert_eq!(items.len(), N);
        assert!(items.iter().enumerate().all(|(index, key)| key.0 == index));
        let checks = EQUALITY_CHECKS.load(Ordering::Relaxed);
        assert!(
            checks < 8 * N,
            "unique insertion did {checks} equality checks for {N} keys"
        );
    }

    #[cfg(unix)]
    #[test]
    fn hidden_paths_keep_first_seen_order_and_drop_duplicates() {
        // Two credential links resolving to one target hide it once, at the
        // position of the first link.
        let f = fixture();
        let vault = f.home.join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        std::fs::remove_dir_all(f.home.join(".aws")).unwrap();
        std::os::unix::fs::symlink(&vault, f.home.join(".aws")).unwrap();
        std::os::unix::fs::symlink(&vault, f.home.join(".kube")).unwrap();
        let env = isolated_env(&f.home);
        let h = standard_hidden_paths_with_env(
            &f.home,
            HostOs::Linux,
            &f.worktree,
            Some(f.common.as_path()),
            None,
            None,
            &env,
        );
        assert_eq!(h.iter().filter(|path| **path == vault).count(), 1, "{h:?}");
        assert_eq!(h.first(), Some(&vault), "{h:?}");
        let gcloud = h.iter().position(|p| *p == f.home.join(".config/gcloud"));
        assert!(gcloud.is_some_and(|index| index > 0), "{h:?}");
        let home = f.home.as_path();
        // Repeated route: mask-level de-duplication must still produce one
        // mask per hidden path.
        let masks = host_hidden_masks(&h, &[(home, home), (home, home)], &[]);
        assert_eq!(masks.first(), Some(&EscapeMask::Tmpfs(vault)), "{masks:?}");
        assert_eq!(masks.len(), h.len(), "masks: {masks:?}");
        let unique: std::collections::HashSet<&EscapeMask> = masks.iter().collect();
        assert_eq!(unique.len(), masks.len(), "duplicate masks: {masks:?}");
    }
}
