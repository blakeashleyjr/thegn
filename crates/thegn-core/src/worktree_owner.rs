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

use std::io::Read as _;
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
    admin_dir(root, path).map_or(Ownership::Unowned, |admin| read_marker(&admin, viewer))
}

/// Why this instance must not remove or adopt the worktree at `path`.
pub fn refusal(root: &Path, path: &Path) -> Option<String> {
    ownership(root, path).refusal()
}

/// Record `owner` in a worktree's Git admin directory.
pub fn stamp_admin_dir(admin: &Path, owner: &InstanceOwner) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(owner).map_err(std::io::Error::other)?;
    let temporary = admin.join(format!("{MARKER}.{}.tmp", std::process::id()));
    remove_if_present(&temporary)?; // left by a crashed process with the same pid
    fsperm::write_owner_only_new(&temporary, &bytes)?;
    let renamed = fsperm::rename_replace(&temporary, &admin.join(MARKER));
    if renamed.is_err()
        && let Err(error) = remove_if_present(&temporary)
    {
        tracing::debug!(%error, "worktree owner temporary file was not removed");
    }
    renamed
}

fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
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
    let admin = admin_dir(root, path)
        .ok_or_else(|| format!("{} is not a linked worktree", path.display()))?;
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

/// The Git admin directory of the linked worktree at `path`: through its
/// `.git` file, or, when the folder is gone, through the repository's own list.
fn admin_dir(root: &Path, path: &Path) -> Option<PathBuf> {
    let pointer = path.join(".git");
    if let Ok(text) = fsperm::read_regular_text_bounded(&pointer, MAX_GIT_POINTER_BYTES)
        && let Some(gitdir) = text.lines().find_map(|line| line.strip_prefix("gitdir:"))
    {
        let admin = path.join(gitdir.trim());
        // Only a linked worktree's admin directory has `commondir`; a
        // submodule checkout also uses a `.git` file.
        return admin.join("commondir").is_file().then_some(admin);
    }
    let resolved = crate::sandbox_runtime_escape::canonical_or_normalized(path);
    admin_entries(root).find(|admin| {
        checkout_pointer(admin)
            .as_deref()
            .and_then(Path::parent)
            .is_some_and(|checkout| {
                checkout == path
                    || crate::sandbox_runtime_escape::canonical_or_normalized(checkout) == resolved
            })
    })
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
    let text =
        fsperm::read_regular_text_bounded(&admin.join("gitdir"), MAX_GIT_POINTER_BYTES).ok()?;
    let target = text.trim_end_matches(['\r', '\n']);
    // `join` keeps an absolute target and resolves a relative one.
    (!target.is_empty()).then(|| admin.join(target))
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
        let at_risk = |admin: &PathBuf| {
            checkout_pointer(admin).is_none_or(|pointer| !pointer.exists())
                && read_marker(admin, &viewer).refusal().is_some()
        };
        let mut held = Self {
            locks: Vec::new(),
            _mutation: None,
        };
        if !admin_entries(root).any(|admin| at_risk(&admin)) {
            return Ok(held);
        }
        held._mutation = Some(
            crate::worktree::acquire_mutation_lock(root)
                .map_err(|error| format!("could not take the repository mutation lock: {error}"))?,
        );
        for admin in admin_entries(root).filter(at_risk) {
            let lock = admin.join("locked");
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock)
            {
                Ok(_) => held.locks.push(lock),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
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
