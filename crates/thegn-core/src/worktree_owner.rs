//! Which thegn instance owns a linked worktree.
//!
//! Two instances (stable and dev, or two profiles) can open the same
//! repository, each with its own database. The instance that creates a
//! worktree records itself in that worktree's Git admin directory
//! (`<common dir>/worktrees/<id>/thegn-instance`). Every path that removes or
//! adopts a worktree reads the marker back and leaves another instance's
//! worktree and branch alone.
//!
//! The marker lives in the admin directory rather than in
//! `git config --worktree`, because the latter needs
//! `extensions.worktreeConfig` switched on for the whole repository. Git
//! deletes the admin directory with the registration and keeps it across
//! `git worktree move`, so the marker can neither go stale nor dirty the tree.
//!
//! An instance is identified by its state directory: that is where its
//! database lives, so two processes share an owner exactly when they share a
//! registry. A worktree with no marker (made by Git or by an older thegn) is
//! unowned and behaves as before; `thegn wt claim` stamps those.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{channel::Channel, fsperm, instance, util};

const MARKER: &str = "thegn-instance";
const MAX_MARKER_BYTES: u64 = 16 * 1024;
const MAX_GIT_POINTER_BYTES: u64 = 64 * 1024;

/// The instance recorded as a worktree's owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceOwner {
    /// Short name for messages (`stable`, `dev`, `dev:<profile>`).
    pub label: String,
    /// The instance's resolved state directory: its identity.
    pub state_dir: String,
}

impl InstanceOwner {
    /// The instance this process belongs to.
    pub fn current() -> Self {
        let state_home = util::xdg_state_home();
        let dev = instance::is_dev_state(&util::home(), &state_home)
            || std::env::var("THEGN_CHANNEL")
                .ok()
                .and_then(|value| Channel::parse(&value))
                == Some(Channel::Dev);
        let mut label = if dev { "dev" } else { "stable" }.to_owned();
        if let Ok(profile) = std::env::var("THEGN_PROFILE")
            && !matches!(profile.trim(), "" | "default")
        {
            label = format!("{label}:{}", profile.trim());
        }
        Self {
            label,
            state_dir: crate::sandbox_runtime_escape::canonical_or_normalized(
                &state_home.join("thegn"),
            )
            .to_string_lossy()
            .into_owned(),
        }
    }

    fn same_instance(&self, other: &Self) -> bool {
        self.state_dir == other.state_dir
    }
}

impl std::fmt::Display for InstanceOwner {
    /// The marker is a file other processes can write: never print its control
    /// characters.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let clean = |text: &str| -> String {
            text.chars()
                .filter(|character| !character.is_control())
                .take(512)
                .collect()
        };
        write!(
            f,
            "{} (state {})",
            clean(&self.label),
            clean(&self.state_dir)
        )
    }
}

/// What a worktree's marker says, relative to one instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ownership {
    /// No marker: made by Git or by a thegn that did not record owners.
    Unowned,
    Ours,
    Other(InstanceOwner),
    /// A marker exists but cannot be read. Treated as another instance's.
    Unreadable(String),
}

impl Ownership {
    /// Why this instance must leave the worktree alone, if it must.
    pub fn refusal(&self) -> Option<String> {
        match self {
            Self::Unowned | Self::Ours => None,
            Self::Other(owner) => Some(format!("owned by {owner}")),
            Self::Unreadable(why) => Some(format!("owner marker is unreadable: {why}")),
        }
    }
}

/// Result of [`claim`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claim {
    Stamped,
    AlreadyOurs,
    /// Left alone; holds the reason.
    Refused(String),
}

/// Who owns the worktree at `path`, as seen by this process's instance.
pub fn ownership(root: &Path, path: &Path) -> Ownership {
    ownership_for(root, path, &InstanceOwner::current())
}

/// Who owns the worktree at `path`, as seen by `viewer`.
pub fn ownership_for(root: &Path, path: &Path, viewer: &InstanceOwner) -> Ownership {
    match crate::worktree::inspect_registered(root, path) {
        Ok(identity) => read_marker(identity.admin_dir().as_path(), viewer),
        // Something here claims to be a checkout, or the repository lists it,
        // yet the two do not verify: fail closed.
        Err(error) if path.exists() => match registered_admin(root, path) {
            Ok(None) if !has_git_entry(path) => Ownership::Unowned,
            Ok(_) => Ownership::Unreadable(format!(
                "could not verify the worktree registration against {}: {error}",
                root.display()
            )),
            Err(why) => Ownership::Unreadable(why),
        },
        Err(_) => match registered_admin(root, path) {
            Ok(Some(admin)) => read_marker(&admin, viewer),
            // Neither a folder nor a registration: nothing to own.
            Ok(None) => Ownership::Unowned,
            Err(why) => Ownership::Unreadable(why),
        },
    }
}

/// Whether `path` holds a `.git` entry of any kind. One that cannot be
/// checked counts as present.
fn has_git_entry(path: &Path) -> bool {
    !matches!(
        std::fs::symlink_metadata(path.join(".git")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

/// Why this instance must not remove or adopt the worktree at `path`.
pub fn refusal(root: &Path, path: &Path) -> Option<String> {
    ownership(root, path).refusal()
}

/// Record `owner` in a worktree's Git admin directory.
pub fn stamp_admin_dir(admin: &Path, owner: &InstanceOwner) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(owner).map_err(std::io::Error::other)?;
    fsperm::open_rooted_dir(admin)?.publish_owner_only_file(MARKER.as_ref(), &bytes)
}

/// Make `owner` the owner of the linked worktree at `path`. A worktree that
/// another instance owns is left alone unless `take_over` is set.
pub fn claim(
    root: &Path,
    path: &Path,
    owner: &InstanceOwner,
    take_over: bool,
) -> Result<Claim, String> {
    let _lock = crate::worktree::acquire_mutation_lock(root)
        .map_err(|error| format!("could not take the repository mutation lock: {error}"))?;
    let admin = match crate::worktree::inspect_registered(root, path) {
        Ok(identity) if identity.common_dir() == identity.admin_dir() => {
            return Err(format!("{} is not a linked worktree", path.display()));
        }
        Ok(identity) => identity.admin_dir().as_path().to_path_buf(),
        Err(error) if path.exists() => {
            return Err(format!("could not verify worktree registration: {error}"));
        }
        // The folder is gone (deleted, or its disk is not mounted) but Git
        // still lists it: the registration can change hands.
        Err(error) => registered_admin(root, path)?
            .ok_or_else(|| format!("could not verify worktree registration: {error}"))?,
    };
    let current = read_marker(&admin, owner);
    if current == Ownership::Ours {
        return Ok(Claim::AlreadyOurs);
    }
    if let Some(reason) = current.refusal()
        && !take_over
    {
        return Ok(Claim::Refused(reason));
    }
    stamp_admin_dir(&admin, owner).map_err(|error| {
        format!(
            "could not record the owner in {}: {error}",
            admin.join(MARKER).display()
        )
    })?;
    Ok(Claim::Stamped)
}

fn read_marker(admin: &Path, viewer: &InstanceOwner) -> Ownership {
    let read = || -> std::io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        fsperm::open_regular_file_nofollow(&admin.join(MARKER))?
            .take(MAX_MARKER_BYTES + 1)
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    match read() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ownership::Unowned,
        Err(error) => Ownership::Unreadable(error.to_string()),
        Ok(bytes) if bytes.len() as u64 > MAX_MARKER_BYTES => {
            Ownership::Unreadable("file is too large".into())
        }
        Ok(bytes) => match serde_json::from_slice::<InstanceOwner>(&bytes) {
            Ok(owner) if owner.same_instance(viewer) => Ownership::Ours,
            Ok(owner) => Ownership::Other(owner),
            Err(_) => Ownership::Unreadable("malformed contents".into()),
        },
    }
}

/// The admin directory that the repository's own list gives for `path`,
/// whether or not the folder is still there. `Err` when the list cannot be
/// read, which must never pass for "not registered".
fn registered_admin(root: &Path, path: &Path) -> Result<Option<PathBuf>, String> {
    let list = util::git_common_dir(root).join("worktrees");
    let unreadable = |error: std::io::Error| {
        format!(
            "could not read the worktree list {}: {error}",
            list.display()
        )
    };
    let admins = match std::fs::read_dir(&list) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        entries => entries
            .and_then(|entries| {
                entries
                    .map(|entry| Ok(entry?.path()))
                    .collect::<std::io::Result<Vec<_>>>()
            })
            .map_err(unreadable)?,
    };
    if admins.is_empty() {
        return Ok(None);
    }
    let resolved = crate::sandbox_runtime_escape::canonical_or_normalized(path);
    let expected_common = crate::repo::canonical_common_dir(root).map_err(|error| {
        format!(
            "could not verify the repository {}: {error}",
            root.display()
        )
    })?;
    Ok(admins.into_iter().find(|admin| {
        admin_common_dir(admin).as_deref() == Some(expected_common.as_path())
            && checkout_pointer(admin)
                .as_deref()
                .and_then(Path::parent)
                .is_some_and(|checkout| {
                    checkout == path
                        || crate::sandbox_runtime_escape::canonical_or_normalized(checkout)
                            == resolved
                })
    }))
}

fn admin_entries(root: &Path) -> impl Iterator<Item = PathBuf> {
    std::fs::read_dir(util::git_common_dir(root).join("worktrees"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
}

/// The checkout's `.git` path that an admin directory points back to.
fn checkout_pointer(admin: &Path) -> Option<PathBuf> {
    let bytes = read_native_pointer(&admin.join("gitdir"))?;
    let target = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    let target = target.strip_suffix(b"\r").unwrap_or(target);
    // `join` keeps an absolute target and resolves a relative one.
    if target.is_empty() {
        return None;
    }
    let target = util::path_from_git_bytes(target)?;
    Some(if target.is_absolute() {
        target
    } else {
        admin.join(target)
    })
}

fn admin_common_dir(admin: &Path) -> Option<PathBuf> {
    let bytes = read_native_pointer(&admin.join("commondir"))?;
    let target = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    let target = target.strip_suffix(b"\r").unwrap_or(target);
    if target.is_empty() {
        return None;
    }
    let target = util::path_from_git_bytes(target)?;
    let common = if target.is_absolute() {
        target
    } else {
        admin.join(target)
    };
    std::fs::canonicalize(common).ok()
}

fn read_native_pointer(path: &Path) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    fsperm::open_regular_file_nofollow(path)
        .ok()?
        .take(MAX_GIT_POINTER_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_GIT_POINTER_BYTES).then_some(bytes)
}

/// Git locks held on other instances' missing worktrees while this instance
/// runs `git worktree prune`, which otherwise drops every registration whose
/// folder is gone (an unmounted disk is enough). Dropping it unlocks them.
pub(crate) struct ForeignRegistrations {
    locks: Vec<PathBuf>,
    _mutation: Option<util::GitLock>,
}

impl ForeignRegistrations {
    pub(crate) fn protect(root: &Path) -> Result<Self, String> {
        let viewer = InstanceOwner::current();
        let mut held = Self {
            locks: Vec::new(),
            _mutation: Some(
                crate::worktree::acquire_mutation_lock(root).map_err(|error| {
                    format!("could not take the repository mutation lock: {error}")
                })?,
            ),
        };
        for admin in admin_entries(root) {
            let owner = match read_marker(&admin, &viewer) {
                Ownership::Other(owner) => owner,
                Ownership::Unreadable(reason) => {
                    return Err(format!(
                        "could not safely prune registration {}: owner marker is unreadable: {reason}",
                        admin.display()
                    ));
                }
                Ownership::Ours | Ownership::Unowned => continue,
            };
            let lock = admin.join("locked");
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock)
            {
                Ok(mut file) => {
                    writeln!(file, "thegn prune protection: {owner}").map_err(|error| {
                        if let Err(cleanup) = std::fs::remove_file(&lock) {
                            tracing::debug!(%cleanup, lock = %lock.display(), "failed to clean incomplete prune protection lock");
                        }
                        format!("could not record protected registration owner: {error}")
                    })?;
                    held.locks.push(lock);
                    tracing::info!(
                        target: "thegn::worktree",
                        path = %admin.display(),
                        owner = %owner,
                        "protecting foreign worktree registration during prune"
                    );
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let existing = std::fs::read_to_string(&lock).unwrap_or_default();
                    if existing.starts_with("thegn prune protection: ") {
                        std::fs::remove_file(&lock).map_err(|error| {
                            format!(
                                "could not recover stale prune protection at {}: {error}",
                                lock.display()
                            )
                        })?;
                        let mut file = std::fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(&lock)
                            .map_err(|error| {
                                format!(
                                    "could not recover prune protection at {}: {error}",
                                    lock.display()
                                )
                            })?;
                        writeln!(file, "thegn prune protection: {owner}").map_err(|error| {
                            if let Err(cleanup) = std::fs::remove_file(&lock) {
                                tracing::debug!(%cleanup, lock = %lock.display(), "failed to clean incomplete prune protection lock");
                            }
                            format!("could not record protected registration owner: {error}")
                        })?;
                        held.locks.push(lock);
                        tracing::info!(target: "thegn::worktree", path = %admin.display(), owner = %owner, "recovered stale prune protection");
                    }
                }
                Err(error) => {
                    return Err(format!(
                        "could not protect another instance's worktree registration at {}: {error}",
                        admin.display()
                    ));
                }
            }
        }
        Ok(held)
    }
}

impl Drop for ForeignRegistrations {
    fn drop(&mut self) {
        for lock in &self.locks {
            if let Err(error) = std::fs::remove_file(lock) {
                tracing::warn!(
                    target: "thegn::worktree",
                    lock = %lock.display(),
                    %error,
                    "could not release a temporary worktree lock; run `git worktree unlock`"
                );
            }
        }
    }
}

#[cfg(test)]
#[path = "worktree_owner_tests.rs"]
mod tests;
