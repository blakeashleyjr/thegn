//! Generation-bound admission for one authenticated bridge connection.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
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
    _lock: GitLock,
}

/// A mutation lock reserved for a connection but not yet installed.
struct Reserved {
    identity: GitWorktreeIdentity,
    lock: GitLock,
}

#[derive(Default)]
pub(super) struct Owners {
    owners: HashMap<GitOwnerCapability, Owner>,
    /// An acquire is between admission and install, with the mutex released.
    acquiring: bool,
    closed: bool,
}

/// Clears the in-flight reservation if an acquire leaves without installing.
struct AcquiringGuard<'a>(&'a Mutex<Owners>);

impl Drop for AcquiringGuard<'_> {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .acquiring = false;
    }
}

/// Acquire the connection's Git owner without holding `owners` across the
/// Git inspections or the bounded mutation-lock wait, so teardown (which sets
/// `cancel`, then locks and clears `owners`) never queues behind a contended
/// repository. `cancel` ends the lock wait early and is rechecked, with the
/// closed flag, under the mutex before the owner is installed.
pub(super) fn acquire(
    owners: &Mutex<Owners>,
    params: AcquireParams,
    cancel: &AtomicBool,
) -> Result<Registration> {
    acquire_with_wait(owners, params, OWNER_WAIT, cancel)
}

fn acquire_with_wait(
    owners: &Mutex<Owners>,
    params: AcquireParams,
    wait: Duration,
    cancel: &AtomicBool,
) -> Result<Registration> {
    owners
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .begin_acquire(cancel)?;
    let acquiring = AcquiringGuard(owners);
    let reserved = reserve(&params, wait, cancel)?;
    // On refusal `reserved` drops inside `install`, releasing the mutation lock.
    let installed = owners
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .install(reserved, cancel);
    // The owners guard above is gone; only now may the reservation relock it.
    drop(acquiring);
    installed
}

/// Authenticate the worktree and take its mutation lock. Runs Git and may wait
/// up to `wait`; callers must not hold the owners mutex.
fn reserve(params: &AcquireParams, wait: Duration, cancel: &AtomicBool) -> Result<Reserved> {
    let requested = Path::new(&params.worktree);
    // The first identity read authenticates both the registered route and
    // the current Git admin instance before the bounded lock is reserved.
    let before = worktree::inspect_registered(requested, requested)
        .context("remote Git worktree is not registered")?;
    let lock = thegn_core::util::try_lock_git_mutations_within_cancellable(
        before.registered_path().as_path(),
        wait,
        cancel,
    )
    .context("remote Git mutation owner is busy or unsupported")?;
    let after = worktree::inspect_registered(requested, requested)
        .context("remote Git worktree registration changed while acquiring owner")?;
    if before != after {
        bail!("remote Git worktree identity changed while acquiring owner");
    }
    Ok(Reserved {
        identity: after,
        lock,
    })
}

impl Owners {
    /// Release every owner and permanently close admission for connection teardown.
    pub fn clear(&mut self) {
        self.closed = true;
        self.owners.clear();
    }

    fn ensure_open(&self, cancel: &AtomicBool) -> Result<()> {
        if self.closed || cancel.load(Ordering::Acquire) {
            bail!("bridge connection is closed");
        }
        Ok(())
    }

    fn begin_acquire(&mut self, cancel: &AtomicBool) -> Result<()> {
        self.ensure_open(cancel)?;
        if self.acquiring || !self.owners.is_empty() {
            bail!("bridge already owns a remote Git worktree transaction");
        }
        self.acquiring = true;
        Ok(())
    }

    fn install(&mut self, reserved: Reserved, cancel: &AtomicBool) -> Result<Registration> {
        self.ensure_open(cancel)?;
        let Reserved { identity, lock } = reserved;
        let worktree = identity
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
            generation: identity.generation(),
        };
        self.owners.insert(
            capability,
            Owner {
                registration: registration.clone(),
                identity,
                _lock: lock,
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
    use std::sync::Arc;
    use std::time::Instant;
    use tempfile::TempDir;

    static LIVE: AtomicBool = AtomicBool::new(false);

    /// Acquire on a connection that stays open (shadows the cancellable entry).
    fn acquire(owners: &Mutex<Owners>, params: AcquireParams) -> Result<Registration> {
        super::acquire(owners, params, &LIVE)
    }

    fn acquire_with_wait(
        owners: &Mutex<Owners>,
        params: AcquireParams,
        wait: Duration,
    ) -> Result<Registration> {
        super::acquire_with_wait(owners, params, wait, &LIVE)
    }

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
        let owners = Mutex::new(Owners::default());
        let registration = acquire(&owners, params.clone()).unwrap();
        assert_eq!(
            owners
                .lock()
                .unwrap()
                .verify(VerifyParams {
                    capability: registration.capability.clone()
                })
                .unwrap(),
            registration
        );
        owners
            .lock()
            .unwrap()
            .release(VerifyParams {
                capability: registration.capability.clone(),
            })
            .unwrap();
        let next = acquire(&owners, params).unwrap();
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
        let owners = Mutex::new(Owners::default());
        let registration = acquire(
            &owners,
            AcquireParams {
                worktree: worktree.to_str().unwrap().into(),
            },
        )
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
        let owners = Mutex::new(Owners::default());
        let registration = acquire(&owners, params.clone()).unwrap();

        owners.lock().unwrap().clear();

        assert!(
            owners
                .lock()
                .unwrap()
                .verify(VerifyParams {
                    capability: registration.capability,
                })
                .is_err()
        );
        assert!(acquire_with_wait(&owners, params.clone(), Duration::from_millis(10)).is_err());
        let next = Mutex::new(Owners::default());
        assert!(acquire_with_wait(&next, params, Duration::from_millis(100)).is_ok());
    }

    /// THE-3897: a disconnect must not queue behind an acquire that is
    /// waiting out a contended mutation lock.
    #[test]
    fn disconnect_cancels_a_contended_acquire_without_blocking_teardown() {
        let (_temp, _root, worktree) = fixture();
        let params = AcquireParams {
            worktree: worktree.to_str().unwrap().into(),
        };
        let busy = Mutex::new(Owners::default());
        let held = acquire(&busy, params.clone()).unwrap();

        let owners = Arc::new(Mutex::new(Owners::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = {
            let (owners, cancel, params) = (owners.clone(), cancel.clone(), params.clone());
            std::thread::spawn(move || {
                // The production wait: without cancellation this is 20 s.
                let result = super::acquire(&owners, params, &cancel);
                sender
                    .send(result.map_err(|error| format!("{error:#}")))
                    .unwrap();
            })
        };
        // Let the worker pass admission and settle into the lock wait.
        let entered = Instant::now();
        while !owners.lock().unwrap().acquiring {
            assert!(entered.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(100));
        assert!(receiver.try_recv().is_err(), "acquire is still contended");
        // A second acquire on the same connection is refused, not stacked.
        assert!(acquire_with_wait(&owners, params.clone(), Duration::from_millis(10)).is_err());

        // Teardown order from `serve_with_admission`: cancel, then clear.
        let teardown = Instant::now();
        cancel.store(true, Ordering::Release);
        owners.lock().unwrap().clear();
        assert!(
            teardown.elapsed() < Duration::from_secs(2),
            "teardown waited {:?} behind the contended acquire",
            teardown.elapsed()
        );

        let error = receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("cancelled acquire must return promptly")
            .unwrap_err();
        assert!(error.contains("busy or unsupported"), "{error}");
        worker.join().unwrap();
        let owners = owners.lock().unwrap();
        assert!(owners.owners.is_empty() && !owners.acquiring && owners.closed);
        drop(held);
    }

    /// A lock that is granted in the same instant the connection closes is
    /// dropped at install rather than left owned by a dead connection.
    #[test]
    fn install_refuses_a_reservation_after_cancel_or_clear_and_frees_the_lock() {
        let (_temp, _root, worktree) = fixture();
        let params = AcquireParams {
            worktree: worktree.to_str().unwrap().into(),
        };
        let wait = Duration::from_millis(100);

        let cancelled = AtomicBool::new(false);
        let mut owners = Owners::default();
        owners.begin_acquire(&cancelled).unwrap();
        let reserved = reserve(&params, wait, &cancelled).unwrap();
        cancelled.store(true, Ordering::Release);
        assert!(owners.install(reserved, &cancelled).is_err());
        assert!(owners.owners.is_empty());

        let mut owners = Owners::default();
        owners.begin_acquire(&LIVE).unwrap();
        let reserved = reserve(&params, wait, &LIVE).unwrap();
        owners.clear();
        assert!(owners.install(reserved, &LIVE).is_err());
        assert!(owners.owners.is_empty());

        // Both refused reservations released the mutation lock.
        let next = Mutex::new(Owners::default());
        assert!(acquire_with_wait(&next, params.clone(), wait).is_ok());
        // An already-cancelled connection is refused before touching Git.
        let late = Mutex::new(Owners::default());
        assert!(super::acquire_with_wait(&late, params, wait, &cancelled).is_err());
        assert!(!late.lock().unwrap().acquiring);
    }

    #[test]
    fn missing_contended_replaced_and_dropped_connections_are_refused_or_released() {
        let (_temp, root, worktree) = fixture();
        let path = worktree.to_str().unwrap().to_owned();
        let first = Mutex::new(Owners::default());
        let registration = acquire(
            &first,
            AcquireParams {
                worktree: path.clone(),
            },
        )
        .unwrap();
        let second = Mutex::new(Owners::default());
        assert!(
            acquire_with_wait(
                &second,
                AcquireParams {
                    worktree: path.clone()
                },
                Duration::from_millis(10)
            )
            .is_err()
        );
        let missing = root.join("missing");
        assert!(
            acquire_with_wait(
                &second,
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
                .lock()
                .unwrap()
                .verify(VerifyParams {
                    capability: registration.capability
                })
                .is_err()
        );
        drop(first); // bridge connection teardown drops the advisory lock
        let after_crash = Mutex::new(Owners::default());
        assert!(acquire(&after_crash, AcquireParams { worktree: path }).is_ok());
    }
}
