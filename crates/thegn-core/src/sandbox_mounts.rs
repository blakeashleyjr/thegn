//! Host-toolchain, cache, and writable-carve-out mount builders for the local
//! (bwrap/systemd/OCI) sandbox backends.
//!
//! Extracted from `sandbox.rs` (which is at its god-file ratchet ceiling). These
//! functions turn "reuse the host toolchain" into a concrete list of
//! path-preserving [`Mount`]s: the read-only substrate ($HOME dotfiles,
//! `/nix/store`, FHS dirs, identity files), the read-write build caches, and —
//! under a read-only `$HOME` (the default sealed profile) — a narrow set of
//! read-write carve-outs so shell/tool state keeps working.

use crate::config::SandboxProfile;
use crate::sandbox::{Backend, BackendFamily, Mount, SandboxSpec};
use sha2::Digest as _;
use std::path::{Path, PathBuf};

/// Mounts that bring the host toolchain into an OCI container so the user's
/// real shell, dotfiles, and tools work identically inside the sandbox.
///
/// This is most useful on NixOS, where everything lives in `/nix/store` and
/// `/run/current-system/sw`, but the same logic also picks up conventional
/// FHS paths (`/usr`, `/lib`, `/bin`) on non-NixOS hosts.
///
/// Only paths that **exist on the host** at spec-build time are included —
/// the list is always a subset of what's actually present, never a wish list.
/// All mounts are **read-only** (the container should not modify host system
/// files).
/// `ro_home`: mount `$HOME` read-only (OCI, or any read-only-root profile) or
/// read-write (bwrap under `profile = "open"`).
/// See the comment on the home-directory section below.
pub fn host_toolchain_mounts() -> Vec<Mount> {
    host_toolchain_mounts_ro_home(true) // public API defaults to safe (ro)
}

pub fn host_toolchain_mounts_ro_home(ro_home: bool) -> Vec<Mount> {
    let home = std::env::var("HOME").unwrap_or_default();
    host_toolchain_mounts_at_home(&home, Some(ro_home))
}

/// The host-toolchain substrate with a sealed (private) `$HOME`: everything
/// [`host_toolchain_mounts_ro_home`] emits **except** the ambient `$HOME`, plus
/// the reviewed [`sealed_home_allowlist`] entries. The caller pairs this with a
/// tmpfs `$HOME` (bwrap `--tmpfs`, systemd `ProtectHome=tmpfs`; OCI never
/// mounted it) so nothing outside the allowlist exists in the guest.
pub fn host_toolchain_mounts_sealed_home() -> Vec<Mount> {
    let home = std::env::var("HOME").unwrap_or_default();
    let mut mounts = host_toolchain_mounts_at_home(&home, None);
    if !home.is_empty() {
        mounts.extend(sealed_home_allowlist(Path::new(&home)));
    }
    mounts
}

/// `home_ro`: `Some(ro)` mounts the ambient `$HOME` (read-only or read-write);
/// `None` withholds it entirely (sealed tiers).
/// `home` is passed in (not read from the environment here) so tests can pin it.
fn host_toolchain_mounts_at_home(home: &str, home_ro: Option<bool>) -> Vec<Mount> {
    let mut mounts = Vec::new();
    let home = home.to_string();

    let ro = |path: &str| Mount {
        host: path.to_string(),
        dest: path.to_string(),
        ro: true,
        cache: false,
    };

    let exists = |p: &str| std::path::Path::new(p).exists();

    // ── NixOS / Nix-on-anything paths ───────────────────────────────────────
    // /nix/store  — every binary, library, and config file Nix manages lives
    //               here. Mounting it ro brings in the shell ($SHELL resolves
    //               to a store path), starship, completions, dotfile symlink
    //               targets, etc. without any per-package enumeration.
    if exists("/nix/store") {
        mounts.push(ro("/nix/store"));
    }
    // /run/current-system — the stable generation symlinks:
    //   sw/bin/zsh, sw/share/zsh, etc. The container's $SHELL will resolve
    //   correctly once /nix/store is present.
    if exists("/run/current-system") {
        mounts.push(ro("/run/current-system"));
    }
    // /nix/var/nix/profiles — user profiles (alternative to per-user path).
    if exists("/nix/var/nix/profiles") {
        mounts.push(ro("/nix/var/nix/profiles"));
    }
    // /etc/profiles/per-user/<user> — per-user packages installed by
    // home-manager (e.g. zsh plugins, starship when not in system profile).
    if !home.is_empty() {
        let username = std::path::Path::new(&home)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if !username.is_empty() {
            let p = format!("/etc/profiles/per-user/{username}");
            if exists(&p) {
                mounts.push(ro(&p));
            }
        }
    }
    // /etc/static — NixOS-managed /etc entries (zshrc, zshenv, zprofile, …).
    if exists("/etc/static") {
        mounts.push(ro("/etc/static"));
    }

    // ── Conventional FHS paths (non-NixOS, or mixed systems) ────────────────
    // These are absent on pure NixOS (everything is in /nix) but present on
    // Ubuntu/Debian/Fedora/Arch and WSL; include them when they exist.
    for path in &["/usr", "/lib", "/lib64", "/bin"] {
        // Skip /bin and /lib if they're just symlinks into /usr (common on
        // modern FHS systems) to avoid duplicate mounts.
        let p = std::path::Path::new(path);
        if p.exists() && !p.is_symlink() {
            mounts.push(ro(path));
        }
    }

    // ── Identity/locale files every process expects ──────────────────────────
    // passwd/group are needed for getpwuid() (shell prompts, git author, etc.)
    // Overlaying the host files means the container sees the real username.
    for path in &[
        "/etc/passwd",
        "/etc/group",
        "/etc/hosts",
        "/etc/localtime",
        "/etc/resolv.conf",
        "/etc/zshrc", // NixOS system-wide zsh init (sourced by /etc/static/zshrc)
        "/etc/zshenv",
        "/etc/zprofile",
    ] {
        if exists(path) {
            mounts.push(ro(path));
        }
    }

    // ── User home directory (dotfiles) ───────────────────────────────────────
    // Mount $HOME so ~/.zshrc, ~/.config/starship.toml and similar dotfiles are
    // visible. On NixOS these are symlinks into /nix/store, so this
    // mount is complementary: symlink + /nix/store (target).
    //
    // ro_home controls read-only vs read-write:
    //   OCI (podman/docker) — always ro: the container runs as root in a foreign
    //     image; we expose dotfiles for reading but must not let root write to
    //     the host.
    //   bwrap/systemd under a read-only-root profile (hardened/sealed, the
    //     default) — ro: the whole point is that a sandboxed process can't reach
    //     out of the worktree and modify/delete host files. Writes tools expect
    //     (zsh history, zoxide, atuin) are carved back narrowly by
    //     `default_writable_carveouts()` (and by `[sandbox] mounts`).
    //   bwrap under `profile = "open"` — rw: the escape hatch, full host-parity
    //     writable $HOME.
    if let Some(ro_home) = home_ro
        && !home.is_empty()
        && exists(&home)
    {
        mounts.push(Mount {
            host: home.clone(),
            dest: home,
            ro: ro_home,
            cache: false,
        });
    }

    mounts
}

/// Host toolchain and package caches shared into a sandbox. They are mounted
/// **read-only**: the host later compiles, links and runs what they hold
/// (crate sources and build scripts, toolchains, package scripts), so sandboxed
/// code must not be able to plant anything in them. The hook-framework and
/// compiler caches (`prek`, `pre-commit`, `sccache`) are deliberately absent:
/// the host crate gives each sandbox a private writable copy instead.
pub fn auto_cache_mounts() -> Vec<Mount> {
    let home = std::env::var("HOME").unwrap_or_default();
    if home.is_empty() {
        return Vec::new();
    }
    let candidates = [
        ".cargo/registry",
        ".cargo/git",
        ".rustup",
        ".npm",
        ".cache/pnpm",
        ".cache/yarn",
        "go/pkg/mod",
        ".cache/go-build",
        ".cache/pip",
        ".cache/uv",
        ".m2/repository",
        ".gradle/caches",
        // Nix's client-side caches remain an explicit target-side convenience;
        // they do not authorize host evaluation or repository `.direnv` writes.
        ".cache/nix",
    ];
    candidates
        .iter()
        .filter_map(|rel| {
            let p = std::path::Path::new(&home).join(rel);
            p.is_dir().then(|| {
                let s = p.to_string_lossy().into_owned();
                Mount {
                    host: s.clone(),
                    dest: s,
                    ro: true,
                    cache: true,
                }
            })
        })
        .collect()
}

/// Narrow read-write paths carved back into an otherwise read-only `$HOME` so
/// shell/tool state keeps persisting under a read-only-home profile. Only
/// paths that **exist** on the host are returned — directories *and* files
/// (bwrap needs the mountpoint to exist so it overmounts the ro `$HOME` inode
/// rather than trying to create it).
///
/// `/tmp` is intentionally absent — it is already writable on every backend
/// (bwrap `--tmpfs /tmp`, OCI `--tmpfs /tmp`, systemd `PrivateTmp=yes`). Users
/// extend this via `[sandbox] mounts` (e.g. `~/.gnupg`, a custom history file);
/// the resolve-time covered-check (`keep_cfg_mount`) lets a read-write
/// directory *or* existing file overmount the read-only `$HOME`.
///
/// `~/.keychain` (shell scripts host login shells later *source*) and
/// `~/.claude-profiles` (other profiles' executable config) are never carved
/// writable: either would be a persistence vector into the host session —
/// exactly what the read-only `$HOME` exists to prevent.
pub fn default_writable_carveouts(profile: SandboxProfile) -> Vec<Mount> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    default_writable_carveouts_at(profile, &home, &|key| std::env::var_os(key))
}

/// Why an approved XDG application carve-out was omitted. Paths are returned
/// separately so callers can report the affected root or leaf without exposing
/// file contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XdgOmission {
    InvalidRoot,
    RelativeRoot,
    MissingRoot,
    SymlinkedRoot,
    NotDirectory,
    UnresolvableRoot,
    UnresolvableParent,
    OverlappingRoots,
    UnresolvableLeaf,
    LeafEscapesRoot,
    LeafNotDirectory,
    ProtectedState,
    ProtectedRuntime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XdgOmissionEntry {
    pub path: PathBuf,
    pub reason: XdgOmission,
}

impl XdgOmission {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRoot => "invalid or non-UTF-8 XDG root",
            Self::RelativeRoot => "XDG root is not absolute",
            Self::MissingRoot => "explicit XDG root is missing or unreadable",
            Self::SymlinkedRoot => "XDG root is a symlink",
            Self::NotDirectory => "XDG root is not a directory",
            Self::UnresolvableRoot => "XDG root cannot be canonicalized",
            Self::UnresolvableParent => "XDG root parent cannot be canonicalized",
            Self::OverlappingRoots => "XDG state and data roots overlap",
            Self::UnresolvableLeaf => "approved XDG leaf cannot be canonicalized",
            Self::LeafEscapesRoot => "approved XDG leaf escapes its root",
            Self::LeafNotDirectory => "approved XDG leaf is not a directory",
            Self::ProtectedState => "approved XDG leaf overlaps Thegn state",
            Self::ProtectedRuntime => "approved XDG leaf overlaps Thegn runtime state",
        }
    }
}

/// Whether `path` names itself with no symlink in ANY component: its
/// canonical form is exactly `path`. A carve that fails this is skipped, never
/// followed: binding a link's target writable would widen the sandbox to an
/// arbitrary host tree, and bwrap refuses a symlink destination.
fn carve_path_is_link_free(path: &Path) -> bool {
    path.canonicalize().is_ok_and(|canon| canon == path)
}

/// Whether `path` has no symlink BELOW the trusted `home`: a path under
/// `home` must canonicalize to `home_canon` joined with its remainder, so
/// `$HOME` itself may be reached through a system link (`/home -> /var/home`)
/// while a link below it still fails. A path outside `home` must be wholly
/// link-free.
fn link_free_below_home(path: &Path, home: &Path, home_canon: Option<&Path>) -> bool {
    match path.strip_prefix(home) {
        Ok(rel) => {
            home_canon.is_some_and(|canon| path.canonicalize().is_ok_and(|c| c == canon.join(rel)))
        }
        Err(_) => carve_path_is_link_free(path),
    }
}

/// Log a writable carve skipped because a component of its path is a symlink.
fn warn_symlinked_carve(path: &Path) {
    tracing::warn!(
        target: "thegn::sandbox",
        path = %path.display(),
        "symlinked path; not bound in the sandbox"
    );
}

/// Return approved writable XDG mounts together with every observable
/// omission. Defaults absent from disk are ordinary and are not reported;
/// explicitly configured roots that are unavailable are reported.
///
/// Fail closed on symlinks: a carve (or XDG root/leaf, or agent config dir)
/// whose path has a symlink in any component BELOW `$HOME` (`$HOME` itself may
/// be reached through a system link) is skipped with a warning, never followed, so the
/// launch proceeds without it instead of binding an arbitrary host tree
/// writable.
pub fn xdg_carveout_report_at(
    profile: SandboxProfile,
    home: &Path,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> (Vec<Mount>, Vec<XdgOmissionEntry>) {
    if !home.is_absolute() {
        return (Vec::new(), Vec::new());
    }
    // Personal scratch + the XDG state/data dirs where shell history, zoxide,
    // and atuin keep their databases, plus the legacy `$HOME`-root history files
    // many shells still write. Deliberately narrow: source trees, ~/.ssh,
    // ~/.config, and the rest of $HOME stay read-only.
    let mut rels: Vec<&str> = vec!["tmp", ".zsh_history", ".bash_history"];
    // Interactive/hardened only — never the sealed agent. `~/.keychain` (scripts
    // host login shells *source*) and `~/.claude-profiles` (other profiles'
    // executable config and HOME-swapping wrappers) are deliberately NOT carved
    // writable (THE-2139): a sandbox write there is host code execution later.
    // A HOME-swapping profile run inside a pane needs an explicit
    // `[sandbox] mounts` grant for its own profile dir.
    //   `~/.claude/projects` is the SHARED base each HOME-swapped profile symlinks
    //     its own `projects/` into — it holds the cross-profile agent memory +
    //     session transcripts the profile wrappers deliberately share. The rest of
    //     `~/.claude` stays read-only (settings/plugins/skills), but this one
    //     subdir must be writable or every profile's transcript/memory write fails
    //     EROFS. Off for sealed for the same reason as above (and so an isolated
    //     agent can't read/write the shared cross-profile memory store).
    if !matches!(
        profile,
        SandboxProfile::Sealed | SandboxProfile::SealedTunnel
    ) {
        rels.push(".claude/projects");
    }
    // `$HOME` itself is trusted even when reached through a system link
    // (`/home -> /var/home`); only a link BELOW it makes a carve unsafe.
    let home_canon = home.canonicalize().ok();
    let mut mounts: Vec<Mount> = rels
        .iter()
        .filter_map(|rel| {
            let p = home.join(rel);
            // Absent defaults are ordinary: skipped silently.
            std::fs::symlink_metadata(&p).ok()?;
            if !link_free_below_home(&p, home, home_canon.as_deref()) {
                warn_symlinked_carve(&p);
                return None;
            }
            // Dir or file — but must exist so bwrap overmounts an existing inode.
            (p.is_dir() || p.is_file()).then(|| {
                let s = p.to_string_lossy().into_owned();
                Mount {
                    host: s.clone(),
                    dest: s,
                    ro: false,
                    cache: false,
                }
            })
        })
        .collect();
    let mut omissions = Vec::new();
    let state_root = xdg_mount_root(home, "XDG_STATE_HOME", ".local/state", env, &mut omissions);
    let data_root = xdg_mount_root(home, "XDG_DATA_HOME", ".local/share", env, &mut omissions);
    let overlap = state_root
        .as_ref()
        .zip(data_root.as_ref())
        .is_some_and(|((a, _), (b, _))| a == b || a.starts_with(b) || b.starts_with(a));
    if overlap {
        if let Some((root, _)) = state_root.as_ref() {
            omissions.push(XdgOmissionEntry {
                path: root.clone(),
                reason: XdgOmission::OverlappingRoots,
            });
        }
        if let Some((root, _)) = data_root.as_ref() {
            omissions.push(XdgOmissionEntry {
                path: root.clone(),
                reason: XdgOmission::OverlappingRoots,
            });
        }
    } else {
        // Both the instance-owned root and the shell's XDG root hold thegn
        // state (a different instance's DB and bearer credentials may live in
        // either), so protect each (THE-4034).
        let mut protected_states: Vec<PathBuf> = Vec::new();
        if let Some(owned) = env(crate::util::THEGN_STATE_DIR_ENV)
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
        {
            protected_states.push(owned.join("thegn"));
        }
        let xdg_state = env("XDG_STATE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/state"))
            .join("thegn");
        if !protected_states.contains(&xdg_state) {
            protected_states.push(xdg_state);
        }
        for (root, leaves) in [
            (state_root.as_ref(), &["bash", "zsh"][..]),
            (data_root.as_ref(), &["fish", "zoxide"][..]),
        ] {
            if let Some((root, namespace_root)) = root {
                for leaf in leaves {
                    let destination = namespace_root.join(leaf);
                    let source_path = root.join(leaf);
                    let Ok(source) = source_path.canonicalize() else {
                        omissions.push(XdgOmissionEntry {
                            path: source_path,
                            reason: XdgOmission::UnresolvableLeaf,
                        });
                        continue;
                    };
                    if !source.starts_with(root) {
                        omissions.push(XdgOmissionEntry {
                            path: source_path,
                            reason: XdgOmission::LeafEscapesRoot,
                        });
                        continue;
                    }
                    if !source.is_dir() {
                        omissions.push(XdgOmissionEntry {
                            path: source_path,
                            reason: XdgOmission::LeafNotDirectory,
                        });
                        continue;
                    }
                    if protected_states
                        .iter()
                        .any(|state| source.starts_with(state) || state.starts_with(&source))
                    {
                        omissions.push(XdgOmissionEntry {
                            path: source_path,
                            reason: XdgOmission::ProtectedState,
                        });
                        continue;
                    }
                    if (*leaf == "bash" || *leaf == "zsh")
                        && root
                            .join("thegn/run")
                            .canonicalize()
                            .is_ok_and(|p| p.starts_with(&source))
                    {
                        omissions.push(XdgOmissionEntry {
                            path: source_path,
                            reason: XdgOmission::ProtectedRuntime,
                        });
                        continue;
                    }
                    // A leaf that is itself a link (even one inside its root)
                    // is skipped, never followed.
                    if source != root.join(leaf) {
                        warn_symlinked_carve(&destination);
                        continue;
                    }
                    mounts.push(Mount {
                        host: source.to_string_lossy().into_owned(),
                        dest: destination.to_string_lossy().into_owned(),
                        ro: false,
                        cache: false,
                    });
                }
            }
        }
        if !matches!(
            profile,
            SandboxProfile::Sealed | SandboxProfile::SealedTunnel
        ) && let Some(atuin) = atuin_data_dir(home, env)
            && let Some(mount) = approved_atuin_mount(&atuin, home, false, &mut omissions)
        {
            mounts.push(mount);
        }
        if !matches!(
            profile,
            SandboxProfile::Sealed | SandboxProfile::SealedTunnel
        ) && let Some(database_dir) = atuin_database_dir(home, env)
            && let Some(mount) = approved_atuin_mount(&database_dir, home, false, &mut omissions)
            && !mounts.iter().any(|existing| existing.dest == mount.dest)
        {
            mounts.push(mount);
        }
    }
    // Coding-agent config dirs (Claude Code's `CLAUDE_CONFIG_DIR` / `~/.claude`,
    // Codex's `CODEX_HOME` / `~/.codex`): the agent CLI writes runtime state
    // (`session-env`, todos, shell snapshots) here, so a plain sandbox shell
    // where the user runs `claude`/`codex` *manually* needs that state
    // writable too. THE-2695: only the runtime state is carved
    // ([`agent_runtime_state_paths`]); settings, hooks, plugins and skills stay
    // read-only, so a pane cannot rewrite what the host agent later runs.
    // `effective_config_dir` returns `Some` only for a dir that already exists.
    // Off for sealed: an untrusted network=none agent must not get write access
    // to the host's real credential dirs (same posture as the shell-state carves above).
    if !matches!(
        profile,
        SandboxProfile::Sealed | SandboxProfile::SealedTunnel
    ) {
        for p in crate::account::providers() {
            if let Some(dir) = crate::account::effective_config_dir(p) {
                if !link_free_below_home(Path::new(&dir), home, home_canon.as_deref()) {
                    warn_symlinked_carve(Path::new(&dir));
                    continue;
                }
                for path in agent_runtime_state_paths(p.id, p.auth_marker, Path::new(&dir)) {
                    if !link_free_below_home(&path, home, home_canon.as_deref()) {
                        warn_symlinked_carve(&path);
                        continue;
                    }
                    let path = path.to_string_lossy().into_owned();
                    if mounts.iter().any(|m| m.dest == path) {
                        continue;
                    }
                    mounts.push(Mount {
                        host: path.clone(),
                        dest: path,
                        ro: false,
                        cache: false,
                    });
                }
                mounts.extend(agent_exec_config_mounts(p.id, Path::new(&dir)));
            }
        }
    }
    (mounts, omissions)
}

/// Resolve Atuin's writable data directory. Atuin 18.26 uses
/// `$ATUIN_HOME/data`, falling back to the legacy XDG location when the new
/// default is absent. The optional `ATUIN_DATA_DIR` is honored for wrappers
/// that explicitly relocate the data directory.
pub(crate) fn atuin_data_dir(
    home: &Path,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    // A relative override is ignored, like a relative ATUIN_HOME below: it
    // would resolve against whatever directory the launch happens to use.
    if let Some(path) = env("ATUIN_DATA_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return Some(path);
    }
    if let Some(path) = atuin_config_data_dir(home, env) {
        return Some(path);
    }
    if let Some(raw) = env("ATUIN_HOME") {
        let root = PathBuf::from(raw);
        if root.is_absolute() {
            return Some(root.join("data"));
        }
    }
    let modern = home.join(".atuin/data");
    if modern.exists() {
        return Some(modern);
    }
    if let Some(root) = env("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return Some(root.join("atuin"));
    }
    let legacy = home.join(".local/share/atuin");
    Some(if legacy.exists() { legacy } else { modern })
}

pub(crate) fn atuin_config_path(
    home: &Path,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    if let Some(raw) = env("ATUIN_CONFIG_DIR") {
        let dir = PathBuf::from(raw);
        let dir = if dir.is_absolute() {
            dir
        } else {
            std::env::current_dir().ok()?.join(dir)
        };
        return Some(dir.join("config.toml"));
    }
    if let Some(raw) = env("ATUIN_HOME") {
        let dir = PathBuf::from(raw);
        if dir.is_absolute() {
            return Some(dir.join("config.toml"));
        }
    }
    let modern = home.join(".atuin/config.toml");
    if modern.exists() {
        return Some(modern);
    }
    let xdg = env("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    let legacy = xdg.join("atuin/config.toml");
    Some(if legacy.exists() { legacy } else { modern })
}

fn atuin_config_data_dir(
    home: &Path,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let config = atuin_config_path(home, env)?;
    let contents = std::fs::read_to_string(&config).ok()?;
    let value = toml::from_str::<toml::Value>(&contents).ok()?;
    let raw = value.get("data_dir").and_then(toml::Value::as_str)?.trim();
    if raw.is_empty() {
        return None;
    }
    if raw == "~" {
        return Some(home.to_path_buf());
    }
    if let Some(rel) = raw.strip_prefix("~/") {
        return Some(home.join(rel));
    }
    let expanded = if let Some(var) = raw.strip_prefix('$') {
        let (name, suffix) = if let Some(braced) = var.strip_prefix('{') {
            let end = braced.find('}')?;
            (&braced[..end], &braced[end + 1..])
        } else {
            let end = var.find('/').unwrap_or(var.len());
            (&var[..end], &var[end..])
        };
        env(name)
            .and_then(|value| value.into_string().ok())
            .map(|value| PathBuf::from(value).join(suffix.trim_start_matches('/')))
    } else {
        None
    };
    let path = expanded.unwrap_or_else(|| PathBuf::from(raw));
    Some(if path.is_absolute() {
        path
    } else {
        config.parent()?.join(path)
    })
}

pub(crate) fn atuin_database_dir(
    home: &Path,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let raw = if let Some(raw) = env("ATUIN_DB_PATH") {
        raw.into_string().ok()?
    } else {
        let config_path = atuin_config_path(home, env)?;
        let contents = std::fs::read_to_string(&config_path).ok()?;
        let config = toml::from_str::<toml::Value>(&contents).ok()?;
        config.get("db_path")?.as_str()?.to_owned()
    };
    let path = PathBuf::from(raw);
    let path = if path == Path::new("~") {
        home.to_path_buf()
    } else if let Ok(relative) = path.strip_prefix("~/") {
        home.join(relative)
    } else if path.is_absolute() {
        path
    } else {
        atuin_config_path(home, env)?.parent()?.join(path)
    };
    Some(path.parent()?.to_path_buf())
}

fn approved_atuin_mount(
    path: &Path,
    home: &Path,
    create_missing: bool,
    omissions: &mut Vec<XdgOmissionEntry>,
) -> Option<Mount> {
    if std::fs::symlink_metadata(path).is_err() {
        if path.is_symlink() {
            omissions.push(XdgOmissionEntry {
                path: path.to_path_buf(),
                reason: XdgOmission::UnresolvableLeaf,
            });
            return None;
        }
        if !create_missing {
            return None;
        }
        let home_canon = home.canonicalize().ok()?;
        let existing_parent = path
            .ancestors()
            .skip(1)
            .find(|ancestor| ancestor.exists())?;
        let approved_parent = if path.starts_with(home) {
            link_free_below_home(existing_parent, home, Some(&home_canon))
        } else {
            existing_parent
                .canonicalize()
                .is_ok_and(|canonical| canonical == existing_parent)
        };
        if !approved_parent {
            return None;
        }
        if let Err(error) = std::fs::create_dir_all(path) {
            tracing::warn!(target: "thegn::sandbox", path = %path.display(), %error, "could not create Atuin data directory");
            return None;
        }
    }
    let Ok(source) = path.canonicalize() else {
        omissions.push(XdgOmissionEntry {
            path: path.to_path_buf(),
            reason: XdgOmission::UnresolvableLeaf,
        });
        return None;
    };
    let Ok(home_canon) = home.canonicalize() else {
        return None;
    };
    let source_inside_home = source.starts_with(&home_canon);
    let forbidden = [
        ".config",
        ".ssh",
        ".gnupg",
        ".aws",
        ".azure",
        ".secrets",
        ".password-store",
        ".local/state/thegn",
        ".local/share/thegn",
        ".local/share/keyrings",
        ".claude",
        ".codex",
    ]
    .iter()
    .map(|relative| home_canon.join(relative))
    .any(|protected| source.starts_with(&protected) || protected.starts_with(&source));
    let forbidden = forbidden || source == home_canon;
    if (!source_inside_home && source.as_path() != path) || forbidden {
        omissions.push(XdgOmissionEntry {
            path: path.to_path_buf(),
            reason: XdgOmission::LeafEscapesRoot,
        });
        return None;
    }
    if !source.is_dir() {
        omissions.push(XdgOmissionEntry {
            path: path.to_path_buf(),
            reason: XdgOmission::LeafNotDirectory,
        });
        return None;
    }
    Some(Mount {
        host: source.to_string_lossy().into_owned(),
        // Preserve the namespace spelling for aliased homes and data symlinks.
        dest: path.to_string_lossy().into_owned(),
        ro: false,
        cache: false,
    })
}

/// Create a private, per-worktree Atuin home for sealed panes. Its config keeps
/// automatic sync disabled and its data directory is separate from host history.
pub(crate) fn sealed_atuin_store(home: &Path, worktree: &Path) -> Option<Mount> {
    sealed_atuin_store_at(&crate::util::xdg_state_home(), home, worktree)
}

fn sealed_atuin_store_at(state_home: &Path, home: &Path, worktree: &Path) -> Option<Mount> {
    if !state_home.is_absolute() || !home.is_absolute() || !worktree.is_absolute() {
        return None;
    }
    let worktree_text = worktree.to_string_lossy();
    let store = state_home
        .join("thegn/atuin")
        .join(crate::util::short_hash(worktree_text.as_ref(), 12));
    let state_parent = state_home.parent()?;
    let state_name = state_home.file_name()?.to_str()?;
    let _state_dir = crate::fsperm::ensure_private_dir_beneath(state_parent, Path::new(state_name))
        .map_err(|error| {
            tracing::warn!(target: "thegn::sandbox", path = %state_home.display(), %error, "could not prepare Atuin state anchor");
        })
        .ok()?;
    let relative =
        Path::new("thegn/atuin").join(crate::util::short_hash(worktree_text.as_ref(), 12));
    let private = match crate::fsperm::ensure_private_dir_beneath(state_home, &relative) {
        Ok(private) => private,
        Err(error) => {
            tracing::warn!(target: "thegn::sandbox", path = %store.display(), %error, "could not prepare private Atuin store");
            return None;
        }
    };
    if let Err(error) =
        private.write_owner_only_atomic("config.toml", b"auto_sync = false\nupdate_check = false\n")
    {
        tracing::warn!(target: "thegn::sandbox", path = %store.display(), %error, "could not configure private Atuin store");
        return None;
    }
    Some(Mount {
        host: store.to_string_lossy().into_owned(),
        dest: home.join(".atuin").to_string_lossy().into_owned(),
        ro: false,
        cache: false,
    })
}

/// Runtime-state entries of Claude Code's config dir that the agent writes
/// while it runs: transcripts and project state, todos, session env, shell
/// snapshots, logs and the prompt history.
const CLAUDE_RUNTIME_STATE: &[&str] = &[
    "projects",
    "todos",
    "sessions",
    "session-env",
    "shell-snapshots",
    "statsig",
    "ide",
    "debug",
    "file-history",
    "plans",
    "logs",
    "history.jsonl",
];

/// Runtime-state entries of the Codex home: sessions, logs and history.
const CODEX_RUNTIME_STATE: &[&str] = &[
    "sessions",
    "archived_sessions",
    "log",
    "shell_snapshots",
    "history.jsonl",
];

/// Host-executed agent configuration that must never be writable from a
/// sandbox. Kept as a small interim provider table until preset data owns this
/// policy (WS11-P2-08).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentExecConfigKind {
    File,
    Directory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentExecConfigEntry {
    pub path: &'static str,
    pub kind: AgentExecConfigKind,
    pub placeholder: Option<&'static str>,
}

pub const AGENT_EXEC_CONFIG: &[(&str, &[AgentExecConfigEntry])] = &[
    (
        "claude",
        &[
            AgentExecConfigEntry {
                path: "settings.json",
                kind: AgentExecConfigKind::File,
                placeholder: Some("{}"),
            },
            AgentExecConfigEntry {
                path: "settings.local.json",
                kind: AgentExecConfigKind::File,
                placeholder: Some("{}"),
            },
            AgentExecConfigEntry {
                path: "hooks",
                kind: AgentExecConfigKind::Directory,
                placeholder: None,
            },
            AgentExecConfigEntry {
                path: "commands",
                kind: AgentExecConfigKind::Directory,
                placeholder: None,
            },
            AgentExecConfigEntry {
                path: "agents",
                kind: AgentExecConfigKind::Directory,
                placeholder: None,
            },
            AgentExecConfigEntry {
                path: "plugins",
                kind: AgentExecConfigKind::Directory,
                placeholder: None,
            },
            AgentExecConfigEntry {
                path: "skills",
                kind: AgentExecConfigKind::Directory,
                placeholder: None,
            },
            AgentExecConfigEntry {
                path: "shell-snapshots",
                kind: AgentExecConfigKind::Directory,
                placeholder: None,
            },
            AgentExecConfigEntry {
                path: "CLAUDE.md",
                kind: AgentExecConfigKind::File,
                placeholder: Some(""),
            },
            AgentExecConfigEntry {
                path: ".mcp.json",
                kind: AgentExecConfigKind::File,
                placeholder: Some("{}"),
            },
            AgentExecConfigEntry {
                path: ".claude.json",
                kind: AgentExecConfigKind::File,
                placeholder: Some("{}"),
            },
        ],
    ),
    (
        "codex",
        &[
            AgentExecConfigEntry {
                path: "config.toml",
                kind: AgentExecConfigKind::File,
                placeholder: Some(""),
            },
            AgentExecConfigEntry {
                path: "AGENTS.md",
                kind: AgentExecConfigKind::File,
                placeholder: Some(""),
            },
            AgentExecConfigEntry {
                path: "prompts",
                kind: AgentExecConfigKind::Directory,
                placeholder: None,
            },
            // Codex sources these snapshot scripts before the commands it runs,
            // so the writable runtime carve must be pinned back read-only (the
            // same rule as Claude's `shell-snapshots`).
            AgentExecConfigEntry {
                path: "shell_snapshots",
                kind: AgentExecConfigKind::Directory,
                placeholder: None,
            },
        ],
    ),
];

/// The pure executable-config plan for one provider. Host admission owns all
/// filesystem writes; callers use this table to decide which entries to create.
pub fn agent_exec_config_entries(provider_id: &str) -> &'static [AgentExecConfigEntry] {
    AGENT_EXEC_CONFIG
        .iter()
        .find(|(id, _)| *id == provider_id)
        .map(|(_, entries)| *entries)
        .unwrap_or(&[])
}

/// Classification of one executable-config entry for pinning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentExecConfigPinStatus {
    Pinned,
    Unpinnable,
}

/// Classify one executable-config entry from metadata already read for it.
/// Symlinks are unpinnable because rebinding their target would pin the wrong
/// inode; entries of the wrong type are ignored.
pub fn agent_exec_config_pin_status(
    kind: AgentExecConfigKind,
    metadata: &std::fs::Metadata,
) -> Option<AgentExecConfigPinStatus> {
    if metadata.file_type().is_symlink() {
        return Some(AgentExecConfigPinStatus::Unpinnable);
    }
    let matches_kind = match kind {
        AgentExecConfigKind::File => metadata.is_file(),
        AgentExecConfigKind::Directory => metadata.is_dir(),
    };
    matches_kind.then_some(AgentExecConfigPinStatus::Pinned)
}

/// Read executable-config entry metadata from the host filesystem.
pub fn agent_exec_config_symlink_metadata(path: &Path) -> std::io::Result<std::fs::Metadata> {
    std::fs::symlink_metadata(path)
}

/// Enumerate one executable-config directory from the host filesystem.
pub fn agent_exec_config_dir_entries(dir: &Path) -> std::io::Result<std::fs::ReadDir> {
    std::fs::read_dir(dir)
}

/// Existing executable-config entries for a provider. Symlinks are reported
/// and omitted because rebinding their target would pin the wrong inode.
pub fn agent_exec_config_paths(provider_id: &str, dir: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    agent_exec_config_paths_with(
        provider_id,
        dir,
        &mut |path: &Path| agent_exec_config_symlink_metadata(path),
        &mut |dir: &Path| agent_exec_config_dir_entries(dir),
    )
}

/// Existing executable-config entries for a provider, reading the filesystem
/// through the supplied probes so callers can share or observe one pass.
pub fn agent_exec_config_paths_with<M, R>(
    provider_id: &str,
    dir: &Path,
    symlink_metadata: &mut M,
    read_dir: &mut R,
) -> (Vec<PathBuf>, Vec<PathBuf>)
where
    M: FnMut(&Path) -> std::io::Result<std::fs::Metadata>,
    R: FnMut(&Path) -> std::io::Result<std::fs::ReadDir>,
{
    let Some((_, entries)) = AGENT_EXEC_CONFIG.iter().find(|(id, _)| *id == provider_id) else {
        return (Vec::new(), Vec::new());
    };
    let mut pinned = Vec::new();
    let mut unpinnable = Vec::new();
    let mut inspected = Vec::new();
    for entry in *entries {
        let path = dir.join(entry.path);
        inspected.push(path.clone());
        match symlink_metadata(&path) {
            Ok(metadata) => match agent_exec_config_pin_status(entry.kind, &metadata) {
                Some(AgentExecConfigPinStatus::Pinned) => pinned.push(path),
                Some(AgentExecConfigPinStatus::Unpinnable) => unpinnable.push(path),
                None => {}
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                target: "thegn::sandbox",
                path = %path.display(),
                %error,
                "could not inspect agent executable config"
            ),
        }
    }
    append_claude_extra_exec_config_pins(
        provider_id,
        dir,
        &inspected,
        &mut pinned,
        &mut unpinnable,
        symlink_metadata,
        read_dir,
    );
    (pinned, unpinnable)
}

/// Append Claude's additional `settings*.json` pins, classifying each extra
/// path once and skipping paths the caller already inspected.
pub fn append_claude_extra_exec_config_pins<M, R>(
    provider_id: &str,
    dir: &Path,
    inspected: &[PathBuf],
    pinned: &mut Vec<PathBuf>,
    unpinnable: &mut Vec<PathBuf>,
    symlink_metadata: &mut M,
    read_dir: &mut R,
) where
    M: FnMut(&Path) -> std::io::Result<std::fs::Metadata>,
    R: FnMut(&Path) -> std::io::Result<std::fs::ReadDir>,
{
    if provider_id != "claude" {
        return;
    }
    // Claude accepts additional settings*.json files as executable policy.
    let entries = match read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => {
            tracing::warn!(
                target: "thegn::sandbox",
                dir = %dir.display(),
                "could not enumerate Claude settings files"
            );
            return;
        }
    };
    for item in entries {
        let Ok(item) = item else {
            tracing::warn!(
                target: "thegn::sandbox",
                dir = %dir.display(),
                "could not enumerate Claude settings files"
            );
            continue;
        };
        let path = item.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.starts_with("settings")
            && name.ends_with(".json")
            && !pinned.contains(&path)
            && !unpinnable.contains(&path)
            && !inspected.contains(&path)
        {
            match symlink_metadata(&path) {
                Ok(metadata) => {
                    match agent_exec_config_pin_status(AgentExecConfigKind::File, &metadata) {
                        Some(AgentExecConfigPinStatus::Pinned) => pinned.push(path),
                        Some(AgentExecConfigPinStatus::Unpinnable) => unpinnable.push(path),
                        None => {}
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => tracing::warn!(
                    target: "thegn::sandbox",
                    path = %path.display(),
                    %error,
                    "could not inspect Claude settings file"
                ),
            }
        }
    }
}

/// Read-only mount pins for the existing executable configuration of one
/// provider. Call after its writable parent/runtime mounts so all backends
/// lower the pin on top.
pub fn agent_exec_config_mounts(provider_id: &str, dir: &Path) -> Vec<Mount> {
    let (pinned, unpinnable) = agent_exec_config_paths(provider_id, dir);
    for path in unpinnable {
        tracing::warn!(
            target: "thegn::sandbox",
            path = %path.display(),
            "agent executable config is a symlink and cannot be pinned"
        );
    }
    pinned
        .into_iter()
        .map(|path| {
            let path = path.to_string_lossy().into_owned();
            Mount {
                host: path.clone(),
                dest: path,
                ro: true,
                cache: false,
            }
        })
        .collect()
}

/// The existing runtime-state entries of an agent config `dir` that a
/// sandboxed agent may write (THE-2695): the provider's runtime state plus its
/// login file `auth_marker`, which the agent refreshes in place. Everything
/// else in the dir (settings, hooks, plugins, skills, installed binaries)
/// stays read-only. An unknown provider gets only its login file. An entry the
/// provider also lists as executable config (the snapshot dirs the host agent
/// sources) is never returned: a writable carve first would win over its
/// read-only pin in every first-destination-wins mount assembler.
pub fn agent_runtime_state_paths(provider_id: &str, auth_marker: &str, dir: &Path) -> Vec<PathBuf> {
    let names: &[&str] = match provider_id {
        "claude" => CLAUDE_RUNTIME_STATE,
        "codex" => CODEX_RUNTIME_STATE,
        _ => &[],
    };
    let exec = agent_exec_config_entries(provider_id);
    let mut paths: Vec<PathBuf> = Vec::new();
    for name in names.iter().copied().chain(std::iter::once(auth_marker)) {
        if name.is_empty() || exec.iter().any(|entry| entry.path == name) {
            continue;
        }
        let path = dir.join(name);
        if (path.is_dir() || path.is_file()) && !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

fn default_writable_carveouts_at(
    profile: SandboxProfile,
    home: &Path,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<Mount> {
    let (mut mounts, mut omissions) = xdg_carveout_report_at(profile, home, env);
    if !matches!(
        profile,
        SandboxProfile::Sealed | SandboxProfile::SealedTunnel
    ) && let Some(path) = atuin_data_dir(home, env)
        && let Some(mount) = approved_atuin_mount(&path, home, true, &mut omissions)
        && !mounts.iter().any(|existing| existing.dest == mount.dest)
    {
        mounts.push(mount);
    }
    if !matches!(
        profile,
        SandboxProfile::Sealed | SandboxProfile::SealedTunnel
    ) && let Some(path) = atuin_database_dir(home, env)
        && let Some(mount) = approved_atuin_mount(&path, home, true, &mut omissions)
        && !mounts.iter().any(|existing| existing.dest == mount.dest)
    {
        mounts.push(mount);
    }
    mounts
}

fn xdg_mount_root(
    home: &Path,
    variable: &str,
    fallback: &str,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    omissions: &mut Vec<XdgOmissionEntry>,
) -> Option<(PathBuf, PathBuf)> {
    let configured = env(variable);
    let root = match configured.as_ref() {
        Some(value) => {
            let path = PathBuf::from(value);
            if path.as_os_str().is_empty() || path.to_str().is_none() {
                omissions.push(XdgOmissionEntry {
                    path,
                    reason: XdgOmission::InvalidRoot,
                });
                return None;
            }
            if !path.is_absolute() {
                omissions.push(XdgOmissionEntry {
                    path,
                    reason: XdgOmission::RelativeRoot,
                });
                return None;
            }
            path
        }
        None => home.join(fallback),
    };
    let metadata = match std::fs::symlink_metadata(&root) {
        Ok(metadata) => metadata,
        Err(_) => {
            if configured.is_some() {
                omissions.push(XdgOmissionEntry {
                    path: root,
                    reason: XdgOmission::MissingRoot,
                });
            }
            return None;
        }
    };
    if metadata.file_type().is_symlink() {
        omissions.push(XdgOmissionEntry {
            path: root,
            reason: XdgOmission::SymlinkedRoot,
        });
        return None;
    }
    if !metadata.is_dir() {
        omissions.push(XdgOmissionEntry {
            path: root,
            reason: XdgOmission::NotDirectory,
        });
        return None;
    }
    let canonical = match root.canonicalize() {
        Ok(path) => path,
        Err(_) => {
            omissions.push(XdgOmissionEntry {
                path: root,
                reason: XdgOmission::UnresolvableRoot,
            });
            return None;
        }
    };
    let parent = match root.parent().and_then(|path| path.canonicalize().ok()) {
        Some(path) => path,
        None => {
            omissions.push(XdgOmissionEntry {
                path: root,
                reason: XdgOmission::UnresolvableParent,
            });
            return None;
        }
    };
    if root
        .file_name()
        .is_none_or(|file_name| canonical != parent.join(file_name))
    {
        omissions.push(XdgOmissionEntry {
            path: root,
            reason: XdgOmission::UnresolvableRoot,
        });
        None
    } else if !root.strip_prefix(home).map_or(canonical == root, |rel| {
        home.canonicalize()
            .is_ok_and(|home_canon| canonical == home_canon.join(rel))
    }) {
        // A symlink in an intermediate component (`~/.local -> X`, or any
        // component of a root outside `$HOME`): skipped, never followed.
        // `$HOME` itself reached through a system link is trusted.
        warn_symlinked_carve(&root);
        omissions.push(XdgOmissionEntry {
            path: root,
            reason: XdgOmission::SymlinkedRoot,
        });
        None
    } else {
        Some((canonical, root))
    }
}

/// Decide whether a mount `m` should be added given the mounts already
/// assembled in `existing`. Returns `true` to keep it.
///
/// The tightest already-mounted parent wins:
/// - exact duplicate of an existing mount → drop;
/// - a path-preserving parent (an existing mount shows `m`'s host path at
///   `m`'s destination): a read-write **directory or existing file** strictly
///   under a **read-only** parent → keep because it overmounts the parent
///   read-write (e.g. `~/tmp` or `~/.gnupg`, or a history *file* like
///   `~/.zsh_history`, under a read-only `$HOME`). The mountpoint already
///   exists inside the ro parent bind, so bwrap binds over the existing inode
///   without creating anything. This is what makes the writable carve-outs
///   work; anything else already covered (a read-only entry, a read-write path
///   under a read-write parent, or a mountpoint that doesn't exist) → drop;
/// - an explicit remap to another destination → keep unless the destination
///   lies inside an existing read-only bind and its mountpoint does not exist
///   in that bind's host tree (bwrap cannot create it there).
pub fn keep_cfg_mount(existing: &[Mount], m: &Mount) -> bool {
    let mpath = std::path::Path::new(&m.host);
    let m_dest = std::path::Path::new(&m.dest);
    // An explicit remap of a source already mounted elsewhere is distinct: it
    // may expose the same host path at a different guest destination. Compare
    // both paths before selecting the covering host mount by raw string length.
    if existing
        .iter()
        .any(|e| std::path::Path::new(&e.host) == mpath && std::path::Path::new(&e.dest) == m_dest)
    {
        return false;
    }
    // A parent covers `m` only when it already shows `m`'s host path at `m`'s
    // destination. A remap (`~/data:/data:ro`) is not shadowed by the `$HOME`
    // bind that happens to contain its source: dropping it would leave the
    // requested destination missing in the guest.
    let parent = existing
        .iter()
        .filter(|e| {
            mpath
                .strip_prefix(&e.host)
                .is_ok_and(|rel| m_dest == std::path::Path::new(&e.dest).join(rel))
        })
        .max_by_key(|e| e.host.len());
    match parent {
        Some(p) => !m.ro && p.ro && (mpath.is_dir() || mpath.is_file()),
        None => {
            // An explicit remap can land inside an existing bind too. bwrap
            // can overmount such a destination only when the mountpoint
            // already exists in that bind's host tree; it cannot create one
            // inside a read-only bind.
            let dest_parent = existing
                .iter()
                .filter_map(|e| {
                    m_dest
                        .strip_prefix(Path::new(&e.dest))
                        .ok()
                        .map(|rel| (e, rel))
                })
                .max_by_key(|(e, _)| e.dest.len());
            match dest_parent {
                Some((e, rel)) if e.ro && !rel.as_os_str().is_empty() => {
                    let mountpoint = Path::new(&e.host).join(rel);
                    mountpoint.is_dir() || mountpoint.is_file()
                }
                _ => true,
            }
        }
    }
}

/// Parse one `[sandbox].mounts` entry — `"host"`, suffix or destination forms,
/// with `ro`, `rw`, and `cache` variants — into a [`Mount`]. `~/`-prefixed
/// paths are tilde-expanded so the spec is a valid filesystem path (bwrap does
/// no shell expansion). Extracted from `sandbox.rs` (god-file ratchet ceiling).
/// Production callers go through `parse_mount_checked`; this unchecked form is
/// kept for tests that pin the lenient field mapping.
#[cfg(test)]
pub(crate) fn parse_mount(spec: &str) -> Mount {
    // Paths starting with "~/" are expanded to the real home directory so the
    // mount spec is valid as a filesystem path (bwrap does not do shell expansion).
    parse_mount_with(spec, crate::util::expand_tilde)
}

/// `parse_mount` with an explicit tilde expander, so a caller validating
/// against a given home gets paths expanded against that same home.
fn parse_mount_with(spec: &str, expand: impl Fn(&str) -> String) -> Mount {
    // "host", "host:ro", or "host:dest" / "host:dest:ro".
    let parts: Vec<&str> = spec.split(':').collect();
    match parts.as_slice() {
        [host] => Mount {
            host: expand(host),
            dest: expand(host),
            ro: false,
            cache: false,
        },
        [host, "ro"] => Mount {
            host: expand(host),
            dest: expand(host),
            ro: true,
            cache: false,
        },
        [host, "cache"] => Mount {
            host: expand(host),
            dest: expand(host),
            ro: false,
            cache: true,
        },
        [host, "rw"] => Mount {
            host: expand(host),
            dest: expand(host),
            ro: false,
            cache: false,
        },
        [host, dest] => Mount {
            host: expand(host),
            dest: expand(dest),
            ro: false,
            cache: false,
        },
        [host, dest, "ro"] => Mount {
            host: expand(host),
            dest: expand(dest),
            ro: true,
            cache: false,
        },
        [host, dest, "rw"] => Mount {
            host: expand(host),
            dest: expand(dest),
            ro: false,
            cache: false,
        },
        [host, dest, "cache"] => Mount {
            host: expand(host),
            dest: expand(dest),
            ro: false,
            cache: true,
        },
        _ => Mount {
            host: expand(spec),
            dest: expand(spec),
            ro: false,
            cache: false,
        },
    }
}

/// A mount string that cannot be interpreted without silently changing its meaning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MountSpecError {
    Empty,
    EmptySegment,
    TooManyFields,
    UnknownSuffix(String),
    RelativeHost(String),
    RelativeDest(String),
}

impl std::fmt::Display for MountSpecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(
                f,
                "empty mount spec (use host, host:ro|rw|cache, or host:dest:ro|rw|cache)"
            ),
            Self::EmptySegment => write!(
                f,
                "empty mount field (use host, host:ro|rw|cache, or host:dest:ro|rw|cache)"
            ),
            Self::TooManyFields => write!(
                f,
                "too many mount fields (use host, host:ro|rw|cache, or host:dest:ro|rw|cache)"
            ),
            Self::UnknownSuffix(suffix) => {
                write!(
                    f,
                    "unknown suffix `{suffix}` (accepted forms: host, host:ro|rw|cache, host:dest:ro|rw|cache)"
                )
            }
            Self::RelativeHost(host) => write!(
                f,
                "host `{host}` is relative (use an absolute path or ~/…; accepted forms: host, host:ro|rw|cache, host:dest:ro|rw|cache)"
            ),
            Self::RelativeDest(dest) => write!(
                f,
                "destination `{dest}` is relative (use an absolute path or ~/…; accepted forms: host, host:ro|rw|cache, host:dest:ro|rw|cache)"
            ),
        }
    }
}

/// Parse a mount only when its field count and path roles are unambiguous.
pub(crate) fn parse_mount_checked(spec: &str) -> Result<Mount, MountSpecError> {
    parse_mount_checked_with(spec, crate::util::expand_tilde)
}

/// Return the host path for a mount spec that the launch parser accepts.
/// This keeps read-only diagnostics aligned with launch validation and tilde expansion.
pub fn checked_mount_host(spec: &str, home: &std::path::Path) -> Option<std::path::PathBuf> {
    parse_mount_checked_with(spec, |path| crate::util::expand_tilde_in(path, home))
        .ok()
        .map(|mount| std::path::PathBuf::from(mount.host))
}

fn parse_mount_checked_with(
    spec: &str,
    expand: impl Fn(&str) -> String,
) -> Result<Mount, MountSpecError> {
    if spec.trim().is_empty() {
        return Err(MountSpecError::Empty);
    }
    let parts: Vec<&str> = spec.split(':').collect();
    if parts.iter().any(|part| part.is_empty()) {
        return Err(MountSpecError::EmptySegment);
    }
    let host = expand(parts[0]);
    if !std::path::Path::new(&host).is_absolute() {
        return Err(MountSpecError::RelativeHost(parts[0].to_string()));
    }
    let suffix = |field: &str| matches!(field, "ro" | "rw" | "cache");
    let dest_field = match parts.as_slice() {
        [_] => None,
        [_, field] if suffix(field) => None,
        [_, field] => Some(*field),
        [_, _, field] if suffix(field) => Some(parts[1]),
        [_, _, field] => return Err(MountSpecError::UnknownSuffix((*field).to_string())),
        _ => return Err(MountSpecError::TooManyFields),
    };
    if let Some(dest) = dest_field {
        let expanded = expand(dest);
        if !std::path::Path::new(&expanded).is_absolute() {
            return Err(MountSpecError::RelativeDest(dest.to_string()));
        }
    }
    Ok(parse_mount_with(spec, expand))
}

/// Return the parsed host source and guest destination for a configured mount.
/// Invalid mount strings return `None`.
pub fn parse_mount_paths(spec: &str) -> Option<(PathBuf, PathBuf)> {
    parse_mount_checked(spec)
        .ok()
        .map(|mount| (PathBuf::from(mount.host), PathBuf::from(mount.dest)))
}

/// How much of the host `$HOME` a resolved sandbox can see. Reported by
/// `thegn doctor`; **confidentiality is its own property** — a read-only
/// `$HOME` protects integrity only, every readable file is still exfiltratable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeView {
    /// Host `$HOME` is not visible (private tmpfs / never mounted); only an
    /// explicit allowlist is bound in.
    Hidden,
    /// The whole host `$HOME` is readable, not writable (`hardened`).
    ReadOnly,
    /// The whole host `$HOME` is readable and writable (`open`, host process).
    Writable,
}

impl HomeView {
    pub fn as_str(self) -> &'static str {
        match self {
            HomeView::Hidden => "hidden",
            HomeView::ReadOnly => "read-only",
            HomeView::Writable => "writable",
        }
    }
}

/// Backends that can hide `$HOME` for a sealed profile. WSL is an OCI-family
/// *reserved* kind with no runtime behind it: it cannot be shown to hide
/// anything, so it fails the sealed floor rather than being assumed private.
fn backend_can_hide_home(backend: Backend) -> bool {
    backend != Backend::Wsl
        && matches!(
            backend.profile().family,
            BackendFamily::Oci | BackendFamily::Bwrap | BackendFamily::Systemd
        )
}

/// Roots `ProtectHome=tmpfs` actually covers; a `$HOME` elsewhere stays visible.
const SYSTEMD_PROTECT_HOME_ROOTS: &[&str] = &["/home", "/root", "/run/user"];

fn systemd_protect_home_covers(home: &Path) -> bool {
    let covered = |p: &Path| SYSTEMD_PROTECT_HOME_ROOTS.iter().any(|r| p.starts_with(r));
    covered(home) && home.canonicalize().map(|c| covered(&c)).unwrap_or(true)
}

/// What a *planned* launch under `profile` on `backend` shows of `$HOME` (doctor,
/// before any spec exists). Mirrors `home_view`, which answers for a real spec.
pub fn planned_home_view(profile: SandboxProfile, backend: Backend) -> HomeView {
    let family = backend.profile().family;
    if profile.hides_home() && backend_can_hide_home(backend) {
        // `ProtectHome=tmpfs` only reaches /home, /root and /run/user: a systemd
        // launch from a `$HOME` elsewhere is refused, so it is not "hidden".
        let systemd_misses_home = family == BackendFamily::Systemd
            && std::env::var_os("HOME")
                .map(|h| !systemd_protect_home_covers(Path::new(&h)))
                .unwrap_or(true);
        if !systemd_misses_home {
            return HomeView::Hidden;
        }
    }
    match family {
        BackendFamily::Oci | BackendFamily::Bwrap | BackendFamily::Systemd
            if profile.read_only_root() =>
        {
            HomeView::ReadOnly
        }
        _ => HomeView::Writable,
    }
}

/// What the resolved `spec` actually shows of `home` — derived from the mounts
/// it will emit, not from the profile, so a stray `[sandbox] mounts = ["~"]` or
/// `file_access = "all"` is reported as the exposure it is.
pub fn home_view(spec: &SandboxSpec, home: &Path) -> HomeView {
    let family = spec.backend.profile().family;
    if spec.backend == Backend::Wsl {
        return HomeView::Writable;
    }
    // The tightest mount that is an ancestor-or-equal of `$HOME`; shared by
    // bwrap, OCI and sealed systemd (which binds the allowlist back in).
    let covering = spec
        .mounts
        .iter()
        .filter(|m| home.starts_with(&m.dest))
        .max_by_key(|m| m.dest.len())
        .map(|m| {
            if m.ro {
                HomeView::ReadOnly
            } else {
                HomeView::Writable
            }
        });
    match family {
        BackendFamily::Systemd => {
            if spec.seal_home.is_some() {
                if let Some(v) = covering {
                    v
                } else if !spec.read_only_root {
                    // `ProtectHome=tmpfs` is only emitted under read_only_root.
                    HomeView::Writable
                } else if systemd_protect_home_covers(home) {
                    HomeView::Hidden
                } else if spec.read_only_root {
                    // `ProtectHome=tmpfs` does not reach this `$HOME`: fail closed.
                    HomeView::ReadOnly
                } else {
                    HomeView::Writable
                }
            } else if spec.read_only_root {
                HomeView::ReadOnly
            } else {
                HomeView::Writable
            }
        }
        BackendFamily::Oci | BackendFamily::Bwrap => {
            if family == BackendFamily::Bwrap
                && matches!(
                    spec.file_access,
                    crate::config::FileAccess::All | crate::config::FileAccess::Host
                )
            {
                return HomeView::Writable;
            }
            covering.unwrap_or(HomeView::Hidden)
        }
        _ => HomeView::Writable,
    }
}

/// `$HOME`-relative paths that must never reach a sealed sandbox, directly or
/// through a symlink. Matched against the *resolved* target.
const SEALED_HOME_DENY: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".secrets",
    ".password-store",
    ".netrc",
    ".docker",
    ".kube",
    ".config/gh",
    ".config/gcloud",
    ".config/doctl",
    ".config/op",
    ".config/sops",
    ".config/age",
    ".config/BraveSoftware",
    ".config/google-chrome",
    ".config/chromium",
    ".mozilla",
    ".atuin",
    ".config/atuin",
    ".local/share/keyrings",
    ".local/share/atuin",
    ".local/state/thegn",
    ".local/share/thegn",
    ".claude",
    ".claude-profiles",
    ".codex",
    ".gemini",
    ".gitconfig",
    ".git-credentials",
    ".config/git/config",
    ".config/git/credentials",
    ".npmrc",
    ".pypirc",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".vault-token",
    ".config/rclone",
    ".terraform.d",
    ".docker/config.json",
];

/// Absolute roots that are secret by convention wherever they are linked from.
const SEALED_ABS_DENY: &[&str] = &["/run/agenix", "/run/secrets", "/run/user", "/root"];

/// Absolute roots a resolved allowlist target may live under besides `$HOME`
/// itself (home-manager and similar link dotfiles into the Nix store).
const SEALED_ABS_APPROVED: &[&str] = &["/nix/store", "/usr", "/etc"];

/// Dotfiles/config a sealed pane keeps read-only so the user's shell and prompt
/// work. Git configuration is excluded because it can name credential helpers
/// and other ambient authentication sources. Reviewed list — adding a credential-bearing path
/// here is a security change. Extend per-user via `[sandbox] mounts`.
///
/// Single **files** only for `git` and `zsh` config dirs: those directories hold
/// credentials by convention (`~/.config/git/credentials`, `~/.zsh_history`),
/// so they are never bound wholesale. The allowlist binds **files only**
/// (`is_file()` after canonicalization); there is no directory entry.
const SEALED_HOME_ALLOW: &[&str] = &[
    ".config/git/ignore",
    ".config/git/attributes",
    ".config/git/allowed_signers",
    ".zshenv",
    ".zshrc",
    ".zprofile",
    ".zlogin",
    ".zlogout",
    ".config/zsh/.zshenv",
    ".config/zsh/.zshrc",
    ".config/zsh/.zprofile",
    ".config/zsh/.zlogin",
    ".config/zsh/.zlogout",
    ".bashrc",
    ".bash_profile",
    ".profile",
    ".inputrc",
    ".config/starship.toml",
];

/// Whether the resolved `target` may be exposed in a sealed `$HOME`: under an
/// approved non-secret root (the home itself minus the deny list, or the Nix
/// store / `/usr` / `/etc`), not under a denied path, and not an *ancestor* of
/// one (a link to `~/.config` would drag `~/.config/gh` in with it).
/// `entries` is `deny_entries(&deny_homes(home))`, resolved once by the caller.
fn sealed_target_ok(target: &Path, home: &Path, entries: &[PathBuf]) -> bool {
    !sealed_deny_hit(target, entries)
        && (target.starts_with(home) || SEALED_ABS_APPROVED.iter().any(|r| target.starts_with(r)))
}

/// Home directories the deny list is resolved against: `$HOME` (both spellings)
/// plus the account's passwd home when it differs. The passwd home is read from
/// `/etc/passwd` for `$USER`/`$LOGNAME` (no libc/cfg; best-effort, absent where
/// there is no passwd file).
fn deny_homes(home: &Path) -> Vec<PathBuf> {
    let mut homes = vec![home.to_path_buf()];
    if let Ok(c) = home.canonicalize() {
        homes.push(c);
    }
    let names: Vec<String> = ["USER", "LOGNAME"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .filter(|v| !v.is_empty())
        .collect();
    if let Ok(passwd) = std::fs::read_to_string("/etc/passwd") {
        for line in passwd.lines() {
            let f: Vec<&str> = line.split(':').collect();
            if f.len() >= 6 && names.iter().any(|n| n == f[0]) && f[5].starts_with('/') {
                let p = PathBuf::from(f[5]);
                if let Ok(c) = p.canonicalize()
                    && !homes.contains(&c)
                {
                    homes.push(c);
                }
                if !homes.contains(&p) {
                    homes.push(p);
                }
            }
        }
    }
    homes
}

/// Every deny entry (absolute) for the given home spellings, including thegn's
/// own state dir wherever `XDG_STATE_HOME` puts it.
/// Building this reads and parses the Atuin config, so callers resolve it once
/// per check rather than once per path spelling or allowlist entry.
fn deny_entries(homes: &[PathBuf]) -> Vec<PathBuf> {
    #[cfg(test)]
    count_deny_entries_build();
    let mut entries = homes
        .iter()
        .flat_map(|h| SEALED_HOME_DENY.iter().map(move |d| h.join(d)))
        .chain(SEALED_ABS_DENY.iter().map(PathBuf::from))
        .chain(
            protected_state_homes()
                .into_iter()
                .map(|dir| dir.join("thegn")),
        )
        .collect::<Vec<_>>();
    if let Some(home) = homes.first() {
        let env = |key: &str| std::env::var_os(key);
        if let Some(data) = atuin_data_dir(home, &env) {
            for name in ["key", "session", "meta.db", "records.db"] {
                entries.push(data.join(name));
            }
        }
        for variable in ["ATUIN_KEY_PATH", "ATUIN_DB_PATH"] {
            if let Some(path) = env(variable).map(PathBuf::from) {
                entries.push(path);
            }
        }
        if let Some(meta) = env("ATUIN_META__DB_PATH").map(PathBuf::from) {
            entries.push(meta);
        }
        if let Some(config_path) = atuin_config_path(home, &env)
            && let Ok(contents) = std::fs::read_to_string(config_path)
            && let Ok(config) = toml::from_str::<toml::Value>(&contents)
        {
            for raw in [
                config.get("key_path").and_then(toml::Value::as_str),
                config
                    .get("meta")
                    .and_then(|meta| meta.get("db_path"))
                    .and_then(toml::Value::as_str),
            ]
            .into_iter()
            .flatten()
            {
                let path = PathBuf::from(raw);
                entries.push(if path.is_absolute() {
                    path
                } else {
                    home.join(path)
                });
            }
        }
    }
    entries
}

/// The one named exception to the deny list: the MANAGED per-account credential
/// dirs thegn itself creates (`$XDG_STATE_HOME/thegn/accounts/<provider>/<slug>`)
/// — strictly below the root, never the root, never the ambient `~/.claude` /
/// `~/.codex` fallback or an adopted account dir.
fn managed_account_exempt(target: &Path) -> bool {
    let root = crate::account::managed_root();
    let mut roots = vec![root.clone()];
    if let Ok(c) = root.canonicalize() {
        roots.push(c);
    }
    roots.iter().any(|r| target != r && target.starts_with(r))
}

/// The private local-only Atuin store exposed to sealed panes. The per-worktree
/// leaf is owner-only and contains no host history, credentials, or sync config.
/// `target` is, or is under, a deny entry.
fn deny_inside(target: &Path, entries: &[PathBuf]) -> bool {
    !managed_account_exempt(target) && entries.iter().any(|d| target.starts_with(d))
}

/// `target` is, or is an ancestor of, a deny entry (it would drag it in).
fn deny_covers(target: &Path, entries: &[PathBuf]) -> bool {
    !managed_account_exempt(target) && entries.iter().any(|d| d.starts_with(target))
}

fn sealed_deny_hit(target: &Path, entries: &[PathBuf]) -> bool {
    deny_inside(target, entries) || deny_covers(target, entries)
}

#[cfg(test)]
thread_local! {
    static DENY_ENTRIES_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn count_deny_entries_build() {
    DENY_ENTRIES_BUILDS.with(|count| count.set(count.get() + 1));
}

#[cfg(test)]
fn deny_entries_builds() -> usize {
    DENY_ENTRIES_BUILDS.with(std::cell::Cell::get)
}

/// Whether a path would be unsafe in a systemd `BindPaths=`/OCI `-v` spec, which
/// are unquoted `a:b[:opts]` strings.
pub fn mount_path_unsafe(p: &str) -> bool {
    p.chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, ':' | '"' | '\'' | '\\'))
}

/// Why `p` cannot be placed verbatim in a systemd path property
/// (`BindPaths=`, `BindReadOnlyPaths=`, `ReadWritePaths=`), or `None` if it is
/// safe. systemd splits these values on whitespace, treats `:` as the
/// source/destination/options delimiter, honours quotes and backslash escapes,
/// expands `%` specifiers, and gives a leading `-`/`+` special meaning. Rather
/// than encode (and trust our reading of) each rule, anything that is not a
/// plain absolute, lexically-normalised path is refused.
pub fn systemd_path_refusal(p: &str) -> Option<&'static str> {
    if p.is_empty() {
        return Some("is empty");
    }
    if !p.starts_with('/') {
        return Some("is not absolute (a leading `-`/`+` or a relative path changes meaning)");
    }
    if mount_path_unsafe(p) {
        return Some("contains whitespace, a control character, a quote, a backslash or ':'");
    }
    if p.contains('%') {
        return Some("contains '%', which systemd expands as a specifier");
    }
    let body = p.strip_suffix('/').unwrap_or(p);
    if body.is_empty() {
        return None; // "/"
    }
    if body[1..].split('/').any(|c| matches!(c, "" | "." | "..")) {
        return Some("is not normalised (empty, `.` or `..` component)");
    }
    None
}

/// `FLAG=host:dest` for a systemd bind property, or the reason the pair cannot
/// be represented. The single encoder every systemd mount goes through.
pub fn systemd_bind_property(flag: &str, host: &str, dest: &str) -> Result<String, String> {
    for p in [host, dest] {
        if let Some(why) = systemd_path_refusal(p) {
            return Err(format!("mount path `{p}` {why}"));
        }
    }
    Ok(format!("{flag}={host}:{dest}"))
}

/// `PROP=path` for a single-path systemd property (`ReadWritePaths=`).
pub fn systemd_path_property(prop: &str, path: &str) -> Result<String, String> {
    match systemd_path_refusal(path) {
        Some(why) => Err(format!("mount path `{path}` {why}")),
        None => Ok(format!("{prop}={path}")),
    }
}

/// The directory that must be bound read-only for `link` (normally
/// `/etc/resolv.conf`) to resolve inside a bwrap sandbox whose `/etc` is bound
/// but whose `/run` is not (THE-730). On a systemd-resolved host the chain is
/// `/etc/resolv.conf -> /etc/static/resolv.conf -> /run/systemd/resolve/
/// stub-resolv.conf`, which dangles in the sandbox without that directory.
///
/// Fail closed: `None` unless the fully-resolved target lies strictly below
/// `runtime_root` (`/run`), in a directory at least one level below it, and
/// outside every `substrate` path already bound. Only the target's parent
/// directory is returned, never `runtime_root` itself.
pub fn resolver_bind_dir(link: &Path, runtime_root: &Path, substrate: &[&str]) -> Option<PathBuf> {
    let target = link.canonicalize().ok()?;
    let dir = target.parent()?;
    if dir == runtime_root || !dir.starts_with(runtime_root) {
        return None;
    }
    // Only expose directories used by known host resolver implementations.
    // In particular, never make arbitrary /run state such as per-user sockets
    // visible inside the sandbox.
    let allowed = [
        runtime_root.join("systemd/resolve"),
        runtime_root.join("NetworkManager"),
        runtime_root.join("resolvconf"),
        runtime_root.join("connman"),
    ];
    if !allowed.iter().any(|path| dir == path) {
        return None;
    }
    if substrate.iter().any(|s| dir.starts_with(s)) {
        return None;
    }
    Some(dir.to_path_buf())
}

/// Canonicalize `p`, tolerating a missing tail (canonicalize the deepest
/// existing ancestor, re-append the rest) so a not-yet-created destination is
/// still resolved through any symlinked parent.
fn resolve_lenient(p: &Path) -> PathBuf {
    if let Ok(c) = p.canonicalize() {
        return c;
    }
    let mut tail = Vec::new();
    let mut cur = p;
    while let Some(parent) = cur.parent() {
        if let Some(component) = cur.components().next_back() {
            match component {
                std::path::Component::Normal(name) => tail.push(name.to_os_string()),
                std::path::Component::ParentDir => tail.push("..".into()),
                _ => {}
            }
        }
        if let Ok(c) = parent.canonicalize() {
            let resolved = tail.iter().rev().fold(c, |acc, n| acc.join(n));
            return normalize_path_lexically(&resolved);
        }
        cur = parent;
    }
    p.to_path_buf()
}

fn normalize_path_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    let mut rooted = false;
    for component in path.components() {
        match component {
            std::path::Component::RootDir => {
                rooted = true;
                normalized.push(std::path::MAIN_SEPARATOR_STR);
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !normalized.pop() && !rooted {
                    normalized.push("..");
                }
            }
            std::path::Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            std::path::Component::Normal(part) => normalized.push(part),
        }
    }
    normalized
}

/// Each spelling of a mount path (lexical and canonicalized) for deny checks.
fn spellings(p: &str) -> [PathBuf; 2] {
    let raw = PathBuf::from(p);
    let resolved = resolve_lenient(&raw);
    [
        normalize_path_lexically(&raw),
        normalize_path_lexically(&resolved),
    ]
}

/// Whether a path reaches any protected host path, either by residing inside
/// it or by naming an ancestor that would expose it. Compare both the supplied
/// spelling and the lenient canonical spelling so dangling tails cannot hide a
/// symlinked parent.
pub(crate) fn path_reaches_protected(path: &Path, protected: &[PathBuf]) -> bool {
    let path = path.to_string_lossy();
    let source_spellings = spellings(&path);
    source_spellings.iter().any(|spelling| {
        protected.iter().any(|entry| {
            let entry_canonical = resolve_lenient(entry);
            let entry_spellings = [
                normalize_path_lexically(entry),
                normalize_path_lexically(&entry_canonical),
            ];
            entry_spellings
                .iter()
                .any(|candidate| spelling.starts_with(candidate) || candidate.starts_with(spelling))
        })
    })
}

/// Whether a user/default `[sandbox] mounts` entry (host path AND destination,
/// lexically and canonicalized) reaches the sealed deny list — inside it OR as
/// an ancestor of it. Sealed panes drop such entries: `mounts` is the extension
/// point for the allowlist, never a way to bring `~/.gnupg` or `~/.ssh` back.
pub fn sealed_denies_mount(m: &Mount, home: &Path) -> bool {
    let entries = deny_entries(&deny_homes(home));
    [&m.host, &m.dest]
        .iter()
        .any(|p| spellings(p).iter().any(|s| sealed_deny_hit(s, &entries)))
}

/// A mount whose host path or destination lies inside the deny list (the final
/// argv builders drop these).
pub fn sealed_mount_inside_deny(m: &Mount, home: &Path) -> bool {
    let e = deny_entries(&deny_homes(home));
    [&m.host, &m.dest]
        .iter()
        .any(|p| spellings(p).iter().any(|s| deny_inside(s, &e)))
}

/// A mount whose HOST path is, or is an ancestor of, a deny entry — the whole
/// tree (secrets included) would be exposed. The gate refuses these launches.
pub fn sealed_mount_covers_deny(m: &Mount, home: &Path) -> bool {
    sealed_mount_covers_deny_for(m, home, None)
}

pub(crate) fn sealed_mount_covers_deny_for(
    m: &Mount,
    home: &Path,
    worktree: Option<&Path>,
) -> bool {
    if worktree.is_some_and(|worktree| verified_private_atuin_mount(m, home, worktree)) {
        return false;
    }
    let e = deny_entries(&deny_homes(home));
    spellings(&m.host).iter().any(|s| deny_covers(s, &e))
}

fn verified_private_atuin_mount(m: &Mount, home: &Path, worktree: &Path) -> bool {
    verified_private_atuin_mount_at(&crate::util::xdg_state_home(), m, home, worktree)
}

fn verified_private_atuin_mount_at(
    state_home: &Path,
    m: &Mount,
    home: &Path,
    worktree: &Path,
) -> bool {
    let expected = state_home.join("thegn/atuin").join(crate::util::short_hash(
        worktree.to_string_lossy().as_ref(),
        12,
    ));
    let source = Path::new(&m.host);
    !m.ro
        && !m.cache
        && source == expected
        && Path::new(&m.dest) == home.join(".atuin")
        && std::fs::symlink_metadata(source)
            .is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink())
        && source.join("config.toml").is_file()
}

/// The `[sandbox] mounts` entries a sealed launch drops, as host paths (never
/// contents). Used by the resolver and by `thegn doctor`.
pub fn sealed_dropped_cfg_mounts(cfg_mounts: &[String], home: &Path) -> Vec<String> {
    cfg_mounts
        .iter()
        .filter_map(|m| parse_mount_checked(m).ok())
        .filter(|m| sealed_denies_mount(m, home))
        .map(|m| m.host)
        .collect()
}

/// Defence against a symlink swapped in after resolution: re-check, just before
/// the argv is built, that a mount still resolves outside the deny list, and
/// that an allowlist-shaped mount (read-only, destined under the sealed `$HOME`)
/// still resolves into an approved root. Fail-safe (the mount is omitted).
pub fn sealed_mount_still_ok(m: &Mount, home: &Path, worktree: &Path) -> bool {
    sealed_mount_still_ok_for_worktree(m, home, worktree, false)
}

pub(crate) fn sealed_mount_still_ok_for_worktree(
    m: &Mount,
    home: &Path,
    worktree: &Path,
    allow_issue_handoff: bool,
) -> bool {
    // Pipeline handoffs live below thegn's state root, which is otherwise
    // denied to sealed agents. Admit only the path-preserving directory whose
    // hash matches this worktree and whose leaf is a valid Linear issue key.
    if allow_issue_handoff && scoped_issue_handoff_mount(m, home, worktree) {
        return true;
    }
    if !verified_private_atuin_mount(m, home, worktree) && sealed_mount_inside_deny(m, home) {
        return false;
    }
    // Only mounts that ORIGINATE from `sealed_home_allowlist` (read-only, destined
    // for one of its fixed `$HOME`-relative paths) must resolve into an approved
    // root; a user entry such as `/srv/data:~/data:ro` is the user's own choice.
    let from_allowlist = m.ro
        && !m.cache
        && SEALED_HOME_ALLOW
            .iter()
            .any(|rel| Path::new(&m.dest) == home.join(rel));
    if from_allowlist {
        let canon_home = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
        let entries = deny_entries(&deny_homes(&canon_home));
        return sealed_target_ok(&resolve_lenient(Path::new(&m.host)), &canon_home, &entries);
    }
    true
}

fn scoped_issue_handoff_mount(mount: &Mount, home: &Path, worktree: &Path) -> bool {
    if mount.ro || mount.cache || mount.host != mount.dest {
        return false;
    }
    let Ok(worktree) = worktree.canonicalize() else {
        return false;
    };
    #[cfg(unix)]
    let root_bytes = {
        use std::os::unix::ffi::OsStrExt;
        worktree.as_os_str().as_bytes().to_vec()
    };
    #[cfg(not(unix))]
    let root_bytes = worktree.to_string_lossy().into_owned().into_bytes();
    let hash = crate::util::hex_lower(sha2::Sha256::digest(root_bytes));
    let state_root = absolute_state_home().join("thegn");
    let destination = Path::new(&mount.dest);
    let denied_entries = deny_entries(&deny_homes(home));
    if denied_entries.iter().any(|denied| {
        denied != &state_root
            && (destination.starts_with(denied) || denied.starts_with(destination))
    }) {
        return false;
    }
    let handoff_root = state_root.join("worktrees").join(hash).join("pipeline");
    let Ok(relative) = destination.strip_prefix(&handoff_root) else {
        return false;
    };
    let mut components = relative.components();
    let Some(issue) = components.next().and_then(|part| part.as_os_str().to_str()) else {
        return false;
    };
    if components.next().is_some() || !valid_linear_issue(issue) {
        return false;
    }
    let expected = handoff_root.join(issue);
    if destination != expected.as_path() || Path::new(&mount.host) != expected.as_path() {
        return false;
    }
    // The bind source was created on the host. Reject symlink aliases in the
    // worktree hash, state path, or issue leaf, then reject symlink escapes
    // added below the issue directory.
    let (Ok(resolved_source), Ok(resolved_expected)) = (
        Path::new(&mount.host).canonicalize(),
        expected.canonicalize(),
    ) else {
        return false;
    };
    if !expected.is_dir()
        || resolved_source != resolved_expected
        || handoff_path_contains_symlink(&expected, &state_root)
        || handoff_tree_contains_symlink(&expected)
    {
        return false;
    }
    !denied_entries.iter().any(|denied| {
        denied != &state_root && (expected.starts_with(denied) || denied.starts_with(&expected))
    })
}

fn handoff_path_contains_symlink(path: &Path, state_root: &Path) -> bool {
    let stop = state_root.parent().unwrap_or(state_root);
    let mut current = path;
    loop {
        let Ok(metadata) = std::fs::symlink_metadata(current) else {
            return true;
        };
        if metadata.file_type().is_symlink() {
            return true;
        }
        if current == stop {
            return false;
        }
        let Some(parent) = current.parent() else {
            return true;
        };
        current = parent;
    }
}

fn handoff_tree_contains_symlink(root: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(root) else {
        return true;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return true;
        };
        let Ok(file_type) = entry.file_type() else {
            return true;
        };
        if file_type.is_symlink()
            || (file_type.is_dir() && handoff_tree_contains_symlink(&entry.path()))
        {
            return true;
        }
    }
    false
}

/// The instance-owned state root (`THEGN_STATE_DIR`) when it is absolute.
fn owned_state_home() -> Option<PathBuf> {
    std::env::var_os(crate::util::THEGN_STATE_DIR_ENV)
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
}

/// The effective state root: the instance-owned root, else the XDG-derived one.
fn absolute_state_home() -> PathBuf {
    owned_state_home().unwrap_or_else(xdg_absolute_state_home)
}

/// Every state root whose `thegn` directory a sealed agent must not reach: the
/// effective root and the shell's XDG-derived one, which can hold another
/// instance's DB and bearer credentials (THE-4034).
fn protected_state_homes() -> Vec<PathBuf> {
    let mut homes = vec![absolute_state_home()];
    let xdg = xdg_absolute_state_home();
    if !homes.contains(&xdg) {
        homes.push(xdg);
    }
    homes
}

fn xdg_absolute_state_home() -> PathBuf {
    let xdg = std::env::var_os("XDG_STATE_HOME").filter(|value| !value.is_empty());
    let configured = if cfg!(windows) {
        xdg.or_else(|| std::env::var_os("LOCALAPPDATA"))
    } else {
        xdg
    };
    if let Some(path) = configured
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return path;
    }
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(if cfg!(windows) { "C:/" } else { "/" }));
    if cfg!(windows) {
        home.join("AppData/Local")
    } else {
        home.join(".local/state")
    }
}

fn valid_linear_issue(issue: &str) -> bool {
    let Some(suffix) = issue.strip_prefix("THE-") else {
        return false;
    };
    suffix
        .as_bytes()
        .first()
        .is_some_and(|first| (b'1'..=b'9').contains(first))
        && suffix.bytes().all(|byte| byte.is_ascii_digit())
}

/// Whether `host` is one of the built-in agent config dirs (`~/.claude`,
/// `~/.codex`, or the env-selected `CLAUDE_CONFIG_DIR`/`CODEX_HOME`), or a
/// runtime-state entry inside one, that a sealed launch always drops —
/// dropping those is expected, not worth a warning.
pub fn is_builtin_agent_carve(host: &str) -> bool {
    let h = Path::new(host);
    let home = std::env::var("HOME").unwrap_or_default();
    crate::account::providers().iter().any(|p| {
        crate::account::effective_config_dir(p).is_some_and(|d| h.starts_with(&d))
            || (!home.is_empty() && h.starts_with(Path::new(&home).join(p.default_dir)))
    })
}

/// The read-only `$HOME` allowlist for a sealed sandbox, resolved against the
/// real filesystem under `home`. Each entry is bound from its **canonical
/// target** (so a dotfile symlink needs no in-guest link target) at its
/// `$HOME`-relative destination; an entry that is missing, dangling, or whose
/// target resolves into a denied/unapproved location is dropped silently.
pub fn sealed_home_allowlist(home: &Path) -> Vec<Mount> {
    let Ok(canon_home) = home.canonicalize() else {
        return Vec::new();
    };
    let mut entries: Option<Vec<PathBuf>> = None;
    SEALED_HOME_ALLOW
        .iter()
        .filter_map(|rel| {
            let target = home.join(rel).canonicalize().ok()?;
            if !target.is_file() {
                return None;
            }
            let entries = entries.get_or_insert_with(|| deny_entries(&deny_homes(&canon_home)));
            sealed_target_ok(&target, &canon_home, entries.as_slice()).then(|| Mount {
                host: target.to_string_lossy().into_owned(),
                dest: home.join(rel).to_string_lossy().into_owned(),
                ro: true,
                cache: false,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn control_mount_plan(
        control_dir: &Path,
        mounts: &[Mount],
    ) -> (PathBuf, crate::sandbox_control_guard::MaskPlan) {
        let host_mounts: Vec<_> = mounts
            .iter()
            .map(|mount| (PathBuf::from(&mount.host), PathBuf::from(&mount.dest)))
            .collect();
        let mount_refs: Vec<_> = host_mounts
            .iter()
            .map(|(host, dest)| (host.as_path(), dest.as_path()))
            .collect();
        let controls = vec![control_dir.to_path_buf()];
        let (mapped, unresolved) =
            crate::sandbox_control_guard::in_sandbox_paths(&controls, &mount_refs);
        assert_eq!(unresolved, None);
        assert_eq!(
            mapped.len(),
            1,
            "control directory must be visible in the plan"
        );
        let mapped_control = mapped[0].clone();
        let visible_roots: Vec<_> = host_mounts.iter().map(|(_, dest)| dest.as_path()).collect();
        let plan = crate::sandbox_control_guard::mount_inside_control_dir(&controls, &mount_refs)
            .map_or_else(
                || {
                    crate::sandbox_control_guard::plan(
                        &mapped,
                        &visible_roots,
                        &visible_roots,
                        &|path| {
                            mount_refs.iter().any(|(host, dest)| {
                                path.strip_prefix(dest).is_ok_and(|relative| {
                                    std::fs::metadata(host.join(relative))
                                        .is_ok_and(|metadata| metadata.is_dir())
                                })
                            })
                        },
                    )
                },
                crate::sandbox_control_guard::MaskPlan::Refuse,
            );
        (mapped_control, plan)
    }

    fn assert_no_writable_control_bind(control_dir: &Path, mounts: &[Mount]) {
        for mount in mounts.iter().filter(|mount| !mount.ro) {
            let dest = Path::new(&mount.dest);
            assert_ne!(
                dest, control_dir,
                "control directory must never be bound writable: {}",
                mount.dest
            );
            assert!(
                !dest.starts_with(control_dir),
                "a child of the control directory must never be bound writable: {}",
                mount.dest
            );
        }
    }

    #[test]
    fn symlinked_socket_dir_is_masked_without_a_writable_control_bind() {
        let state = crate::testenv::IsolatedState::new();
        let runtime = crate::testenv::symlinked_tempdir();
        let control_dir = runtime.path().join("thegn");
        std::fs::create_dir_all(&control_dir).unwrap();
        let unrelated = state.root().join("cache");
        std::fs::create_dir(&unrelated).unwrap();
        let mounts = vec![
            Mount {
                host: runtime.path().display().to_string(),
                dest: "/runtime".into(),
                ro: true,
                cache: false,
            },
            Mount {
                host: unrelated.display().to_string(),
                dest: "/cache".into(),
                ro: false,
                cache: true,
            },
        ];

        let (mapped_control, plan) = control_mount_plan(&control_dir, &mounts);
        assert_eq!(
            plan,
            crate::sandbox_control_guard::MaskPlan::Mask(vec![mapped_control.clone()])
        );
        assert_no_writable_control_bind(&mapped_control, &mounts);
    }

    #[test]
    fn custom_control_path_is_masked_without_a_writable_control_bind() {
        let state = crate::testenv::IsolatedState::new();
        let control_dir = state.root().join("custom-control");
        std::fs::create_dir(&control_dir).unwrap();
        let unrelated = state.root().join("scratch");
        std::fs::create_dir(&unrelated).unwrap();
        let mounts = vec![
            Mount {
                host: state.root().display().to_string(),
                dest: "/home".into(),
                ro: true,
                cache: false,
            },
            Mount {
                host: unrelated.display().to_string(),
                dest: "/scratch".into(),
                ro: false,
                cache: false,
            },
        ];

        let (mapped_control, plan) = control_mount_plan(&control_dir, &mounts);
        assert_eq!(
            plan,
            crate::sandbox_control_guard::MaskPlan::Mask(vec![mapped_control.clone()])
        );
        assert_no_writable_control_bind(&mapped_control, &mounts);
    }

    #[test]
    fn preexisting_symlink_at_socket_location_is_refused_without_a_writable_control_bind() {
        let state = crate::testenv::IsolatedState::new();
        let socket_location = crate::testenv::symlinked_tempdir();
        let unrelated = state.root().join("scratch");
        std::fs::create_dir(&unrelated).unwrap();
        let mounts = vec![
            Mount {
                host: socket_location.real_path().display().to_string(),
                dest: "/runtime".into(),
                ro: true,
                cache: false,
            },
            Mount {
                host: unrelated.display().to_string(),
                dest: "/scratch".into(),
                ro: false,
                cache: false,
            },
        ];

        // The guard tracks the socket's parent directory. A pre-existing
        // symlink at that location is the exact bind destination, so masking
        // it would hide the entire mount and must refuse the plan.
        let (mapped_control, plan) = control_mount_plan(socket_location.path(), &mounts);
        assert!(matches!(
            plan,
            crate::sandbox_control_guard::MaskPlan::Refuse(refusal)
                if refusal.control_dir == mapped_control
                    && refusal.visible_through == Path::new("/runtime")
        ));
        assert_no_writable_control_bind(&mapped_control, &mounts);
    }

    #[cfg(unix)]
    fn private_tempdir() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        std::fs::set_permissions(td.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        td
    }

    #[cfg(unix)]
    #[test]
    fn xdg_report_exposes_invalid_roots_and_overlap() {
        use std::os::unix::ffi::OsStringExt;
        use std::os::unix::fs::symlink;

        let td = private_tempdir();
        let base = td.path().canonicalize().unwrap();
        let home = base.join("home");
        let state = base.join("state");
        let data = base.join("data");
        std::fs::create_dir_all(state.join("bash")).unwrap();
        std::fs::create_dir_all(&data).unwrap();

        let symlink_root = base.join("state-link");
        symlink(&state, &symlink_root).unwrap();
        let symlink_env = |key: &str| match key {
            "XDG_STATE_HOME" => Some(symlink_root.as_os_str().to_owned()),
            _ => None,
        };
        let (mounts, omissions) =
            xdg_carveout_report_at(SandboxProfile::Hardened, &home, &symlink_env);
        assert!(mounts.iter().all(|mount| !mount.dest.ends_with("/bash")));
        assert!(omissions.iter().any(|entry| {
            entry.path == symlink_root && entry.reason == XdgOmission::SymlinkedRoot
        }));

        let non_utf8 = std::ffi::OsString::from_vec(vec![b'/', 0xff]);
        let invalid_env = |key: &str| match key {
            "XDG_STATE_HOME" => Some(non_utf8.clone()),
            _ => None,
        };
        let (_, omissions) = xdg_carveout_report_at(SandboxProfile::Hardened, &home, &invalid_env);
        assert!(
            omissions
                .iter()
                .any(|entry| entry.reason == XdgOmission::InvalidRoot)
        );

        let relative_env = |key: &str| match key {
            "XDG_STATE_HOME" => Some("relative".into()),
            _ => None,
        };
        let (_, omissions) = xdg_carveout_report_at(SandboxProfile::Hardened, &home, &relative_env);
        assert!(
            omissions
                .iter()
                .any(|entry| entry.reason == XdgOmission::RelativeRoot)
        );

        let missing = base.join("missing-state");
        let missing_env = |key: &str| match key {
            "XDG_STATE_HOME" => Some(missing.as_os_str().to_owned()),
            _ => None,
        };
        let (_, omissions) = xdg_carveout_report_at(SandboxProfile::Hardened, &home, &missing_env);
        assert!(
            omissions
                .iter()
                .any(|entry| { entry.path == missing && entry.reason == XdgOmission::MissingRoot })
        );

        let file_root = base.join("state-file");
        std::fs::write(&file_root, "").unwrap();
        let file_env = |key: &str| match key {
            "XDG_STATE_HOME" => Some(file_root.as_os_str().to_owned()),
            _ => None,
        };
        let (_, omissions) = xdg_carveout_report_at(SandboxProfile::Hardened, &home, &file_env);
        assert!(
            omissions
                .iter()
                .any(|entry| entry.path == file_root && entry.reason == XdgOmission::NotDirectory)
        );

        let root_env = |key: &str| match key {
            "XDG_STATE_HOME" => Some(std::path::PathBuf::from("/").into_os_string()),
            _ => None,
        };
        let (_, omissions) = xdg_carveout_report_at(SandboxProfile::Hardened, &home, &root_env);
        assert!(
            omissions
                .iter()
                .any(|entry| entry.reason == XdgOmission::UnresolvableParent)
        );

        let dotdot_root = state.join("..");
        let dotdot_env = |key: &str| match key {
            "XDG_STATE_HOME" => Some(dotdot_root.as_os_str().to_owned()),
            _ => None,
        };
        let (_, omissions) = xdg_carveout_report_at(SandboxProfile::Hardened, &home, &dotdot_env);
        assert!(
            omissions
                .iter()
                .any(|entry| entry.reason == XdgOmission::UnresolvableRoot)
        );

        let nested = state.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let overlap_env = |key: &str| match key {
            "XDG_STATE_HOME" => Some(state.as_os_str().to_owned()),
            "XDG_DATA_HOME" => Some(nested.as_os_str().to_owned()),
            _ => None,
        };
        let (_, omissions) = xdg_carveout_report_at(SandboxProfile::Hardened, &home, &overlap_env);
        assert_eq!(
            omissions
                .iter()
                .filter(|entry| entry.reason == XdgOmission::OverlappingRoots)
                .count(),
            2
        );
    }

    #[cfg(unix)]
    #[test]
    fn xdg_report_exposes_unsafe_leaf_omissions_and_benign_defaults() {
        use std::os::unix::fs::symlink;

        let td = private_tempdir();
        let base = td.path().canonicalize().unwrap();
        let home = base.join("home");
        let state = base.join("state");
        let data = base.join("data");
        let outside = base.join("outside");
        std::fs::create_dir_all(state.join("thegn/bash")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        symlink(state.join("thegn/bash"), state.join("bash")).unwrap();
        symlink(&outside, data.join("fish")).unwrap();
        symlink(base.join("missing-leaf"), data.join("atuin")).unwrap();
        std::fs::write(data.join("zoxide"), "").unwrap();
        let env = |key: &str| match key {
            "XDG_STATE_HOME" => Some(state.as_os_str().to_owned()),
            "XDG_DATA_HOME" => Some(data.as_os_str().to_owned()),
            _ => None,
        };
        let (_, omissions) = xdg_carveout_report_at(SandboxProfile::Hardened, &home, &env);
        assert!(
            omissions
                .iter()
                .any(|entry| entry.reason == XdgOmission::ProtectedState)
        );
        assert!(
            omissions
                .iter()
                .any(|entry| entry.reason == XdgOmission::LeafEscapesRoot)
        );
        assert!(
            omissions
                .iter()
                .any(|entry| entry.reason == XdgOmission::LeafNotDirectory)
        );
        assert!(
            omissions
                .iter()
                .any(|entry| entry.reason == XdgOmission::UnresolvableLeaf)
        );

        let runtime_state = base.join("runtime-state");
        std::fs::create_dir_all(runtime_state.join("bash/run")).unwrap();
        symlink(runtime_state.join("bash"), runtime_state.join("thegn")).unwrap();
        let runtime_env = |key: &str| match key {
            "XDG_STATE_HOME" => Some(runtime_state.as_os_str().to_owned()),
            _ => None,
        };
        let (_, runtime_omissions) =
            xdg_carveout_report_at(SandboxProfile::Hardened, &home, &runtime_env);
        assert!(
            runtime_omissions
                .iter()
                .any(|entry| entry.reason == XdgOmission::ProtectedRuntime)
        );

        let defaults = |_key: &str| None;
        let (_, omissions) = xdg_carveout_report_at(SandboxProfile::Hardened, &home, &defaults);
        assert!(omissions.is_empty(), "missing default roots are benign");

        for reason in [
            XdgOmission::InvalidRoot,
            XdgOmission::RelativeRoot,
            XdgOmission::MissingRoot,
            XdgOmission::SymlinkedRoot,
            XdgOmission::NotDirectory,
            XdgOmission::UnresolvableRoot,
            XdgOmission::UnresolvableParent,
            XdgOmission::OverlappingRoots,
            XdgOmission::UnresolvableLeaf,
            XdgOmission::LeafEscapesRoot,
            XdgOmission::LeafNotDirectory,
            XdgOmission::ProtectedState,
            XdgOmission::ProtectedRuntime,
        ] {
            assert!(!reason.as_str().is_empty());
        }
    }

    #[test]
    fn xdg_carveouts_protect_the_instance_owned_state_root_and_keep_ordinary_leaves() {
        let td = tempfile::tempdir().unwrap();
        let base = td.path().canonicalize().unwrap();
        let home = base.join("home");
        let state = base.join("state");
        let data = base.join("data");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(state.join("bash")).unwrap();
        // The instance-owned root sits inside the XDG `zsh` leaf, so carving
        // that leaf would expose the owned thegn state.
        let owned = state.join("zsh");
        std::fs::create_dir_all(owned.join("thegn")).unwrap();
        let env = |key: &str| match key {
            "XDG_STATE_HOME" => Some(state.as_os_str().to_owned()),
            "XDG_DATA_HOME" => Some(data.as_os_str().to_owned()),
            "THEGN_STATE_DIR" => Some(owned.as_os_str().to_owned()),
            _ => None,
        };
        let (mounts, omissions) = xdg_carveout_report_at(SandboxProfile::Hardened, &home, &env);
        assert!(
            omissions
                .iter()
                .any(|entry| entry.reason == XdgOmission::ProtectedState && entry.path == owned),
            "{omissions:?}"
        );
        assert!(!mounts.iter().any(|mount| Path::new(&mount.host) == owned));
        assert!(
            mounts
                .iter()
                .any(|mount| Path::new(&mount.host) == state.join("bash")),
            "ordinary shell-history carveouts stay"
        );
    }

    #[test]
    fn sealed_view_protects_both_state_trees_and_admits_only_the_owned_handoff() {
        use sha2::Digest;

        let owned_dir = tempfile::tempdir().unwrap();
        let owned_root = owned_dir.path().canonicalize().unwrap();
        let owned_str = owned_root.to_string_lossy().into_owned();
        // XDG names the former tree, outside the conventional HOME-relative paths.
        let state = crate::testenv::IsolatedState::with_env(&[(
            crate::util::THEGN_STATE_DIR_ENV,
            owned_str.as_str(),
        )]);
        let home = state.root().to_path_buf();
        let former = state.root().join("state/thegn");
        std::fs::create_dir_all(&former).unwrap();
        std::fs::create_dir_all(owned_root.join("thegn")).unwrap();
        for protected in [&former, &owned_root.join("thegn")] {
            let mount = Mount {
                host: protected.to_string_lossy().into_owned(),
                dest: "/srv/view".into(),
                ro: true,
                cache: false,
            };
            assert!(
                sealed_denies_mount(&mount, &home),
                "{}",
                protected.display()
            );
        }

        let worktree = tempfile::tempdir().unwrap();
        let worktree_root = worktree.path().canonicalize().unwrap();
        #[cfg(unix)]
        let hash = {
            use std::os::unix::ffi::OsStrExt;
            crate::util::hex_lower(sha2::Sha256::digest(worktree_root.as_os_str().as_bytes()))
        };
        #[cfg(not(unix))]
        let hash = crate::util::hex_lower(sha2::Sha256::digest(
            worktree_root.to_string_lossy().as_bytes().to_vec(),
        ));
        let handoff_in = |root: &Path| {
            let path = root
                .join("thegn/worktrees")
                .join(&hash)
                .join("pipeline/THE-3117");
            std::fs::create_dir_all(&path).unwrap();
            let host = path.to_string_lossy().into_owned();
            Mount {
                host: host.clone(),
                dest: host,
                ro: false,
                cache: false,
            }
        };
        assert!(sealed_mount_still_ok_for_worktree(
            &handoff_in(&owned_root),
            &home,
            &worktree_root,
            true,
        ));
        assert!(!sealed_mount_still_ok_for_worktree(
            &handoff_in(&state.root().join("state")),
            &home,
            &worktree_root,
            true,
        ));
    }

    #[test]
    fn xdg_roots_mount_only_approved_existing_leaves_and_keep_destinations() {
        let td = tempfile::tempdir().unwrap();
        let base = td.path().canonicalize().unwrap();
        let home = base.join("home");
        let state = base.join("state");
        let data = base.join("data");
        // The Atuin carve-out checks its source against the canonical home,
        // so the home must exist, as a real one does.
        std::fs::create_dir_all(&home).unwrap();
        for path in [
            state.join("bash"),
            state.join("zsh"),
            state.join("thegn"),
            data.join("fish"),
            data.join("zoxide"),
            data.join("atuin"),
            data.join("other"),
        ] {
            std::fs::create_dir_all(path).unwrap();
        }
        let lookup = |key: &str| match key {
            "XDG_STATE_HOME" => Some(state.as_os_str().to_owned()),
            "XDG_DATA_HOME" => Some(data.as_os_str().to_owned()),
            _ => None,
        };
        let mounts = default_writable_carveouts_at(SandboxProfile::Hardened, &home, &lookup);
        for path in [
            state.join("bash"),
            state.join("zsh"),
            data.join("fish"),
            data.join("zoxide"),
            data.join("atuin"),
        ] {
            assert!(
                mounts
                    .iter()
                    .any(|mount| mount.dest == path.to_string_lossy().as_ref()),
                "missing {path:?}"
            );
        }
        assert!(
            mounts
                .iter()
                .all(|mount| mount.dest != state.to_string_lossy().as_ref()
                    && mount.dest != data.to_string_lossy().as_ref()
                    && mount.dest != state.join("thegn").to_string_lossy().as_ref()
                    && mount.dest != data.join("thegn").to_string_lossy().as_ref())
        );
        let sealed = default_writable_carveouts_at(SandboxProfile::Sealed, &home, &lookup);
        assert!(
            sealed
                .iter()
                .all(|mount| mount.dest != data.join("atuin").to_string_lossy().as_ref())
        );

        let relative = |key: &str| match key {
            "XDG_STATE_HOME" => Some("relative".into()),
            "XDG_DATA_HOME" => Some(data.as_os_str().to_owned()),
            _ => None,
        };
        let invalid = default_writable_carveouts_at(SandboxProfile::Hardened, &home, &relative);
        assert!(invalid.iter().all(|mount| !mount.dest.ends_with("/bash")));

        let default_home = base.join("default-home");
        for path in [
            default_home.join(".local/state/bash"),
            default_home.join(".local/share/fish"),
        ] {
            std::fs::create_dir_all(path).unwrap();
        }
        let no_overrides = |_key: &str| None;
        let defaults =
            default_writable_carveouts_at(SandboxProfile::Hardened, &default_home, &no_overrides);
        assert!(defaults.iter().any(|mount| {
            mount.dest
                == default_home
                    .join(".local/state/bash")
                    .to_string_lossy()
                    .as_ref()
        }));
        assert!(defaults.iter().any(|mount| {
            mount.dest
                == default_home
                    .join(".local/share/fish")
                    .to_string_lossy()
                    .as_ref()
        }));

        std::fs::create_dir_all(state.join("nested")).unwrap();
        let overlap = |key: &str| match key {
            "XDG_STATE_HOME" => Some(state.as_os_str().to_owned()),
            "XDG_DATA_HOME" => Some(state.join("nested").into_os_string()),
            _ => None,
        };
        let overlapping = default_writable_carveouts_at(SandboxProfile::Hardened, &home, &overlap);
        assert!(
            overlapping.iter().all(|mount| {
                !mount.dest.ends_with("/bash") && !mount.dest.ends_with("/zoxide")
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn atuin_data_dir_prefers_modern_then_falls_back_to_legacy_and_resolves_leaf_links() {
        use std::os::unix::fs::symlink;

        let td = private_tempdir();
        let base = td.path().canonicalize().unwrap();
        let home = base.join("home");
        let modern = home.join(".atuin/data");
        let legacy = home.join(".local/share/atuin");
        let no_env = |_key: &str| None;

        std::fs::create_dir_all(&legacy).unwrap();
        assert_eq!(atuin_data_dir(&home, &no_env), Some(legacy.clone()));

        std::fs::create_dir_all(&modern).unwrap();
        assert_eq!(atuin_data_dir(&home, &no_env), Some(modern.clone()));

        let target = home.join("private-atuin-data");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::remove_dir_all(&modern).unwrap();
        symlink(&target, &modern).unwrap();
        let mut omissions = Vec::new();
        let mount = approved_atuin_mount(&modern, &home, false, &mut omissions).unwrap();
        assert_eq!(mount.host, target.to_string_lossy());
        assert_eq!(mount.dest, modern.to_string_lossy());
        assert!(omissions.is_empty());

        let real_home = base.join("real-home");
        let home_alias = base.join("home-alias");
        std::fs::create_dir_all(real_home.join(".atuin/data")).unwrap();
        symlink(&real_home, &home_alias).unwrap();
        let alias_path = home_alias.join(".atuin/data");
        let alias_mount =
            approved_atuin_mount(&alias_path, &home_alias, false, &mut omissions).unwrap();
        assert_eq!(alias_mount.dest, alias_path.to_string_lossy());
        assert_eq!(
            alias_mount.host,
            real_home.join(".atuin/data").to_string_lossy()
        );

        let forbidden = real_home.join(".config");
        std::fs::create_dir_all(&forbidden).unwrap();
        let forbidden_leaf = home_alias.join("forbidden-data");
        symlink(&forbidden, &forbidden_leaf).unwrap();
        assert!(
            approved_atuin_mount(&forbidden_leaf, &home_alias, false, &mut omissions).is_none()
        );

        let override_root = home.join("atuin-custom");
        std::fs::create_dir_all(override_root.join("data")).unwrap();
        let atuin_home_env =
            |key: &str| (key == "ATUIN_HOME").then(|| override_root.as_os_str().to_owned());
        assert_eq!(
            atuin_data_dir(&home, &atuin_home_env),
            Some(override_root.join("data"))
        );
        let relative_home = |_key: &str| Some("relative".into());
        assert!(atuin_data_dir(&home, &relative_home).is_some_and(|path| path.is_absolute()));
        let data_override = override_root.join("custom-data");
        let data_env =
            |key: &str| (key == "ATUIN_DATA_DIR").then(|| data_override.as_os_str().to_owned());
        assert_eq!(atuin_data_dir(&home, &data_env), Some(data_override));

        let configured = home.join("configured-atuin-data");
        std::fs::write(
            home.join(".atuin/config.toml"),
            "data_dir = \"~/configured-atuin-data\"\n",
        )
        .unwrap();
        assert_eq!(atuin_data_dir(&home, &no_env), Some(configured.clone()));

        let legacy_config = home.join("legacy-config/atuin/config.toml");
        std::fs::create_dir_all(legacy_config.parent().unwrap()).unwrap();
        std::fs::write(&legacy_config, "data_dir = \"~/lower-priority\"\n").unwrap();
        std::fs::write(home.join(".atuin/config.toml"), "update_check = false\n").unwrap();
        let legacy_config_env = |key: &str| {
            (key == "XDG_CONFIG_HOME").then(|| home.join("legacy-config").into_os_string())
        };
        assert_eq!(
            atuin_data_dir(&home, &legacy_config_env),
            Some(modern.clone())
        );
        std::fs::write(
            home.join(".atuin/config.toml"),
            "db_path = \"~/separate-history/history.db\"\n",
        )
        .unwrap();
        let database_dir = home.join("separate-history");
        std::fs::create_dir_all(&database_dir).unwrap();
        assert_eq!(
            atuin_database_dir(&home, &no_env),
            Some(database_dir.clone())
        );
        let database_mounts =
            default_writable_carveouts_at(SandboxProfile::Hardened, &home, &no_env);
        assert!(
            database_mounts
                .iter()
                .any(|mount| mount.dest == database_dir.to_string_lossy())
        );

        let xdg_home = base.join("xdg-home");
        std::fs::create_dir_all(xdg_home.join(".local/share/atuin")).unwrap();
        let xdg_data = base.join("xdg-data");
        let xdg_data_env =
            |key: &str| (key == "XDG_DATA_HOME").then(|| xdg_data.as_os_str().to_owned());
        assert_eq!(
            atuin_data_dir(&xdg_home, &xdg_data_env),
            Some(xdg_data.join("atuin"))
        );
        let xdg_mounts =
            default_writable_carveouts_at(SandboxProfile::Hardened, &xdg_home, &xdg_data_env);
        assert!(xdg_data.join("atuin").is_dir());
        assert!(
            xdg_mounts
                .iter()
                .any(|mount| mount.dest == xdg_data.join("atuin").to_string_lossy())
        );

        let fresh_home = base.join("fresh-home");
        std::fs::create_dir_all(&fresh_home).unwrap();
        let fresh = fresh_home.join(".atuin/data");
        let mut omissions = Vec::new();
        let fresh_mount = approved_atuin_mount(&fresh, &fresh_home, true, &mut omissions).unwrap();
        assert!(Path::new(&fresh_mount.host).is_dir());
        assert_eq!(fresh_mount.dest, fresh.to_string_lossy());
        let untouched = home.join("doctor-missing-data");
        let report_env =
            |key: &str| (key == "ATUIN_DATA_DIR").then(|| untouched.as_os_str().to_owned());
        let _ = xdg_carveout_report_at(SandboxProfile::Hardened, &home, &report_env);
        assert!(
            !untouched.exists(),
            "reporting must not create selected data paths"
        );
    }

    #[test]
    #[cfg(unix)]
    fn sealed_atuin_store_is_private_per_worktree_and_local_only() {
        let td = private_tempdir();
        let base = td.path().canonicalize().unwrap();
        let state = base.join("state");
        let home = base.join("sealed-home");
        let worktree = base.join("repo/worktree");
        let mount = sealed_atuin_store_at(&state, &home, &worktree).unwrap();
        assert!(!mount.ro);
        assert_eq!(mount.dest, home.join(".atuin").to_string_lossy());
        assert!(!Path::new(&mount.host).join("data/history.db").exists());
        assert_eq!(
            std::fs::read_to_string(Path::new(&mount.host).join("config.toml")).unwrap(),
            "auto_sync = false\nupdate_check = false\n"
        );
        assert!(verified_private_atuin_mount_at(
            &state, &mount, &home, &worktree
        ));
        assert!(!verified_private_atuin_mount_at(
            &state,
            &mount,
            &home,
            &base.join("repo/other")
        ));
        let host_store = Mount {
            host: home.join(".atuin/data").to_string_lossy().into_owned(),
            dest: home.join(".atuin/data").to_string_lossy().into_owned(),
            ro: false,
            cache: false,
        };
        assert!(sealed_denies_mount(&host_store, &home));
        let other = sealed_atuin_store_at(&state, &home, &base.join("repo/other")).unwrap();
        assert_ne!(mount.host, other.host);
    }

    #[cfg(unix)]
    #[test]
    fn xdg_state_root_leaf_symlink_is_omitted() {
        use std::os::unix::fs::symlink;
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("home");
        let real = td.path().join("state-real");
        let alias = td.path().join("state-alias");
        std::fs::create_dir_all(real.join("bash")).unwrap();
        symlink(&real, &alias).unwrap();
        let env = |key: &str| match key {
            "XDG_STATE_HOME" => Some(alias.as_os_str().to_owned()),
            _ => None,
        };
        let mounts = default_writable_carveouts_at(SandboxProfile::Hardened, &home, &env);
        assert!(mounts.iter().all(|mount| !mount.dest.ends_with("/bash")));

        // `$HOME` reached through a link: trusted; the leaf mounts at its
        // namespace path from its canonical source.
        let real_home = td.path().join("real-home");
        let namespace_home = td.path().join("home-alias");
        std::fs::create_dir_all(real_home.join(".local/state/bash")).unwrap();
        symlink(&real_home, &namespace_home).unwrap();
        let no_overrides = |_key: &str| None;
        let alias_mounts =
            default_writable_carveouts_at(SandboxProfile::Hardened, &namespace_home, &no_overrides);
        let bash_dest = namespace_home
            .join(".local/state/bash")
            .to_string_lossy()
            .into_owned();
        assert!(
            alias_mounts.iter().any(|mount| mount.dest == bash_dest
                && Path::new(&mount.host)
                    == real_home.canonicalize().unwrap().join(".local/state/bash")),
            "{alias_mounts:?}"
        );
    }

    #[test]
    fn systemd_paths_are_refused_unless_plain_absolute_and_normalised() {
        for ok in ["/", "/wt/feat", "/wt/feat/", "/nix/store/x-a.b_c+d"] {
            assert_eq!(systemd_path_refusal(ok), None, "{ok}");
        }
        for bad in [
            "", "rel/path", "-/wt", "+/wt", "/a:b", "/a b", "/a\tb", "/a\nb", "/a\\b", "/a\"b",
            "/a'b", "/a%hb", "/a//b", "/a/./b", "/a/../b", "/a/..",
        ] {
            assert!(systemd_path_refusal(bad).is_some(), "{bad:?}");
        }
    }

    #[test]
    fn systemd_bind_property_encodes_plain_pairs_and_refuses_others() {
        assert_eq!(
            systemd_bind_property("BindPaths", "/a", "/b").as_deref(),
            Ok("BindPaths=/a:/b")
        );
        let err = systemd_bind_property("BindReadOnlyPaths", "/a:evil", "/b").unwrap_err();
        assert!(err.contains("/a:evil"), "{err}");
        assert!(systemd_bind_property("BindPaths", "/a", "/b c").is_err());
        assert_eq!(
            systemd_path_property("ReadWritePaths", "/w").as_deref(),
            Ok("ReadWritePaths=/w")
        );
        assert!(systemd_path_property("ReadWritePaths", "-/w").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn resolver_bind_dir_follows_the_symlink_chain_to_the_run_dir() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().canonicalize().unwrap();
        let run = root.join("run");
        let resolve = run.join("systemd").join("resolve");
        std::fs::create_dir_all(&resolve).unwrap();
        std::fs::write(resolve.join("stub-resolv.conf"), "nameserver 127.0.0.53\n").unwrap();
        let etc = root.join("etc");
        std::fs::create_dir_all(etc.join("static")).unwrap();
        std::os::unix::fs::symlink(
            resolve.join("stub-resolv.conf"),
            etc.join("static").join("resolv.conf"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            etc.join("static").join("resolv.conf"),
            etc.join("resolv.conf"),
        )
        .unwrap();
        let etc_s = etc.to_string_lossy().into_owned();
        assert_eq!(
            resolver_bind_dir(&etc.join("resolv.conf"), &run, &[etc_s.as_str()]),
            Some(resolve.clone())
        );
        // Already covered by a bound substrate path: nothing extra to bind.
        let resolve_s = resolve.to_string_lossy().into_owned();
        assert_eq!(
            resolver_bind_dir(&etc.join("resolv.conf"), &run, &[resolve_s.as_str()]),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolver_bind_dir_refuses_targets_outside_the_runtime_root() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().canonicalize().unwrap();
        let run = root.join("run");
        std::fs::create_dir_all(&run).unwrap();
        // A plain file under /etc (the non-resolved case): nothing to bind.
        let plain = root.join("resolv.conf");
        std::fs::write(&plain, "nameserver 1.1.1.1\n").unwrap();
        assert_eq!(resolver_bind_dir(&plain, &run, &[]), None);
        // A target directly in the runtime root would bind all of /run.
        let direct = run.join("resolv.conf");
        std::fs::write(&direct, "x").unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&direct, &link).unwrap();
        assert_eq!(resolver_bind_dir(&link, &run, &[]), None);
        // Dangling link: unresolvable, so refused.
        let dangling = root.join("dangling");
        std::os::unix::fs::symlink(run.join("gone").join("x"), &dangling).unwrap();
        assert_eq!(resolver_bind_dir(&dangling, &run, &[]), None);
        // Even though this is below /run, exposing a user session directory
        // would reveal sockets such as the session bus and agent credentials.
        let user_dir = run.join("user").join("1000");
        std::fs::create_dir_all(&user_dir).unwrap();
        let user_target = user_dir.join("resolv.conf");
        std::fs::write(&user_target, "x").unwrap();
        let user_link = root.join("user-link");
        std::os::unix::fs::symlink(&user_target, &user_link).unwrap();
        assert_eq!(resolver_bind_dir(&user_link, &run, &[]), None);
    }

    #[test]
    fn carveouts_are_rw_existing_paths_under_home() {
        // Every carve-out is a read-write, non-cache path (dir or file) that
        // exists — bwrap needs the mountpoint present to overmount it.
        // Entries are writable carves or (THE-2139) read-only exec-config
        // pins; either way the host path must exist for the mountpoint.
        let all = default_writable_carveouts(SandboxProfile::Hardened);
        for m in &all {
            let p = std::path::Path::new(&m.host);
            assert!(
                p.is_dir() || p.is_file(),
                "carve-out must be an existing dir or file: {}",
                m.host
            );
        }
    }

    #[cfg(unix)]
    /// Whether any carve of `home` for `profile` has a host path under `rel`.
    fn carves_rel(profile: SandboxProfile, home: &Path, rel: &str) -> bool {
        let no_env = |_: &str| None;
        let (mounts, _) = xdg_carveout_report_at(profile, home, &no_env);
        let target = home.join(rel);
        mounts
            .iter()
            .any(|m| Path::new(&m.host).starts_with(&target))
    }

    #[cfg(unix)]
    #[test]
    fn standard_keychain_not_writable() {
        let td = private_tempdir();
        let home = td.path().canonicalize().unwrap();
        std::fs::create_dir_all(home.join(".keychain")).unwrap();
        for profile in [
            SandboxProfile::Hardened,
            SandboxProfile::Sealed,
            SandboxProfile::SealedTunnel,
        ] {
            assert!(
                !carves_rel(profile, &home, ".keychain"),
                "~/.keychain must not be carved writable"
            );
        }
    }

    #[test]
    fn nix_client_cache_is_read_only_and_hook_caches_are_not_shared() {
        // Every auto cache is read-only (a writable one is a host-execution
        // plant); prek/pre-commit/sccache are private per-sandbox overmounts
        // made by the host crate, never shared from here.
        assert!(auto_cache_mounts().iter().all(|m| m.ro && m.cache));
        assert!(
            !auto_cache_mounts()
                .iter()
                .any(|m| m.host.ends_with("/.cache/prek")
                    || m.host.ends_with("/.cache/pre-commit")
                    || m.host.ends_with("/.cache/sccache"))
        );
        let home = std::env::var("HOME").unwrap_or_default();
        if home.is_empty() || !std::path::Path::new(&home).join(".cache/nix").is_dir() {
            return;
        }
        assert!(
            auto_cache_mounts()
                .iter()
                .any(|m| m.host.ends_with("/.cache/nix") && m.ro),
            "~/.cache/nix is executed by the host later, so it must be read-only"
        );
    }

    #[cfg(unix)]
    #[test]
    fn standard_claude_profiles_not_writable() {
        let td = private_tempdir();
        let home = td.path().canonicalize().unwrap();
        std::fs::create_dir_all(home.join(".claude-profiles/work")).unwrap();
        for profile in [
            SandboxProfile::Hardened,
            SandboxProfile::Sealed,
            SandboxProfile::SealedTunnel,
        ] {
            assert!(
                !carves_rel(profile, &home, ".claude-profiles"),
                "~/.claude-profiles must not be carved writable"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn claude_projects_still_writable_in_standard() {
        let td = private_tempdir();
        let home = td.path().canonicalize().unwrap();
        std::fs::create_dir_all(home.join(".claude/projects")).unwrap();
        assert!(carves_rel(
            SandboxProfile::Hardened,
            &home,
            ".claude/projects"
        ));
        assert!(!carves_rel(
            SandboxProfile::Sealed,
            &home,
            ".claude/projects"
        ));
    }

    #[test]
    fn claude_projects_carved_for_hardened_not_sealed() {
        // ~/.claude/projects is the SHARED base each HOME-swapped profile symlinks
        // its own projects/ into (cross-profile agent memory + transcripts). It
        // must be writable so those writes don't EROFS under the read-only $HOME —
        // but NOT for the sealed agent (which must stay out of the shared store).
        // Only meaningful when the dir exists on this host.
        let home = std::env::var("HOME").unwrap_or_default();
        // Symlinked carve paths are skipped (never followed), so only a
        // link-free dir on this host is expected to be carved.
        if home.is_empty()
            || !std::path::Path::new(&home)
                .join(".claude/projects")
                .is_dir()
            || !carve_path_is_link_free(&std::path::Path::new(&home).join(".claude/projects"))
        {
            return;
        }
        let has = |profile| {
            default_writable_carveouts(profile)
                .iter()
                .any(|m| m.host.ends_with("/.claude/projects") && !m.ro)
        };
        assert!(
            has(SandboxProfile::Hardened),
            "hardened profile should carve ~/.claude/projects writable"
        );
        assert!(
            !has(SandboxProfile::Sealed),
            "sealed agent profile must NOT carve ~/.claude/projects"
        );
        assert!(
            !has(SandboxProfile::SealedTunnel),
            "sealed-tunnel profile must NOT carve ~/.claude/projects"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_carve_paths_are_skipped_never_followed() {
        use std::os::unix::fs::symlink;

        let td = private_tempdir();
        let base = td.path().canonicalize().unwrap();
        let no_env = |_: &str| None;
        let secret = base.join("secret");
        let elsewhere = base.join("elsewhere");
        std::fs::create_dir_all(&secret).unwrap();
        std::fs::create_dir_all(elsewhere.join("projects")).unwrap();
        std::fs::create_dir_all(elsewhere.join("state/bash")).unwrap();
        let under = |mounts: &[Mount], root: &Path| {
            mounts.iter().any(|m| {
                Path::new(&m.host).starts_with(root) || Path::new(&m.dest).starts_with(root)
            })
        };

        // A normal, link-free carve is still bound read-write at its own path.
        let home = base.join("home");
        std::fs::create_dir_all(home.join("tmp")).unwrap();
        std::fs::create_dir_all(home.join(".local/state/zsh")).unwrap();
        let (mounts, _) = xdg_carveout_report_at(SandboxProfile::Hardened, &home, &no_env);
        let tmp = home.join("tmp").to_string_lossy().into_owned();
        assert!(
            mounts
                .iter()
                .any(|m| m.host == tmp && m.dest == tmp && !m.ro),
            "{mounts:?}"
        );
        let zsh = home.join(".local/state/zsh").to_string_lossy().into_owned();
        assert!(
            mounts
                .iter()
                .any(|m| m.host == zsh && m.dest == zsh && !m.ro),
            "{mounts:?}"
        );

        // Final-component link (`tmp -> secret`): skipped.
        let home = base.join("home-final");
        std::fs::create_dir_all(&home).unwrap();
        symlink(&secret, home.join("tmp")).unwrap();
        let (mounts, _) = xdg_carveout_report_at(SandboxProfile::Hardened, &home, &no_env);
        assert!(!under(&mounts, &secret), "{mounts:?}");
        assert!(!under(&mounts, &home.join("tmp")), "{mounts:?}");

        // Intermediate link (`.claude -> elsewhere`, real `projects` under it):
        // skipped, no mount for it at either path.
        let home = base.join("home-mid");
        std::fs::create_dir_all(&home).unwrap();
        symlink(&elsewhere, home.join(".claude")).unwrap();
        let (mounts, _) = xdg_carveout_report_at(SandboxProfile::Hardened, &home, &no_env);
        assert!(!under(&mounts, &elsewhere), "{mounts:?}");
        assert!(!under(&mounts, &home.join(".claude")), "{mounts:?}");

        // `.local -> elsewhere`: no XDG binds.
        let home = base.join("home-local");
        std::fs::create_dir_all(&home).unwrap();
        symlink(&elsewhere, home.join(".local")).unwrap();
        let (mounts, _) = xdg_carveout_report_at(SandboxProfile::Hardened, &home, &no_env);
        assert!(!under(&mounts, &elsewhere), "{mounts:?}");
        assert!(!under(&mounts, &home.join(".local")), "{mounts:?}");

        // `$HOME` reached through a system link (`alias -> real`, HOME =
        // `alias/home`, like `/home -> /var/home`): carves and XDG still bind.
        let real = base.join("real");
        let real_home = real.join("home");
        std::fs::create_dir_all(real_home.join("tmp")).unwrap();
        std::fs::create_dir_all(real_home.join(".claude/projects")).unwrap();
        std::fs::create_dir_all(real_home.join(".local/state/bash")).unwrap();
        let alias = base.join("alias");
        symlink(&real, &alias).unwrap();
        let home = alias.join("home");
        let (mounts, _) = xdg_carveout_report_at(SandboxProfile::Hardened, &home, &no_env);
        for rel in ["tmp", ".claude/projects", ".local/state/bash"] {
            let dest = home.join(rel).to_string_lossy().into_owned();
            assert!(
                mounts.iter().any(|m| m.dest == dest && !m.ro),
                "{rel}: {mounts:?}"
            );
        }

        // Within that aliased home, a planted `tmp -> secret` / `.local -> X`
        // is still skipped.
        let real_home = real.join("home-planted");
        std::fs::create_dir_all(&real_home).unwrap();
        symlink(&secret, real_home.join("tmp")).unwrap();
        symlink(&elsewhere, real_home.join(".local")).unwrap();
        let home = alias.join("home-planted");
        let (mounts, _) = xdg_carveout_report_at(SandboxProfile::Hardened, &home, &no_env);
        assert!(!under(&mounts, &secret), "{mounts:?}");
        assert!(!under(&mounts, &elsewhere), "{mounts:?}");
        assert!(!under(&mounts, &home.join("tmp")), "{mounts:?}");
        assert!(!under(&mounts, &home.join(".local")), "{mounts:?}");
    }

    #[test]
    fn history_files_carved_for_all_ro_profiles() {
        let home = std::env::var("HOME").unwrap_or_default();
        if home.is_empty() {
            return;
        }
        let hist = std::path::Path::new(&home).join(".zsh_history");
        // Only assert when the file exists (carve-outs skip absent paths) and
        // is reached link-free (symlinked carve paths are skipped).
        if !hist.is_file() || !carve_path_is_link_free(&hist) {
            return;
        }
        for profile in [
            SandboxProfile::Hardened,
            SandboxProfile::Sealed,
            SandboxProfile::SealedTunnel,
        ] {
            assert!(
                default_writable_carveouts(profile)
                    .iter()
                    .any(|m| m.host.ends_with("/.zsh_history") && !m.ro),
                "history file must be carved writable for every read-only-root profile"
            );
        }
    }

    #[test]
    fn agent_config_dir_carved_for_hardened_not_sealed() {
        // The launched coding-agent's config dir (`CLAUDE_CONFIG_DIR` here) must
        // be writable so its `SessionStart` hook can create `session-env` under a
        // read-only $HOME — but NOT for the sealed agent profile. A sibling
        // non-existent dir must never be carved (existence check refuses to
        // fabricate one). Mutates only `CLAUDE_CONFIG_DIR` (targeted, restored) —
        // no `HOME` churn, matching `bundle.rs`'s unmanaged-agent test.
        // Canonical: a symlinked config dir path is skipped, never carved.
        let base = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("tg-agentcfg-{}", crate::util::now()));
        let present = base.join("present");
        let absent = base.join("absent"); // deliberately not created
        std::fs::create_dir_all(present.join("todos")).unwrap();
        std::fs::write(present.join("settings.json"), b"{}").unwrap();
        let present_s = present.to_string_lossy().into_owned();
        let todos_s = present.join("todos").to_string_lossy().into_owned();
        let settings_s = present.join("settings.json").to_string_lossy().into_owned();
        let absent_s = absent.to_string_lossy().into_owned();
        let prev = std::env::var("CLAUDE_CONFIG_DIR").ok(); // best-effort: test: the saved env value may legitimately be unset

        // SAFETY: single-threaded test; `CLAUDE_CONFIG_DIR` is read only by
        // `account::effective_config_dir`, reached via `default_writable_carveouts`.
        unsafe { std::env::set_var("CLAUDE_CONFIG_DIR", &present_s) };
        let hardened = default_writable_carveouts(SandboxProfile::Hardened);
        let sealed = default_writable_carveouts(SandboxProfile::Sealed);
        let sealed_tunnel = default_writable_carveouts(SandboxProfile::SealedTunnel);
        unsafe { std::env::set_var("CLAUDE_CONFIG_DIR", &absent_s) };
        let hardened_absent = default_writable_carveouts(SandboxProfile::Hardened);

        unsafe {
            match prev {
                Some(v) => std::env::set_var("CLAUDE_CONFIG_DIR", v),
                None => std::env::remove_var("CLAUDE_CONFIG_DIR"),
            }
        }
        std::fs::remove_dir_all(&base).ok(); // best-effort: test cleanup: scratch removal must never fail the test

        assert!(
            hardened.iter().any(|m| m.host == todos_s && !m.ro),
            "hardened profile must carve the agent's runtime state writable"
        );
        // THE-2695: settings (and the dir as a whole) stay read-only.
        assert!(
            !hardened
                .iter()
                .any(|m| !m.ro && (m.host == present_s || m.host == settings_s)),
            "hardened profile must not carve the agent config dir or its settings writable"
        );
        // THE-2139: executable config is pinned read-only on top of the carve.
        assert!(
            hardened.iter().any(|m| m.host == settings_s && m.ro),
            "hardened profile must pin the agent settings read-only"
        );
        assert!(
            !sealed.iter().any(|m| m.host.starts_with(&present_s)),
            "sealed agent profile must NOT carve the host config dir writable"
        );
        assert!(
            !sealed_tunnel.iter().any(|m| m.host.starts_with(&present_s)),
            "sealed-tunnel profile must NOT carve the host config dir writable"
        );
        assert!(
            !hardened_absent
                .iter()
                .any(|m| m.host.starts_with(&absent_s)),
            "a non-existent config dir must never be carved"
        );
    }

    #[test]
    fn agent_runtime_state_paths_lists_only_existing_runtime_entries() {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["projects", "todos", "hooks", "plugins", "local"] {
            std::fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        for file in ["settings.json", "history.jsonl", ".credentials.json"] {
            std::fs::write(dir.path().join(file), b"{}").unwrap();
        }
        let names = |paths: Vec<PathBuf>| -> Vec<String> {
            paths
                .iter()
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        };
        let claude = names(agent_runtime_state_paths(
            "claude",
            ".credentials.json",
            dir.path(),
        ));
        assert_eq!(
            claude,
            vec!["projects", "todos", "history.jsonl", ".credentials.json"]
        );
        // An unknown provider gets only its login file; a missing one nothing.
        assert_eq!(
            names(agent_runtime_state_paths(
                "other",
                ".credentials.json",
                dir.path()
            )),
            vec![".credentials.json"]
        );
        assert!(agent_runtime_state_paths("other", "auth.json", dir.path()).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn agent_exec_config_paths_pin_existing_entries_and_report_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("settings.local.json"), b"{}").unwrap();
        std::fs::write(dir.path().join("settings.extra.json"), b"{}").unwrap();
        std::fs::create_dir(dir.path().join("hooks")).unwrap();
        std::os::unix::fs::symlink("settings.local.json", dir.path().join("settings.link.json"))
            .unwrap();

        let (pinned, unpinnable) = agent_exec_config_paths("claude", dir.path());
        assert!(pinned.contains(&dir.path().join("settings.local.json")));
        assert!(pinned.contains(&dir.path().join("settings.extra.json")));
        assert!(pinned.contains(&dir.path().join("hooks")));
        assert!(unpinnable.contains(&dir.path().join("settings.link.json")));
        assert!(!pinned.contains(&dir.path().join("settings.link.json")));
    }

    #[test]
    fn codex_shell_snapshots_carve_is_pinned_read_only() {
        // Codex sources `shell_snapshots/*.sh` before each command it runs on
        // the host. The directory is executable config, so the runtime-state
        // carve must not list it (a writable mount first would win over the
        // pin) and the exec-config pin must be read-only.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("shell_snapshots")).unwrap();
        std::fs::create_dir(dir.path().join("sessions")).unwrap();
        let snapshots = dir.path().join("shell_snapshots");
        let runtime = agent_runtime_state_paths("codex", "auth.json", dir.path());
        assert!(!runtime.contains(&snapshots), "{runtime:?}");
        assert!(
            runtime.contains(&dir.path().join("sessions")),
            "{runtime:?}"
        );
        let (pinned, _) = agent_exec_config_paths("codex", dir.path());
        assert!(pinned.contains(&snapshots), "{pinned:?}");
        let pins: Vec<Mount> = agent_exec_config_mounts("codex", dir.path())
            .into_iter()
            .filter(|m| Path::new(&m.host) == snapshots)
            .collect();
        assert_eq!(pins.len(), 1);
        assert!(pins[0].ro);
    }

    #[test]
    fn default_carveouts_keep_snapshot_dirs_read_only_beside_writable_state() {
        // Final default plan for both providers: each snapshot dir appears once,
        // read-only, while another runtime-state entry stays writable.
        let base = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("tg-snapcfg-{}", crate::util::now()));
        let claude = base.join("claude");
        let codex = base.join("codex");
        for (dir, snap, state) in [
            (&claude, "shell-snapshots", "todos"),
            (&codex, "shell_snapshots", "sessions"),
        ] {
            std::fs::create_dir_all(dir.join(snap)).unwrap();
            std::fs::create_dir_all(dir.join(state)).unwrap();
        }
        let prev_claude = std::env::var("CLAUDE_CONFIG_DIR").ok(); // best-effort: test: the saved env value may legitimately be unset
        let prev_codex = std::env::var("CODEX_HOME").ok(); // best-effort: test: the saved env value may legitimately be unset
        // SAFETY: single-threaded test; both variables are read only by
        // `account::effective_config_dir`, reached via `default_writable_carveouts`.
        unsafe {
            std::env::set_var("CLAUDE_CONFIG_DIR", &claude);
            std::env::set_var("CODEX_HOME", &codex);
        }
        let plan = default_writable_carveouts(SandboxProfile::Hardened);
        unsafe {
            match prev_claude {
                Some(v) => std::env::set_var("CLAUDE_CONFIG_DIR", v),
                None => std::env::remove_var("CLAUDE_CONFIG_DIR"),
            }
            match prev_codex {
                Some(v) => std::env::set_var("CODEX_HOME", v),
                None => std::env::remove_var("CODEX_HOME"),
            }
        }
        std::fs::remove_dir_all(&base).ok(); // best-effort: test cleanup: scratch removal must never fail the test

        for (dir, snap, state) in [
            (&claude, "shell-snapshots", "todos"),
            (&codex, "shell_snapshots", "sessions"),
        ] {
            let snap = dir.join(snap).to_string_lossy().into_owned();
            let state = dir.join(state).to_string_lossy().into_owned();
            let on_snap: Vec<&Mount> = plan.iter().filter(|m| m.dest == snap).collect();
            assert_eq!(on_snap.len(), 1, "{snap}: {on_snap:?}");
            assert!(on_snap[0].ro, "{snap} must be read-only");
            assert!(
                plan.iter().any(|m| m.dest == state && !m.ro),
                "{state} must stay writable"
            );
        }
    }

    #[test]
    fn every_snapshot_runtime_carve_has_a_read_only_pin() {
        // Snapshot dirs hold scripts the host agent sources; any provider that
        // carves one writable must also list it as executable config.
        for (provider, names) in [
            ("claude", CLAUDE_RUNTIME_STATE),
            ("codex", CODEX_RUNTIME_STATE),
        ] {
            for name in names.iter().filter(|name| name.contains("snapshot")) {
                assert!(
                    agent_exec_config_entries(provider)
                        .iter()
                        .any(|entry| entry.path == *name
                            && entry.kind == AgentExecConfigKind::Directory),
                    "{provider}: {name} is carved writable but never pinned read-only"
                );
            }
        }
    }

    #[test]
    fn agent_exec_config_placeholder_contents_match_file_formats() {
        let entry = |provider, name| {
            AGENT_EXEC_CONFIG
                .iter()
                .find(|(id, _)| *id == provider)
                .and_then(|(_, entries)| entries.iter().find(|entry| entry.path == name))
                .and_then(|entry| entry.placeholder)
                .unwrap()
        };
        for name in [
            "settings.json",
            "settings.local.json",
            ".mcp.json",
            ".claude.json",
        ] {
            let _: serde_json::Value = serde_json::from_str(entry("claude", name)).unwrap();
        }
        let _: toml::Value = toml::from_str(entry("codex", "config.toml")).unwrap();
        assert_eq!(entry("claude", "CLAUDE.md"), "");
        assert_eq!(entry("codex", "AGENTS.md"), "");
    }

    #[test]
    fn ro_home_flag_controls_home_writability() {
        // Hermetic: the home is passed explicitly. Reading `$HOME` here raced with other
        // tests that mutate it in the shared-process libtest harness (llvm-cov), while
        // nextest's process-per-test hid the race.
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_string_lossy().into_owned();
        let ro = host_toolchain_mounts_at_home(&home, Some(true));
        let rw = host_toolchain_mounts_at_home(&home, Some(false));
        let home_mount = |ms: &[Mount]| ms.iter().find(|m| m.host == home).map(|m| m.ro);
        assert_eq!(
            home_mount(&ro),
            Some(true),
            "read-only profile must bind $HOME read-only"
        );
        assert_eq!(
            home_mount(&rw),
            Some(false),
            "open profile must bind $HOME read-write"
        );
    }

    #[test]
    fn keep_cfg_mount_rw_dir_overmounts_ro_parent() {
        let home = Mount {
            host: "/home/u".into(),
            dest: "/home/u".into(),
            ro: true,
            cache: false,
        };
        let existing = std::slice::from_ref(&home);
        // An entry at the exact same path as an existing mount → dropped.
        let tmp = Mount {
            host: "/home/u".into(),
            dest: "/home/u".into(),
            ro: false,
            cache: false,
        };
        assert!(!keep_cfg_mount(existing, &tmp));
        // A path not covered by any existing mount → kept.
        let elsewhere = Mount {
            host: "/opt/thing".into(),
            dest: "/opt/thing".into(),
            ro: false,
            cache: false,
        };
        assert!(keep_cfg_mount(existing, &elsewhere));
    }

    #[test]
    fn keep_cfg_mount_trailing_slash_is_an_exact_duplicate() {
        // `[sandbox] mounts = ["~/"]` expands to `$HOME/`; it names the same
        // directory as the read-only `$HOME` mount and must be dropped like
        // `"~"`, not kept as a read-write overmount of the whole home.
        let td = tempfile::tempdir().unwrap();
        let home = td.path().to_string_lossy().into_owned();
        let existing = [Mount {
            host: home.clone(),
            dest: home.clone(),
            ro: true,
            cache: false,
        }];
        let slashed = Mount {
            host: format!("{home}/"),
            dest: format!("{home}/"),
            ro: false,
            cache: false,
        };
        assert!(!keep_cfg_mount(&existing, &slashed));
        // And the reverse spelling: existing mount with the slash.
        let existing_slashed = [Mount {
            host: format!("{home}/"),
            dest: format!("{home}/"),
            ro: true,
            cache: false,
        }];
        let plain = Mount {
            host: home.clone(),
            dest: home,
            ro: false,
            cache: false,
        };
        assert!(!keep_cfg_mount(&existing_slashed, &plain));
    }

    #[test]
    fn keep_cfg_mount_keeps_explicit_remap_of_ro_home() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().to_string_lossy().into_owned();
        let existing = [Mount {
            host: home.clone(),
            dest: home.clone(),
            ro: true,
            cache: false,
        }];
        let remap = Mount {
            host: format!("{home}/"),
            dest: "/tmp/host-home".into(),
            ro: false,
            cache: false,
        };
        assert!(keep_cfg_mount(&existing, &remap));
    }

    #[test]
    fn keep_cfg_mount_keeps_read_only_remap_of_path_under_ro_home() {
        // `~/data:/data:ro` names a source inside the read-only `$HOME` bind,
        // but the guest only sees it at `/home/u/data`; `/data` must still be
        // bound or the requested destination is missing.
        let existing = [Mount {
            host: "/home/u".into(),
            dest: "/home/u".into(),
            ro: true,
            cache: false,
        }];
        let remap = Mount {
            host: "/home/u/data".into(),
            dest: "/data".into(),
            ro: true,
            cache: false,
        };
        assert!(keep_cfg_mount(&existing, &remap));
        // The path-preserving spelling is still covered by the `$HOME` bind.
        let same_path = Mount {
            host: "/home/u/data".into(),
            dest: "/home/u/data".into(),
            ro: true,
            cache: false,
        };
        assert!(!keep_cfg_mount(&existing, &same_path));
    }

    #[test]
    fn keep_cfg_mount_drops_remap_to_missing_destination_under_ro_home() {
        // An explicit remap retained by the covered-source rule must still be
        // mountable: bwrap cannot create a missing destination inside the
        // read-only `$HOME` bind.
        let td = tempfile::tempdir().unwrap();
        let home = td.path().to_string_lossy().into_owned();
        let data = td.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let existing = [Mount {
            host: home.clone(),
            dest: home.clone(),
            ro: true,
            cache: false,
        }];
        let remap = Mount {
            host: data.to_string_lossy().into_owned(),
            dest: td.path().join("alias").to_string_lossy().into_owned(),
            ro: true,
            cache: false,
        };
        assert!(!keep_cfg_mount(&existing, &remap));
        // Once the destination exists inside the read-only bind, the remap is
        // available and retained.
        std::fs::create_dir_all(td.path().join("alias")).unwrap();
        assert!(keep_cfg_mount(&existing, &remap));
    }

    #[test]
    fn keep_cfg_mount_rw_file_overmounts_ro_parent() {
        // A read-write *existing file* strictly under a read-only parent is kept
        // (bwrap overmounts the existing inode). Use a real file under a
        // synthetic ro parent so the test doesn't couple to $HOME.
        let hostname = "/etc/hostname";
        if !std::path::Path::new(hostname).is_file() {
            return; // portability guard
        }
        let etc = Mount {
            host: "/etc".into(),
            dest: "/etc".into(),
            ro: true,
            cache: false,
        };
        let existing = std::slice::from_ref(&etc);
        let hist = Mount {
            host: hostname.into(),
            dest: hostname.into(),
            ro: false,
            cache: false,
        };
        assert!(
            keep_cfg_mount(existing, &hist),
            "a rw existing file under a ro parent must overmount it"
        );
        // A non-existent file mountpoint under the ro parent → dropped.
        let ghost = Mount {
            host: "/etc/tg-nonexistent-xyz".into(),
            dest: "/etc/tg-nonexistent-xyz".into(),
            ro: false,
            cache: false,
        };
        assert!(!keep_cfg_mount(existing, &ghost));
    }

    #[test]
    fn rw_suffix_is_same_path_writable() {
        let mount = parse_mount("~/.gnupg:rw");
        let expected = crate::util::expand_tilde("~/.gnupg");
        assert_eq!(mount.host, expected);
        assert_eq!(mount.dest, expected);
        assert!(!mount.ro);
    }

    #[test]
    fn checked_mount_host_expands_against_the_given_home() {
        // The diagnostic form validates against `home`; the path it returns
        // must be expanded against that same home, not the process `$HOME`.
        let td = tempfile::tempdir().unwrap();
        let home = td.path();
        assert_ne!(home, crate::util::home().as_path());
        assert_eq!(
            checked_mount_host("~/.gnupg:ro", home),
            Some(home.join(".gnupg"))
        );
        assert_eq!(
            checked_mount_host("~/src:~/work:rw", home),
            Some(home.join("src"))
        );
        assert_eq!(checked_mount_host("relative/path", home), None);
    }

    #[test]
    fn three_field_rw_suffix() {
        let mount = parse_mount("/a:/b:rw");
        assert_eq!(mount.host, "/a");
        assert_eq!(mount.dest, "/b");
        assert!(!mount.ro);
    }

    #[test]
    fn checked_rejects_malformed() {
        let cases = [
            ("", "empty"),
            ("  ", "empty"),
            ("/a::ro", "empty-segment"),
            ("/a:rel", "relative-dest"),
            ("/a:rel:ro", "relative-dest"),
            ("/a:/b:bogus", "unknown-suffix"),
            ("/a:/b:rw:x", "too-many-fields"),
            ("rel:/b", "relative-host"),
        ];
        for (spec, expected) in cases {
            let error = parse_mount_checked(spec).expect_err(spec);
            let kind = match error {
                MountSpecError::Empty => "empty",
                MountSpecError::EmptySegment => "empty-segment",
                MountSpecError::TooManyFields => "too-many-fields",
                MountSpecError::UnknownSuffix(ref token) => {
                    assert_eq!(token, "bogus");
                    "unknown-suffix"
                }
                MountSpecError::RelativeHost(ref token) => {
                    assert_eq!(token, "rel");
                    "relative-host"
                }
                MountSpecError::RelativeDest(ref token) => {
                    assert!(token == "rel");
                    "relative-dest"
                }
            };
            assert_eq!(kind, expected, "{spec}");
            let message = error.to_string();
            assert!(
                message.contains("host"),
                "missing accepted forms: {message}"
            );
            if spec.contains("bogus") || spec.contains("rel") {
                assert!(message.contains(if spec.contains("bogus") {
                    "bogus"
                } else {
                    "rel"
                }));
            }
        }
    }

    #[test]
    fn checked_accepts_every_documented_form() {
        for spec in [
            "/a",
            "/a:ro",
            "/a:rw",
            "/a:/b",
            "/a:/b:ro",
            "/a:/b:rw",
            "/a:/b:cache",
            "~/x:~/y:ro",
        ] {
            assert_eq!(
                parse_mount_checked(spec).unwrap(),
                parse_mount(spec),
                "{spec}"
            );
        }
    }

    #[test]
    fn default_mounts_parse_cleanly_and_carry_no_gpg() {
        for spec in crate::config::SandboxConfig::default().mounts {
            assert!(!spec.contains(".gnupg"), "{spec}");
            let mount = parse_mount_checked(&spec).unwrap();
            assert!(
                Path::new(&mount.dest).is_absolute(),
                "{spec}: {}",
                mount.dest
            );
            assert!(
                mount.dest != "rw" && mount.dest != "/rw",
                "{spec}: {}",
                mount.dest
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn sealed_deny_covers_default_git_configuration_mounts() {
        let home = private_tempdir();
        for rel in [".gitconfig", ".config/git/config"] {
            let path = home.path().join(rel);
            let mount = Mount {
                host: path.to_string_lossy().into_owned(),
                dest: path.to_string_lossy().into_owned(),
                ro: true,
                cache: false,
            };
            assert!(sealed_denies_mount(&mount, home.path()), "{rel}");
            assert!(
                !sealed_mount_still_ok(&mount, home.path(), Path::new("")),
                "{rel}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn sealed_deny_normalizes_missing_destination_parent_components() {
        let home = private_tempdir();
        let destination = home.path().join("missing/../.ssh");
        let mount = Mount {
            host: "/srv/x".into(),
            dest: destination.to_string_lossy().into_owned(),
            ro: true,
            cache: false,
        };
        assert!(sealed_denies_mount(&mount, home.path()));
        assert!(!sealed_mount_still_ok(&mount, home.path(), Path::new("")));
    }

    #[cfg(unix)]
    #[test]
    fn sealed_deny_resolves_symlinked_missing_destination_parent_components() {
        use std::os::unix::fs::symlink;

        let home = private_tempdir();
        std::fs::create_dir(home.path().join(".ssh")).unwrap();
        symlink(home.path(), home.path().join("alias")).unwrap();
        let destination = home.path().join("alias/missing/../.ssh");
        let mount = Mount {
            host: "/srv/x".into(),
            dest: destination.to_string_lossy().into_owned(),
            ro: true,
            cache: false,
        };
        assert!(sealed_denies_mount(&mount, home.path()));
        assert!(!sealed_mount_still_ok(&mount, home.path(), Path::new("")));
    }

    #[cfg(unix)]
    #[test]
    fn sealed_dropped_skips_malformed() {
        let home = private_tempdir();
        let malformed_denied_host = format!("{}:relative", home.path().join(".ssh").display());
        let specs = [malformed_denied_host];
        assert!(sealed_dropped_cfg_mounts(&specs, home.path()).is_empty());
    }

    #[test]
    fn sealed_view_admits_only_the_current_worktrees_linear_handoff_mount() {
        use sha2::Digest;

        let first = tempfile::tempdir().expect("first worktree");
        let second = tempfile::tempdir().expect("second worktree");
        let first_root = first.path().canonicalize().expect("canonical worktree");
        let first_hash = {
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt;
                crate::util::hex_lower(sha2::Sha256::digest(first_root.as_os_str().as_bytes()))
            }
            #[cfg(not(unix))]
            {
                crate::util::hex_lower(sha2::Sha256::digest(
                    first_root.to_string_lossy().as_bytes().to_vec(),
                ))
            }
        };
        let path = absolute_state_home()
            .join("thegn/worktrees")
            .join(first_hash)
            .join("pipeline/THE-3117")
            .to_string_lossy()
            .into_owned();
        std::fs::create_dir_all(&path).expect("host-provisioned handoff");
        let handoff = Mount {
            host: path.clone(),
            dest: path.clone(),
            ro: false,
            cache: false,
        };

        assert!(sealed_mount_still_ok_for_worktree(
            &handoff,
            Path::new("/home/test"),
            &first_root,
            true,
        ));
        assert!(!sealed_mount_still_ok_for_worktree(
            &handoff,
            Path::new("/home/test"),
            second.path(),
            true,
        ));
        #[cfg(unix)]
        {
            let alias = Path::new(&path).join("other-worktree");
            std::os::unix::fs::symlink(second.path(), &alias).expect("handoff symlink");
            assert!(!sealed_mount_still_ok_for_worktree(
                &handoff,
                Path::new("/home/test"),
                &first_root,
                true,
            ));
        }
        assert!(!sealed_mount_still_ok_for_worktree(
            &Mount {
                dest: format!("{path}/nested"),
                ..handoff
            },
            Path::new("/home/test"),
            first.path(),
            true,
        ));
    }

    #[cfg(unix)]
    #[test]
    fn sealed_denies_mount_resolves_the_deny_list_once() {
        // Each deny-list build reads and parses the Atuin config; one mount
        // check (two paths x two spellings) must build it once, not per spelling.
        let home = private_tempdir();
        let mount = Mount {
            host: "/srv/data".into(),
            dest: "/srv/view".into(),
            ro: true,
            cache: false,
        };
        let before = deny_entries_builds();
        assert!(!sealed_denies_mount(&mount, home.path()));
        assert_eq!(deny_entries_builds() - before, 1);
    }

    #[cfg(unix)]
    #[test]
    fn sealed_home_allowlist_resolves_the_deny_list_once() {
        // The allowlist used to rebuild the deny list (and reread /etc/passwd)
        // for every present dotfile.
        let home = private_tempdir();
        for rel in [".zshrc", ".bashrc", ".profile"] {
            std::fs::write(home.path().join(rel), "").unwrap();
        }
        let before = deny_entries_builds();
        let allowlist = sealed_home_allowlist(home.path());
        assert_eq!(allowlist.len(), 3, "{allowlist:?}");
        assert_eq!(deny_entries_builds() - before, 1);
    }

    #[cfg(unix)]
    #[test]
    fn sealed_home_allowlist_skips_the_deny_list_without_regular_files() {
        // No allowlist file exists (or the path is not a regular file), so
        // there is no target to judge and no deny-list build at all.
        let home = private_tempdir();
        let before = deny_entries_builds();
        assert!(sealed_home_allowlist(home.path()).is_empty());
        std::fs::create_dir(home.path().join(".zshrc")).unwrap();
        assert!(sealed_home_allowlist(home.path()).is_empty());
        assert_eq!(deny_entries_builds() - before, 0);
    }

    #[test]
    fn scoped_issue_handoff_mount_resolves_the_deny_list_once() {
        use sha2::Digest;

        let _state = crate::testenv::IsolatedState::new();
        let worktree = tempfile::tempdir().expect("worktree");
        let root = worktree.path().canonicalize().expect("canonical worktree");
        #[cfg(unix)]
        let root_bytes = {
            use std::os::unix::ffi::OsStrExt;
            root.as_os_str().as_bytes().to_vec()
        };
        #[cfg(not(unix))]
        let root_bytes = root.to_string_lossy().into_owned().into_bytes();
        let path = absolute_state_home()
            .join("thegn/worktrees")
            .join(crate::util::hex_lower(sha2::Sha256::digest(root_bytes)))
            .join("pipeline/THE-9301")
            .to_string_lossy()
            .into_owned();
        std::fs::create_dir_all(&path).expect("host-provisioned handoff");
        let handoff = Mount {
            host: path.clone(),
            dest: path,
            ro: false,
            cache: false,
        };
        let before = deny_entries_builds();
        assert!(scoped_issue_handoff_mount(
            &handoff,
            Path::new("/home/test"),
            &root
        ));
        assert_eq!(deny_entries_builds() - before, 1);
    }
}
