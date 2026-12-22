//! Generation-bound admission for one authenticated bridge connection.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;
use thegn_core::identity::WorktreeGeneration;
use thegn_core::util::GitLock;
use thegn_core::worktree::{self, GitWorktreeIdentity};

const OWNER_WAIT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct AcquireParams {
    pub worktree: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct VerifyParams {
    pub capability: GitOwnerCapability,
}

/// The authenticated bridge's opaque authority for one registered worktree.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct GitOwnerCapability(String);

impl<'de> Deserialize<'de> for GitOwnerCapability {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::from_token(&value).map_err(serde::de::Error::custom)
    }
}

impl GitOwnerCapability {
    pub fn from_token(value: &str) -> Result<Self> {
        anyhow::ensure!(
            value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "invalid remote Git owner capability"
        );
        Ok(Self(value.to_ascii_lowercase()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registration {
    pub capability: GitOwnerCapability,
    pub worktree: String,
    pub generation: WorktreeGeneration,
}

struct Owner {
    registration: Registration,
    identity: GitWorktreeIdentity,
    lock: GitLock,
}

#[derive(Default)]
pub(super) struct Owners {
    owners: HashMap<GitOwnerCapability, Owner>,
    closed: bool,
}

impl Owners {
    /// Release every owner and permanently close admission for connection teardown.
    pub fn clear(&mut self) {
        self.closed = true;
        self.owners.clear();
    }

    pub fn acquire(&mut self, params: AcquireParams) -> Result<Registration> {
        self.acquire_with_wait(params, OWNER_WAIT)
    }

    fn acquire_with_wait(&mut self, params: AcquireParams, wait: Duration) -> Result<Registration> {
        self.acquire_with_wait_hooks(params, wait, || {}, || {})
    }

    fn acquire_with_wait_hooks(
        &mut self,
        params: AcquireParams,
        wait: Duration,
        after_identity: impl FnOnce(),
        after_lock: impl FnOnce(),
    ) -> Result<Registration> {
        if self.closed {
            bail!("bridge connection is closed");
        }
        if !self.owners.is_empty() {
            bail!("bridge already owns a remote Git worktree transaction");
        }
        let requested = Path::new(&params.worktree);
        // The first identity read authenticates both the registered route and
        // the current Git admin instance before the bounded lock is reserved.
        let before = worktree::inspect_registered(requested, requested)
            .context("remote Git worktree is not registered")?;
        after_identity();
        let lock = thegn_core::util::try_lock_git_mutations_in_common_dir_within(
            before.common_dir().as_path(),
            wait,
        )
        .context("remote Git mutation owner is busy or unsupported")?;
        after_lock();
        let after = worktree::inspect_registered(requested, requested)
            .context("remote Git worktree registration changed while acquiring owner")?;
        if before != after {
            bail!("remote Git worktree identity changed while acquiring owner");
        }
        let worktree = after
            .registered_path()
            .as_path()
            .to_str()
            .context("remote Git worktree path has unsupported encoding")?
            .to_owned();
        let mut nonce = [0u8; 32];
        getrandom::fill(&mut nonce).context("mint remote Git owner capability")?;
        let capability =
            GitOwnerCapability(nonce.iter().map(|byte| format!("{byte:02x}")).collect());
        let registration = Registration {
            capability: capability.clone(),
            worktree,
            generation: after.generation(),
        };
        self.owners.insert(
            capability,
            Owner {
                registration: registration.clone(),
                identity: after,
                lock,
            },
        );
        Ok(registration)
    }

    pub fn verify(&self, params: VerifyParams) -> Result<Registration> {
        let owner = self
            .owners
            .get(&params.capability)
            .context("remote Git owner capability is absent or released")?;
        let current = worktree::inspect_registered(
            Path::new(&owner.registration.worktree),
            Path::new(&owner.registration.worktree),
        )
        .context("remote Git worktree registration is stale")?;
        if current != owner.identity {
            bail!("remote Git worktree generation is stale");
        }
        owner
            .lock
            .verify_current()
            .context("remote Git mutation lock is no longer current")?;
        Ok(owner.registration.clone())
    }

    pub fn release(&mut self, params: VerifyParams) -> Result<()> {
        self.owners
            .remove(&params.capability)
            .context("remote Git owner capability is absent or released")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn git(dir: &Path, args: &[&str]) {
        let status = thegn_core::util::git_cmd(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .expect("spawn fixture git");
        assert!(status.success(), "git {args:?} failed");
    }

    fn fixture() -> (TempDir, std::path::PathBuf, std::path::PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let worktree = temp.path().join("worktree");
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["config", "user.name", "Fixture"]);
        git(&root, &["config", "user.email", "fixture@example.invalid"]);
        std::fs::write(root.join("seed"), "fixture\n").unwrap();
        git(&root, &["add", "seed"]);
        git(&root, &["commit", "-qm", "fixture"]);
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                worktree.to_str().unwrap(),
            ],
        );
        (temp, root, worktree)
    }

    #[test]
    fn registered_identity_generation_and_release_are_connection_bound() {
        let (_temp, _root, worktree) = fixture();
        let params = AcquireParams {
            worktree: worktree.to_str().unwrap().into(),
        };
        let mut owners = Owners::default();
        let registration = owners.acquire(params.clone()).unwrap();
        assert_eq!(
            owners
                .verify(VerifyParams {
                    capability: registration.capability.clone()
                })
                .unwrap(),
            registration
        );
        owners
            .release(VerifyParams {
                capability: registration.capability.clone(),
            })
            .unwrap();
        let next = owners.acquire(params).unwrap();
        assert_ne!(registration.capability, next.capability);
    }

    #[test]
    fn capability_deserialization_validates_and_normalizes_tokens() {
        let mixed_case = format!("\"{}\"", "Aa".repeat(32));
        let capability: GitOwnerCapability = serde_json::from_str(&mixed_case).unwrap();
        assert_eq!(capability.as_str(), "a".repeat(64));

        assert!(serde_json::from_str::<GitOwnerCapability>(r#""short""#).is_err());
        let non_hex = format!("\"{}\"", "g".repeat(64));
        assert!(serde_json::from_str::<GitOwnerCapability>(&non_hex).is_err());
    }

    #[test]
    fn registration_preserves_canonical_path_and_captured_generation() {
        let (_temp, root, worktree) = fixture();
        let identity = worktree::inspect_registered(&root, &worktree).unwrap();
        let mut owners = Owners::default();
        let registration = owners
            .acquire(AcquireParams {
                worktree: worktree.to_str().unwrap().into(),
            })
            .unwrap();

        assert_eq!(
            registration.worktree,
            identity.registered_path().as_path().to_str().unwrap()
        );
        assert_eq!(registration.generation, identity.generation());
    }

    #[test]
    fn clear_releases_the_owner_and_closes_connection_admission() {
        let (_temp, _root, worktree) = fixture();
        let params = AcquireParams {
            worktree: worktree.to_str().unwrap().into(),
        };
        let mut owners = Owners::default();
        let registration = owners.acquire(params.clone()).unwrap();

        owners.clear();

        assert!(
            owners
                .verify(VerifyParams {
                    capability: registration.capability,
                })
                .is_err()
        );
        assert!(
            owners
                .acquire_with_wait(params.clone(), Duration::from_millis(10))
                .is_err()
        );
        let mut next = Owners::default();
        assert!(
            next.acquire_with_wait(params, Duration::from_millis(100))
                .is_ok()
        );
    }

    #[test]
    fn missing_contended_replaced_and_dropped_connections_are_refused_or_released() {
        let (_temp, root, worktree) = fixture();
        let path = worktree.to_str().unwrap().to_owned();
        let mut first = Owners::default();
        let registration = first
            .acquire(AcquireParams {
                worktree: path.clone(),
            })
            .unwrap();
        let mut second = Owners::default();
        assert!(
            second
                .acquire_with_wait(
                    AcquireParams {
                        worktree: path.clone()
                    },
                    Duration::from_millis(10)
                )
                .is_err()
        );
        let missing = root.join("missing");
        assert!(
            second
                .acquire_with_wait(
                    AcquireParams {
                        worktree: missing.to_str().unwrap().into()
                    },
                    Duration::from_millis(10)
                )
                .is_err()
        );
        git(&root, &["worktree", "remove", "--force", &path]);
        git(&root, &["worktree", "add", "-q", "--detach", &path]);
        assert!(
            first
                .verify(VerifyParams {
                    capability: registration.capability
                })
                .is_err()
        );
        drop(first); // bridge connection teardown drops the advisory lock
        let mut after_crash = Owners::default();
        assert!(
            after_crash
                .acquire(AcquireParams { worktree: path })
                .is_ok()
        );
    }
    #[test]
    fn acquisition_locks_the_captured_common_dir_during_gitfile_redirection() {
        let (_temp_a, root_a, worktree_a) = fixture();
        let (_temp_b, _root_b, worktree_b) = fixture();
        let gitfile_a = std::fs::read(worktree_a.join(".git")).unwrap();
        let gitfile_b = std::fs::read(worktree_b.join(".git")).unwrap();
        let _held_a =
            thegn_core::util::try_lock_git_mutations_within(&root_a, Duration::from_millis(10))
                .unwrap();
        let mut owners = Owners::default();

        let result = owners.acquire_with_wait_hooks(
            AcquireParams {
                worktree: worktree_a.to_str().unwrap().into(),
            },
            Duration::from_millis(10),
            || std::fs::write(worktree_a.join(".git"), &gitfile_b).unwrap(),
            || std::fs::write(worktree_a.join(".git"), &gitfile_a).unwrap(),
        );
        // The fixed path is blocked on A and never reaches the post-lock hook.
        // Restore the route before checking the error path's resulting state.
        std::fs::write(worktree_a.join(".git"), &gitfile_a).unwrap();

        assert!(result.is_err(), "the lock for captured repository A is held");
    }

    #[test]
    fn held_lock_identity_refuses_missing_replaced_and_symlinked_lock_file() {
        let (_temp, root, worktree) = fixture();
        let lock_path = root.join(".git").join("thegn-git.lock");
        let held_alias = root.join("held-thegn-git.lock");
        let replacement_target = root.join("replacement-thegn-git.lock");
        let mut owners = Owners::default();
        let registration = owners
            .acquire(AcquireParams {
                worktree: worktree.to_str().unwrap().into(),
            })
            .unwrap();
        let verify = || {
            owners.verify(VerifyParams {
                capability: registration.capability.clone(),
            })
        };

        assert_eq!(verify().unwrap(), registration);
        let alias_created = std::fs::hard_link(&lock_path, &held_alias).is_ok();
        if std::fs::remove_file(&lock_path).is_err() {
            // Platforms that pin an open lock file cannot model unlink-then-replace.
            return;
        }
        assert!(alias_created, "fixture must retain the held lock inode");
        assert!(verify().is_err(), "missing lock file must refuse admission");

        std::fs::write(&lock_path, b"replacement\n").unwrap();
        assert!(
            verify().is_err(),
            "recreated lock file must refuse admission"
        );
        std::fs::remove_file(&lock_path).unwrap();

        std::fs::write(&replacement_target, b"other\n").unwrap();
        thegn_core::fsperm::create_symlink(&replacement_target, &lock_path, false).unwrap();
        assert!(
            verify().is_err(),
            "symlinked replacement lock file must refuse admission"
        );
        std::fs::remove_file(&lock_path).unwrap();

        thegn_core::fsperm::create_symlink(&held_alias, &lock_path, false).unwrap();
        assert!(
            verify().is_err(),
            "symlink resolving to the held inode must refuse admission"
        );
    }
}
