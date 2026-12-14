use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;
use std::{io, path::Path};

use thegn_core::db::Db;
use thegn_core::store::{
    MERGE_CLAIM_MAX_LEASE_MS, MergeAttemptResult, MergeClaim, MergeClaimRequest, MergeStatusFields,
    WorktreeAuxStore,
};

use super::QueueItem;

const LEASE_MS: i64 = MERGE_CLAIM_MAX_LEASE_MS - 10_000;
const RENEW_EVERY: Duration = Duration::from_secs(60);
pub(super) const HEARTBEAT_OPEN_ERROR: &str = "merge claim heartbeat could not open its database:";

pub(super) fn record_heartbeat_open_error(
    heartbeat_error: &Mutex<Option<String>>,
    error: anyhow::Error,
) {
    *heartbeat_error
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error.to_string());
}

pub(super) fn cleanup_heartbeat_spawn_failure(
    db: &Db,
    claim: &mut MergeClaim,
    error: std::io::Error,
) -> anyhow::Error {
    let cleanup = db.settle_merge_claim_no_child(claim).and_then(|settled| {
        *claim = settled;
        db.release_merge_claim(claim)
    });
    match cleanup {
        Ok(()) => anyhow::anyhow!("could not start merge claim heartbeat: {error}"),
        Err(cleanup_error) => anyhow::anyhow!(
            "could not start merge claim heartbeat: {error}; also could not settle and release the fresh claim: {cleanup_error}"
        ),
    }
}

pub(super) type HeartbeatTask = Box<dyn FnOnce() + Send + 'static>;
pub(super) type HeartbeatSpawner = fn(&'static str, HeartbeatTask) -> io::Result<JoinHandle<()>>;
pub(super) type HeartbeatOpener = fn(&Path) -> anyhow::Result<Db>;

pub(super) struct HeartbeatRuntime {
    pub(super) open: HeartbeatOpener,
    pub(super) spawn: HeartbeatSpawner,
}

fn open_heartbeat_db(path: &Path) -> anyhow::Result<Db> {
    Db::open_at(path)
}

fn spawn_heartbeat(name: &'static str, task: HeartbeatTask) -> io::Result<JoinHandle<()>> {
    thegn_core::thread_name::try_spawn_named(name, task)
}

pub(super) const PRODUCTION_HEARTBEAT_RUNTIME: HeartbeatRuntime = HeartbeatRuntime {
    open: open_heartbeat_db,
    spawn: spawn_heartbeat,
};

#[cfg(test)]
static JOINED_HEARTBEATS: std::sync::OnceLock<Mutex<std::collections::HashSet<String>>> =
    std::sync::OnceLock::new();

#[cfg(test)]
pub(super) fn heartbeat_joined(worktree: &str) -> bool {
    JOINED_HEARTBEATS
        .get_or_init(|| Mutex::new(std::collections::HashSet::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(worktree)
}

pub(super) enum Admission {
    Claimed(RowClaim),
    HeldElsewhere(String),
    NotAdmitted(String),
}

pub(super) struct RowClaim {
    claim: Arc<Mutex<MergeClaim>>,
    heartbeat: Option<(JoinHandle<()>, mpsc::Sender<()>)>,
    pub(super) lost: Arc<AtomicBool>,
    pub(super) heartbeat_error: Arc<Mutex<Option<String>>>,
}

pub(super) struct FinishOutcome {
    pub(super) cleanup: anyhow::Result<()>,
    pub(super) heartbeat_error: Option<String>,
}

impl RowClaim {
    pub(super) fn admit(
        db: &Db,
        item: &QueueItem,
        repo_path: &str,
        status: &str,
        target_branch: &str,
    ) -> anyhow::Result<Admission> {
        Self::admit_with(db, item, repo_path, status, target_branch, false)
    }

    pub(super) fn admit_unregistered(
        db: &Db,
        item: &QueueItem,
        repo_path: &str,
        status: &str,
        target_branch: &str,
    ) -> anyhow::Result<Admission> {
        Self::admit_with(db, item, repo_path, status, target_branch, true)
    }

    fn admit_with(
        db: &Db,
        item: &QueueItem,
        repo_path: &str,
        status: &str,
        target_branch: &str,
        unregistered: bool,
    ) -> anyhow::Result<Admission> {
        Self::admit_with_runtime(
            db,
            item,
            repo_path,
            status,
            target_branch,
            unregistered,
            &PRODUCTION_HEARTBEAT_RUNTIME,
        )
    }

    pub(super) fn admit_with_runtime(
        db: &Db,
        item: &QueueItem,
        repo_path: &str,
        status: &str,
        target_branch: &str,
        unregistered: bool,
        runtime: &HeartbeatRuntime,
    ) -> anyhow::Result<Admission> {
        let request = MergeClaimRequest {
            worktree: item.worktree.clone(),
            branch: item.branch.clone(),
            repo_root: repo_path.to_owned(),
            target_branch: target_branch.to_owned(),
            location: item.location.clone(),
            expected_status: status.to_owned(),
            lease_until_ms: thegn_core::util::now_ms() + LEASE_MS,
            owner_hint: Some(format!("thegn pid {}", std::process::id())),
        };
        let admission_result = if unregistered {
            db.admit_unregistered_local_merge_claim(&request)?
        } else {
            db.admit_merge_claim(&request)?
        };
        let Some(claim) = admission_result else {
            let view = db.observe_merge_claim(&item.worktree)?;
            let admission = match view {
                Some(view)
                    if view.phase != "unclaimed"
                        && view
                            .lease_until_ms
                            .is_some_and(|until| until > thegn_core::util::now_ms()) =>
                {
                    Admission::HeldElsewhere(format!(
                        "{}: claimed by another drain (generation {}, until {}); skipped",
                        item.branch,
                        view.generation,
                        view.lease_until_ms.unwrap_or_default()
                    ))
                }
                _ => Admission::NotAdmitted(format!(
                    "{}: not admitted ({} since the queue was listed); skipped",
                    item.branch,
                    if unregistered {
                        "the row was registered or changed"
                    } else {
                        "registry identity or status changed"
                    }
                )),
            };
            return Ok(admission);
        };
        let claim = Arc::new(Mutex::new(claim));
        let lost = Arc::new(AtomicBool::new(false));
        let heartbeat_error = Arc::new(Mutex::new(None));
        let open_heartbeat_db = runtime.open;
        let heartbeat = if let Some(path) = db.file_path() {
            let (stop_tx, stop_rx) = mpsc::channel();
            let thread_claim = Arc::clone(&claim);
            let thread_lost = Arc::clone(&lost);
            let thread_error = Arc::clone(&heartbeat_error);
            let handle = match (runtime.spawn)(
                "thegn-mqlease",
                Box::new(move || {
                    crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
                    let db = match open_heartbeat_db(&path) {
                        Ok(db) => db,
                        Err(error) => {
                            tracing::debug!(target: "thegn::merge", %error, "merge claim heartbeat could not open its database");
                            record_heartbeat_open_error(&thread_error, error);
                            return;
                        }
                    };
                    loop {
                        match stop_rx.recv_timeout(RENEW_EVERY) {
                            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                let mut current = thread_claim
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                match db.renew_merge_claim(
                                    &current,
                                    thegn_core::util::now_ms() + LEASE_MS,
                                ) {
                                    Ok(renewed) => *current = renewed,
                                    Err(error) => {
                                        tracing::debug!(target: "thegn::merge", %error, "merge claim heartbeat lost ownership");
                                        thread_lost.store(true, Ordering::Release);
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }),
            ) {
                Ok(handle) => handle,
                Err(error) => {
                    let mut claim = claim
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    return Err(cleanup_heartbeat_spawn_failure(db, &mut claim, error));
                }
            };
            Some((handle, stop_tx))
        } else {
            None
        };
        Ok(Admission::Claimed(Self {
            claim,
            heartbeat,
            lost,
            heartbeat_error,
        }))
    }

    pub(super) fn write(
        &self,
        db: &Db,
        status: thegn_core::attention::MqStatus,
        fields: &MergeStatusFields,
    ) -> anyhow::Result<()> {
        let mut claim = self
            .claim
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match db.replace_merge_status_claimed(&claim, status.as_str(), fields) {
            Ok(updated) => *claim = updated,
            Err(error) => {
                self.mark_lost_if_replaced(db, &claim.worktree, claim.generation, &error);
                return Err(error);
            }
        }
        Ok(())
    }

    pub(super) fn write_landed(
        &self,
        db: &Db,
        fields: &MergeStatusFields,
        target_base_oid: &str,
    ) -> anyhow::Result<()> {
        let mut claim = self
            .claim
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match db.land_merge_status_claimed(&claim, fields, target_base_oid) {
            Ok(updated) => *claim = updated,
            Err(error) => {
                self.mark_lost_if_replaced(db, &claim.worktree, claim.generation, &error);
                return Err(error);
            }
        }
        Ok(())
    }

    pub(super) fn consume_attempt(&self, db: &Db, max: u32) -> anyhow::Result<MergeAttemptResult> {
        let claim = self
            .claim
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = match db.consume_merge_agent_attempt(&claim, max) {
            Ok(result) => result,
            Err(error) => {
                self.mark_lost_if_replaced(db, &claim.worktree, claim.generation, &error);
                return Err(error);
            }
        };
        if result == MergeAttemptResult::ClaimLost {
            self.mark_lost_if_replaced(
                db,
                &claim.worktree,
                claim.generation,
                &anyhow::anyhow!(thegn_core::store::MERGE_CLAIM_LOST),
            );
        }
        Ok(result)
    }

    pub(super) fn refund_attempt(&self, db: &Db) -> anyhow::Result<bool> {
        let claim = self
            .claim
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = match db.refund_merge_agent_attempt(&claim) {
            Ok(result) => result,
            Err(error) => {
                self.mark_lost_if_replaced(db, &claim.worktree, claim.generation, &error);
                return Err(error);
            }
        };
        if !result {
            self.mark_lost_if_replaced(
                db,
                &claim.worktree,
                claim.generation,
                &anyhow::anyhow!(thegn_core::store::MERGE_CLAIM_LOST),
            );
        }
        Ok(result)
    }

    pub(super) fn lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }

    fn mark_lost_if_replaced(
        &self,
        db: &Db,
        worktree: &str,
        generation: i64,
        error: &anyhow::Error,
    ) {
        if error
            .to_string()
            .contains(thegn_core::store::MERGE_CLAIM_LOST)
            && db
                .observe_merge_claim(worktree)
                .is_ok_and(|view| view.is_none_or(|view| view.generation != generation))
        {
            self.lost.store(true, Ordering::Release);
        }
    }

    /// The claim generation this drain holds; constant for the life of the claim (status writes keep it).
    pub(super) fn generation(&self) -> i64 {
        self.claim
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generation
    }

    pub(super) fn finish(mut self, db: &Db) -> FinishOutcome {
        self.stop_heartbeat();
        let heartbeat_error = self
            .heartbeat_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let mut claim = self
            .claim
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cleanup = db.settle_merge_claim_no_child(&claim).and_then(|settled| {
            *claim = settled;
            db.release_merge_claim(&claim)
        });
        FinishOutcome {
            cleanup,
            heartbeat_error,
        }
    }

    pub(super) fn stop_heartbeat(&mut self) {
        if let Some((handle, stop_tx)) = self.heartbeat.take() {
            if let Err(error) = stop_tx.send(()) {
                tracing::debug!(target: "thegn::merge", %error, "best-effort: merge claim heartbeat stop signal was unavailable");
            }
            if handle.join().is_err() {
                tracing::debug!(target: "thegn::merge", "best-effort: merge claim heartbeat thread panicked");
            }
            #[cfg(test)]
            JOINED_HEARTBEATS
                .get_or_init(|| Mutex::new(std::collections::HashSet::new()))
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    self.claim
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .worktree
                        .clone(),
                );
        }
    }
}

impl Drop for RowClaim {
    fn drop(&mut self) {
        self.stop_heartbeat();
    }
}
