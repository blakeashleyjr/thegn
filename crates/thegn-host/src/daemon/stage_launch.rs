//! Stage launch identity and response reconciliation for THE-272.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Mutex;

use sha2::{Digest, Sha256};
use thegn_svc::control::client::ControlRequestError;
use thegn_svc::control::{OpenSpec, SessionInfo};

use super::tombstone::{MAX_TOMBSTONES, TOMBSTONE_TTL_MS};

pub(crate) const STAGE_LAUNCH_ENV: &str = "THEGN_STAGE_LAUNCH";
pub(crate) const STAGE_RUN_GEN_ENV: &str = "THEGN_STAGE_RUN_GEN";

pub(crate) fn should_reconcile_existing_run(
    status: thegn_core::issue::AgentDispatchStatus,
    session_id: &str,
) -> bool {
    !session_id.is_empty() || !status.is_active()
}

/// A stage run that the dispatch ledger has already published. A retry after
/// daemon restart can recover only this committed identity; prepublication
/// launches still require a durable intent record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DurableLaunchIdentity {
    pub(crate) row: i64,
    pub(crate) run_gen: i64,
    pub(crate) stage: String,
    pub(crate) issuer: String,
    pub(crate) worktree: String,
    pub(crate) session_id: String,
}

impl DurableLaunchIdentity {
    pub(crate) fn request_key(&self) -> String {
        format!("dispatch:{}:run:{}", self.row, self.run_gen)
    }

    pub(crate) fn matches_request(
        &self,
        row: i64,
        stage: &str,
        issuer: &str,
        worktree: &str,
    ) -> bool {
        self.row == row && self.stage == stage && self.issuer == issuer && self.worktree == worktree
    }

    pub(crate) fn matches_session(&self, session: &SessionInfo) -> bool {
        session.id == self.session_id && session.worktree.as_deref() == Some(&self.worktree)
    }
}

pub(crate) fn mint_launch_id() -> Option<String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).ok()?;
    let mut id = String::with_capacity(32);
    for byte in bytes {
        use std::fmt::Write as _;
        write!(&mut id, "{byte:02x}").ok()?;
    }
    Some(id)
}

pub(crate) fn launch_id_of(spec: &OpenSpec) -> Option<Result<String, String>> {
    let value = spec
        .env
        .iter()
        .find_map(|(key, value)| (key == STAGE_LAUNCH_ENV).then_some(value))?;
    if value.len() == 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Some(Ok(value.clone()))
    } else {
        Some(Err(
            "expected exactly 32 lowercase hexadecimal characters".into()
        ))
    }
}

/// Fingerprint the complete authenticated open request without retaining its
/// prompt, environment, or other potentially sensitive contents in the replay
/// registry.
pub(crate) fn request_fingerprint(
    spec: &OpenSpec,
    caller: Option<&thegn_svc::control::LeadCaller>,
) -> Result<[u8; 32], serde_json::Error> {
    let authority = caller.map(|caller| (caller.pairing_id.as_str(), caller.label.as_str()));
    let mut semantic_spec = spec.clone();
    semantic_spec.pane_request_id = None;
    Ok(Sha256::digest(serde_json::to_vec(&(semantic_spec, authority))?).into())
}

#[derive(Default)]
pub(crate) struct LaunchRegistry {
    entries: HashMap<String, LaunchEntry>,
    reservations: HashSet<String>,
}

struct LaunchEntry {
    row: Option<i64>,
    worktree: Option<String>,
    request_fingerprint: [u8; 32],
    at_ms: i64,
    state: LaunchState,
}

#[expect(
    clippy::large_enum_variant,
    reason = "the launch registry holds a handful of short-lived entries; boxing SessionInfo buys nothing"
)]
enum LaunchState {
    Opening,
    Opened(SessionInfo),
    Refused(String),
}

#[expect(
    clippy::large_enum_variant,
    reason = "the launch registry holds a handful of short-lived entries; boxing SessionInfo buys nothing"
)]
pub(crate) enum LaunchAdmit {
    Fresh,
    Replay(SessionInfo),
    Refused(String),
    StillOpening,
    Mismatch,
}

impl LaunchRegistry {
    /// Reserve one registry slot before an automatic stage inserts its child
    /// dispatch row. The reservation is consumed by `begin` for that id.
    pub(crate) fn reserve(&mut self, id: &str, now_ms: i64) -> bool {
        self.expire(now_ms);
        if self.entries.contains_key(id) || self.reservations.contains(id) {
            return false;
        }
        if self.entries.len() + self.reservations.len() >= MAX_TOMBSTONES {
            return false;
        }
        self.reservations.insert(id.to_string());
        true
    }

    pub(crate) fn release_reservation(&mut self, id: &str) {
        self.reservations.remove(id);
    }

    fn expire(&mut self, now_ms: i64) {
        self.entries.retain(|_, entry| {
            matches!(&entry.state, LaunchState::Opening)
                || now_ms.saturating_sub(entry.at_ms) <= TOMBSTONE_TTL_MS
        });
    }

    pub(crate) fn begin(
        &mut self,
        id: &str,
        row: Option<i64>,
        worktree: Option<&str>,
        request_fingerprint: [u8; 32],
        now_ms: i64,
    ) -> LaunchAdmit {
        self.expire(now_ms);
        if let Some(entry) = self.entries.get(id) {
            if entry.row != row
                || entry.worktree.as_deref() != worktree
                || entry.request_fingerprint != request_fingerprint
            {
                return LaunchAdmit::Mismatch;
            }
            return match &entry.state {
                LaunchState::Opening => LaunchAdmit::StillOpening,
                LaunchState::Opened(info) => LaunchAdmit::Replay(info.clone()),
                LaunchState::Refused(message) => LaunchAdmit::Refused(message.clone()),
            };
        }
        // Every entry left is inside its TTL, so evicting one would forget a
        // launch whose client may still retry it and be admitted as Fresh,
        // opening a second worker. Refuse the new launch instead; it frees
        // once the oldest entry ages out.
        let reserved = self.reservations.remove(id);
        if !reserved && self.entries.len() + self.reservations.len() >= MAX_TOMBSTONES {
            return LaunchAdmit::Refused("too many recent stage launches; retry shortly".into());
        }
        self.entries.insert(
            id.to_string(),
            LaunchEntry {
                row,
                worktree: worktree.map(str::to_string),
                request_fingerprint,
                at_ms: now_ms,
                state: LaunchState::Opening,
            },
        );
        LaunchAdmit::Fresh
    }

    fn refuse(&mut self, id: &str) {
        if let Some(entry) = self.entries.get_mut(id) {
            entry.state = LaunchState::Refused(
                "the first open with this launch id failed; see its response".into(),
            );
        }
    }

    /// Follow a renamed worktree in the answers a retry would be given. The
    /// entry's own `worktree` stays: it identifies the original request.
    pub(crate) fn rekey_worktree(&mut self, rekey: &super::session::WorktreeRekey) {
        for entry in self.entries.values_mut() {
            if let LaunchState::Opened(info) = &mut entry.state {
                rekey.apply(&mut info.worktree, &mut info.cwd);
            }
        }
    }

    fn commit(&mut self, id: &str, info: &SessionInfo) {
        if let Some(entry) = self.entries.get_mut(id) {
            entry.state = LaunchState::Opened(info.clone());
        }
    }
}

pub(crate) struct LaunchGuard<'a> {
    registry: &'a Mutex<LaunchRegistry>,
    id: String,
    committed: bool,
}

impl<'a> LaunchGuard<'a> {
    pub(crate) fn new(registry: &'a Mutex<LaunchRegistry>, id: &str) -> Self {
        Self {
            registry,
            id: id.to_string(),
            committed: false,
        }
    }

    pub(crate) fn commit(mut self, info: &SessionInfo) {
        self.registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .commit(&self.id, info);
        self.committed = true;
    }
}

impl Drop for LaunchGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .refuse(&self.id);
        }
    }
}

pub(crate) fn open_error_is_ambiguous(error: &anyhow::Error) -> bool {
    !error
        .chain()
        .any(|cause| cause.downcast_ref::<ControlRequestError>().is_some())
}

pub(crate) async fn open_with_reconcile<F, Fut>(open: F) -> anyhow::Result<SessionInfo>
where
    F: Fn() -> Fut,
    Fut: Future<Output = anyhow::Result<SessionInfo>>,
{
    match open().await {
        Ok(info) => Ok(info),
        Err(first) if open_error_is_ambiguous(&first) => match open().await {
            Ok(info) => Ok(info),
            Err(retry) => Err(first.context(format!("stage launch retry also failed: {retry:#}"))),
        },
        Err(error) => Err(error),
    }
}

#[cfg(test)]
#[path = "stage_launch_tests.rs"]
mod tests;
