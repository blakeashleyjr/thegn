//! Provider-level tests over an in-memory control plane: the spend-safety
//! ledger, destroy, wake rules, the env allowlist and the inventory page cap.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use super::*;
use crate::provider::{ExecSpec, ProviderFiles};

/// A create failure [`FakeApi`] injects while armed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CreateFault {
    /// A definite 400: nothing was created.
    Refused,
    /// The sandbox exists, but the answer is a 503.
    LandsThenFails,
}

/// One scripted control plane. Every call is recorded as `"<op> <arg>"`.
#[derive(Default)]
pub(super) struct FakeApi {
    pub(super) calls: Mutex<Vec<String>>,
    /// The create outcome (`Err(text)` renders as an anyhow error).
    pub(super) create: Mutex<Option<std::result::Result<SandboxView, String>>>,
    /// While set, every create fails this way instead of using `create`.
    pub(super) create_fault: Mutex<Option<CreateFault>>,
    /// The injected create failures served, with whether the sandbox existed.
    pub(super) create_faults_served: Mutex<Vec<(CreateFault, bool)>>,
    /// While set, `list_page` answers HTTP 401.
    pub(super) list_unauthorized: Mutex<bool>,
    /// How many listings were refused with that 401.
    pub(super) lists_refused: Mutex<usize>,
    /// `get` answers, consumed front to back; the last one repeats.
    pub(super) gets: Mutex<VecDeque<Option<SandboxView>>>,
    /// The resume (`get … resume=true`) answer.
    pub(super) resume: Mutex<Option<SandboxView>>,
    /// List pages; when exhausted, `endless` keeps returning a fresh cursor.
    pub(super) pages: Mutex<VecDeque<(Vec<SandboxView>, Option<String>)>>,
    pub(super) endless: bool,
    /// When set, make stop/resume update the name-keyed control-plane view.
    pub(super) stateful: bool,
    pub(super) delete_fails: bool,
    pub(super) snapshots: Vec<String>,
    /// Pause the next snapshot listing until the test releases it.
    pub(super) snapshots_pause: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// `run` answers SessionStopped this many times before succeeding.
    pub(super) run_stopped: Mutex<u32>,
    /// `set_network_policy` fails this many times before succeeding.
    pub(super) policy_fails: Mutex<u32>,
    /// Pause one policy request until released by a test.
    pub(super) policy_pause: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// Signal that a paused policy request reached its gate.
    pub(super) policy_waiting: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    /// `run_detached` answers SessionStopped this many times before succeeding.
    pub(super) detached_stopped: Mutex<u32>,
    /// `interactive` answers SessionStopped this many times before succeeding.
    pub(super) interactive_stopped: Mutex<u32>,
    /// File calls answer SessionStopped this many times before succeeding.
    pub(super) fs_stopped: Mutex<u32>,
    /// Scripted file write failures: `missing` or `500`.
    pub(super) fs_write_fail: Mutex<VecDeque<&'static str>>,
    /// Whether the snapshot listing reports itself complete (default false: set it).
    pub(super) snapshots_incomplete: bool,
    /// The resume (`get … resume=true`) answers SnapshotExpired.
    pub(super) resume_expired: bool,
    /// The resume's answer is lost (an error) this many times.
    pub(super) resume_lost: Mutex<u32>,
    /// Every create and run body sent, in order.
    pub(super) bodies: Mutex<Vec<serde_json::Value>>,
    /// The last network policy body sent per sandbox name.
    pub(super) policies: Mutex<BTreeMap<String, serde_json::Value>>,
    /// Explicit policy readback; outer `None` uses the last applied body.
    pub(super) policy_readback: Mutex<Option<Option<api::ObservedPolicy>>>,
    /// Scripted one-shot command outputs; `ok` once exhausted.
    pub(super) run_outs: Mutex<VecDeque<String>>,
    /// Delay before a one-shot command answers.
    pub(super) run_delay: Mutex<Option<std::time::Duration>>,
    /// Fail keep-alive GETs after the initial session lookup.
    pub(super) get_fails: bool,
    /// Make every extend answer "session gone".
    pub(super) extend_gone: bool,
    /// Make every extend answer "at the plan ceiling".
    pub(super) extend_at_ceiling: bool,
    /// Pause the next extend until the test releases it.
    pub(super) extend_pause: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// Hold extend responses until the test releases all participating calls.
    pub(super) extend_barrier: Mutex<Option<Arc<tokio::sync::Barrier>>>,
    /// Signals how many extend calls reached the response gate.
    pub(super) extend_waiting: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    /// Name-keyed answers for `get` and (when no page is scripted) `list`.
    pub(super) by_name: Mutex<BTreeMap<String, SandboxView>>,
    /// Set by the conformance suite: the ledger file whose existence `create`
    /// records, and what it saw.
    pub(super) ledger_probe: Mutex<Option<std::path::PathBuf>>,
    pub(super) ledger_seen: Mutex<Option<bool>>,
}

impl FakeApi {
    pub(super) fn record(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }

    pub(super) fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    pub(super) fn count(&self, op: &str) -> usize {
        self.calls()
            .iter()
            .filter(|call| call.split(' ').next() == Some(op))
            .count()
    }
}

impl Api for FakeApi {
    fn create<'a>(&'a self, body: &'a serde_json::Value) -> BoxFuture<'a, Result<SandboxView>> {
        Box::pin(async move {
            self.record("create".into());
            if let Some(path) = self.ledger_probe.lock().unwrap().clone() {
                *self.ledger_seen.lock().unwrap() = Some(path.exists());
            }
            self.bodies.lock().unwrap().push(body.clone());
            let fault = *self.create_fault.lock().unwrap();
            if let Some(fault) = fault {
                if fault == CreateFault::LandsThenFails
                    && let Some(Ok(view)) = self.create.lock().unwrap().clone()
                {
                    self.by_name.lock().unwrap().insert(view.name.clone(), view);
                }
                let name = body["name"].as_str().unwrap_or_default();
                let exists = self.by_name.lock().unwrap().contains_key(name);
                self.create_faults_served
                    .lock()
                    .unwrap()
                    .push((fault, exists));
                return Err(match fault {
                    CreateFault::Refused => {
                        anyhow!("vercel: create sandbox returned HTTP 400: refused")
                    }
                    CreateFault::LandsThenFails => {
                        anyhow!("vercel: create sandbox returned HTTP 503")
                    }
                });
            }
            match self.create.lock().unwrap().clone() {
                Some(Ok(view)) => {
                    self.policies
                        .lock()
                        .unwrap()
                        .insert(view.name.clone(), body["networkPolicy"].clone());
                    if self.ledger_probe.lock().unwrap().is_some() {
                        self.by_name
                            .lock()
                            .unwrap()
                            .insert(view.name.clone(), view.clone());
                    }
                    Ok(view)
                }
                Some(Err(text)) => Err(anyhow!(text)),
                None => Err(anyhow!("fake: no create scripted")),
            }
        })
    }

    fn get<'a>(
        &'a self,
        name: &'a str,
        resume: bool,
    ) -> BoxFuture<'a, Result<Option<SandboxView>>> {
        Box::pin(async move {
            if resume {
                self.record(format!("resume {name}"));
                if self.resume_expired {
                    return Err(client::SnapshotExpired { name: name.into() }.into());
                }
                {
                    let mut left = self.resume_lost.lock().unwrap();
                    if *left > 0 {
                        *left -= 1;
                        bail!("fake: resume timed out");
                    }
                }
                if self.stateful {
                    let n = self.count("resume");
                    if let Some(view) = self.by_name.lock().unwrap().get_mut(name) {
                        view.status = SessionStatus::Running;
                        view.session_id = Some(format!("sess_resumed_{n}"));
                        return Ok(Some(view.clone()));
                    }
                }
                return Ok(self.resume.lock().unwrap().clone());
            }
            self.record(format!("get {name}"));
            if self.get_fails && self.count("get") > 1 {
                return Err(anyhow!("fake: get failed"));
            }
            if let Some(view) = self.by_name.lock().unwrap().get(name).cloned() {
                return Ok(Some(view));
            }
            let mut gets = self.gets.lock().unwrap();
            let view = if gets.len() > 1 {
                gets.pop_front().flatten()
            } else {
                gets.front().cloned().flatten()
            };
            Ok(view)
        })
    }

    fn list_page<'a>(
        &'a self,
        cursor: Option<&'a str>,
        _name_prefix: &'a str,
    ) -> BoxFuture<'a, Result<(Vec<SandboxView>, Option<String>)>> {
        Box::pin(async move {
            self.record(format!("list {}", cursor.unwrap_or("-")));
            if *self.list_unauthorized.lock().unwrap() {
                *self.lists_refused.lock().unwrap() += 1;
                return Err(crate::provider::lifecycle_status_error(
                    "vercel",
                    "list sandboxes",
                    reqwest::StatusCode::UNAUTHORIZED,
                ));
            }
            if let Some(page) = self.pages.lock().unwrap().pop_front() {
                return Ok(page);
            }
            if !self.endless && !self.by_name.lock().unwrap().is_empty() {
                let rows = self.by_name.lock().unwrap().values().cloned().collect();
                return Ok((rows, None));
            }
            if self.endless {
                let n = self.count("list");
                return Ok((Vec::new(), Some(format!("c{n}"))));
            }
            Ok((Vec::new(), None))
        })
    }

    fn delete<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.record(format!("delete {name}"));
            if self.delete_fails {
                Err(anyhow!("fake: delete failed (503 Service Unavailable)"))
            } else {
                // A deleted sandbox leaves the name-keyed listing, as on the
                // real control plane (only the conformance suite fills it).
                self.by_name.lock().unwrap().remove(name);
                Ok(())
            }
        })
    }

    fn stop<'a>(&'a self, session: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.record(format!("stop {session}"));
            if self.stateful
                && let Some(view) = self
                    .by_name
                    .lock()
                    .unwrap()
                    .values_mut()
                    .find(|view| view.session_id.as_deref() == Some(session))
            {
                view.status = SessionStatus::Stopped;
                view.session_id = None;
            }
            Ok(())
        })
    }

    fn extend<'a>(
        &'a self,
        session: &'a str,
        ms: u64,
    ) -> BoxFuture<'a, Result<client::ExtendOutcome>> {
        Box::pin(async move {
            self.record(format!("extend {session} {ms}"));
            let pause = self.extend_pause.lock().unwrap().take();
            if let Some(pause) = pause {
                pause.notified().await;
            }
            if self.extend_gone {
                return Err(client::SessionGone { status: 404 }.into());
            }
            if self.extend_at_ceiling {
                return Ok(client::ExtendOutcome::AtCeiling);
            }
            if let Some(waiting) = self.extend_waiting.lock().unwrap().clone() {
                waiting.add_permits(1);
            }
            let barrier = self.extend_barrier.lock().unwrap().clone();
            if let Some(barrier) = barrier {
                barrier.wait().await;
            }
            Ok(client::ExtendOutcome::Extended)
        })
    }

    fn set_network_policy<'a>(
        &'a self,
        name: &'a str,
        body: &'a serde_json::Value,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.record(format!("policy {name}"));
            let pause = self.policy_pause.lock().unwrap().take();
            if let Some(pause) = pause {
                if let Some(waiting) = self.policy_waiting.lock().unwrap().clone() {
                    waiting.add_permits(1);
                }
                pause.notified().await;
            }
            {
                let mut left = self.policy_fails.lock().unwrap();
                if *left > 0 {
                    *left -= 1;
                    bail!("fake: policy PUT rate limited (429)");
                }
            }
            self.policies
                .lock()
                .unwrap()
                .insert(name.to_string(), body.clone());
            Ok(())
        })
    }

    fn network_policy<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFuture<'a, Result<Option<api::ObservedPolicy>>> {
        Box::pin(async move {
            self.record(format!("policy-get {name}"));
            if let Some(readback) = self.policy_readback.lock().unwrap().clone() {
                return Ok(readback);
            }
            self.policies
                .lock()
                .unwrap()
                .get(name)
                .map(api::parse_policy_value)
                .transpose()
                .map_err(|error| anyhow!("{error}"))
        })
    }

    fn run_wait<'a>(
        &'a self,
        session: &'a str,
        body: &'a serde_json::Value,
        _out_cap: usize,
    ) -> BoxFuture<'a, Result<(i32, Vec<u8>)>> {
        Box::pin(async move {
            self.record(format!("run {session}"));
            self.bodies.lock().unwrap().push(body.clone());
            Ok((0, b"ok".to_vec()))
        })
    }

    fn run_wait_with_stderr<'a>(
        &'a self,
        session: &'a str,
        body: &'a serde_json::Value,
        _out_cap: usize,
    ) -> BoxFuture<'a, Result<(i32, Vec<u8>, String)>> {
        Box::pin(async move {
            self.record(format!("run {session}"));
            let stopped = {
                let mut run_stopped = self.run_stopped.lock().unwrap();
                if *run_stopped > 0 {
                    *run_stopped -= 1;
                    true
                } else {
                    false
                }
            };
            if stopped {
                return Err(client::SessionStopped {
                    op: "run command",
                    status: 410,
                }
                .into());
            }
            self.bodies.lock().unwrap().push(body.clone());
            let delay = *self.run_delay.lock().unwrap();
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            let out = self.run_outs.lock().unwrap().pop_front();
            let out = out.unwrap_or_else(|| "ok".to_string());
            Ok((0, out.into_bytes(), String::new()))
        })
    }

    fn run_detached<'a>(
        &'a self,
        session: &'a str,
        _body: &'a serde_json::Value,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            self.record(format!("run_detached {session}"));
            let stopped = {
                let mut remaining = self.detached_stopped.lock().unwrap();
                if *remaining > 0 {
                    *remaining -= 1;
                    true
                } else {
                    false
                }
            };
            if stopped {
                return Err(client::SessionStopped {
                    op: "start command",
                    status: 410,
                }
                .into());
            }
            Ok("cmd_1".into())
        })
    }

    fn logs<'a>(
        &'a self,
        session: &'a str,
        cmd: &'a str,
    ) -> BoxFuture<'a, Result<client::LogStream>> {
        Box::pin(async move {
            self.record(format!("logs {session} {cmd}"));
            Ok(client::LogStream::empty())
        })
    }

    fn interactive<'a>(
        &'a self,
        session: &'a str,
    ) -> BoxFuture<'a, Result<client::InteractiveTicket>> {
        Box::pin(async move {
            self.record(format!("interactive {session}"));
            let stopped = {
                let mut remaining = self.interactive_stopped.lock().unwrap();
                if *remaining > 0 {
                    *remaining -= 1;
                    true
                } else {
                    false
                }
            };
            if stopped {
                return Err(client::SessionStopped {
                    op: "open interactive session",
                    status: 410,
                }
                .into());
            }
            Ok(client::InteractiveTicket {
                url: url::Url::parse("ftp://x.vercel.run/pty").unwrap(),
                token: zeroize::Zeroizing::new("ticket".into()),
            })
        })
    }

    fn fs_write_targz<'a>(
        &'a self,
        session: &'a str,
        cwd: &'a str,
        _targz: Vec<u8>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.record(format!("fs_write {session} {cwd}"));
            let stopped = {
                let mut remaining = self.fs_stopped.lock().unwrap();
                if *remaining > 0 {
                    *remaining -= 1;
                    true
                } else {
                    false
                }
            };
            if stopped {
                return Err(client::SessionStopped {
                    op: "write files",
                    status: 410,
                }
                .into());
            }
            if let Some(failure) = self.fs_write_fail.lock().unwrap().pop_front() {
                return match failure {
                    "missing" => Err(client::FsDirMissing {
                        message: "vercel: write files returned HTTP 404".into(),
                    }
                    .into()),
                    "500" => Err(anyhow!("vercel: write files returned HTTP 500")),
                    _ => Err(anyhow!("unknown scripted fs/write failure")),
                };
            }
            Ok(())
        })
    }

    fn fs_read<'a>(
        &'a self,
        session: &'a str,
        path: &'a str,
        _cap: usize,
    ) -> BoxFuture<'a, Result<Option<Vec<u8>>>> {
        Box::pin(async move {
            self.record(format!("fs_read {session} {path}"));
            let stopped = {
                let mut remaining = self.fs_stopped.lock().unwrap();
                if *remaining > 0 {
                    *remaining -= 1;
                    true
                } else {
                    false
                }
            };
            if stopped {
                return Err(client::SessionStopped {
                    op: "read file",
                    status: 410,
                }
                .into());
            }
            Ok(Some(b"ok".to_vec()))
        })
    }

    fn fs_mkdir<'a>(&'a self, session: &'a str, path: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.record(format!("fs_mkdir {session} {path}"));
            Ok(())
        })
    }

    fn snapshots_for<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<(Vec<String>, bool)>> {
        Box::pin(async move {
            self.record(format!("snapshots {name}"));
            let pause = self.snapshots_pause.lock().unwrap().take();
            if let Some(pause) = pause {
                pause.notified().await;
            }
            Ok((self.snapshots.clone(), !self.snapshots_incomplete))
        })
    }

    fn delete_snapshot<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.record(format!("delete_snapshot {id}"));
            Ok(())
        })
    }
    fn usage<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<SessionUsage>>> {
        Box::pin(async move {
            self.record(format!("usage {name}"));
            Ok(None)
        })
    }
    fn snapshot_usage<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFuture<'a, Result<(Vec<SnapshotUsage>, bool)>> {
        Box::pin(async move {
            self.record(format!("snapshot_usage {name}"));
            let snapshots = self
                .snapshots
                .iter()
                .map(|id| SnapshotUsage {
                    id: id.clone(),
                    size_bytes: 1024,
                    expires_at_ms: None,
                    status: "created".into(),
                })
                .collect();
            Ok((snapshots, !self.snapshots_incomplete))
        })
    }
}

pub(super) const NAME: &str = "tg-vercel-test";

pub(super) fn spec(max_instances: u32) -> VercelSpec {
    VercelSpec {
        api_base: String::new(),
        token: VercelToken::new("vcp_test_token".into()),
        credential_ref: "VERCEL_TOKEN".into(),
        scope: Scope {
            team_id: "team_test".into(),
            project_id: "prj_test".into(),
        },
        name: NAME.into(),
        vcpus: 2,
        image: None,
        region: None,
        max_instances,
        max_lifetime_secs: 0,
        interactive_host_suffixes: Vec::new(),
        model_credentials: thegn_core::config::ModelCredentials::None,
        egress: Vec::new(),
    }
}

pub(super) fn provider(fake: &Arc<FakeApi>, ledger: &std::path::Path, cap: u32) -> VercelProvider {
    let api: Arc<dyn Api> = fake.clone();
    VercelProvider::with_client_for_test(spec(cap), api, ledger.to_path_buf())
        .expect("test provider admits its spec")
}

/// [`provider`] for an env whose resolved egress is `egress`.
fn provider_with_egress(
    fake: &Arc<FakeApi>,
    ledger: &std::path::Path,
    egress: &[&str],
) -> VercelProvider {
    let mut spec = spec(2);
    spec.egress = egress.iter().map(|h| (*h).to_string()).collect();
    let api: Arc<dyn Api> = fake.clone();
    VercelProvider::with_client_for_test(spec, api, ledger.to_path_buf())
        .expect("test provider admits its spec")
}

/// Whether the last policy sent for [`NAME`] lists `host`.
pub(super) fn allows(fake: &FakeApi, host: &str) -> bool {
    fake.policies
        .lock()
        .unwrap()
        .get(NAME)
        .and_then(|policy| policy["allowedDomains"].as_array())
        .is_some_and(|domains| domains.iter().any(|d| d == host))
}

pub(super) fn view(name: &str, status: SessionStatus, session: Option<&str>) -> SandboxView {
    SandboxView {
        name: name.into(),
        status,
        session_id: session.map(str::to_string),
        vcpus: Some(2),
        region: Some("iad1".into()),
        created_at_ms: Some(1_700_000_000_000),
        expires_at_ms: None,
        tags: BTreeMap::new(),
        cwd: None,
    }
}

/// A listed sandbox carrying this controller's ownership tag.
pub(super) fn tagged(name: &str, controller: &str) -> SandboxView {
    let mut tags = policy::tags_for(controller, "owner", "host");
    if tags.is_empty() {
        tags.insert("thegn-controller".into(), controller.into());
    }
    SandboxView {
        tags,
        ..view(name, SessionStatus::Running, Some("sess_x"))
    }
}

pub(super) fn ledger_record(name: &str, state: &str) -> registry::VpsRecord {
    registry::VpsRecord {
        name: name.into(),
        provider: LEDGER_PROVIDER.into(),
        state: state.into(),
        instance_id: String::new(),
        ip: String::new(),
        created_at: thegn_core::util::now(),
        intent_id: None,
        owner: String::new(),
        account: String::new(),
        worktree: String::new(),
    }
}

#[tokio::test]
async fn create_at_cap_is_refused_before_any_http_call() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let mut first = ledger_record("tg-vercel-a", "parked");
    first.worktree = "/worktree/alpha".into();
    registry::write_at(ledger.path(), &first).unwrap();
    let mut second = ledger_record("tg-vercel-b", "ready");
    second.worktree = "/worktree/beta".into();
    registry::write_at(ledger.path(), &second).unwrap();
    let fake = Arc::new(FakeApi::default());
    let error = provider(&fake, ledger.path(), 2)
        .create()
        .await
        .unwrap_err();
    let refusal = format!("{error:#}");
    assert!(refusal.contains("max_instances = 2"), "{refusal}");
    assert!(refusal.contains("tg-vercel-a"), "{refusal}");
    assert!(refusal.contains("/worktree/alpha"), "{refusal}");
    assert!(refusal.contains("state: parked"), "{refusal}");
    assert!(refusal.contains("age:"), "{refusal}");
    assert!(refusal.contains("tg-vercel-b"), "{refusal}");
    assert!(refusal.contains("/worktree/beta"), "{refusal}");
    assert!(
        refusal.contains("thegn env down --worktree <path>"),
        "{refusal}"
    );
    assert!(
        refusal.contains("stopped or parked sandboxes still count"),
        "{refusal}"
    );
    assert!(
        fake.calls().is_empty(),
        "no request at cap: {:?}",
        fake.calls()
    );
    assert!(registry::read_at(ledger.path(), NAME).is_none());
}

#[tokio::test]
async fn remote_tagged_sandboxes_count_against_the_hard_cap() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let controller = crate::vps::controller::controller_id().unwrap();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.pages.lock().unwrap().push_back((
        vec![
            tagged("tg-other-host-a", &controller),
            tagged("tg-other-host-b", &controller),
            // Another controller's sandbox is not ours and does not count.
            tagged("tg-foreign", "some-other-controller"),
        ],
        None,
    ));
    let error = provider(&fake, ledger.path(), 2)
        .create()
        .await
        .unwrap_err();
    assert!(error.to_string().contains("max_instances = 2"), "{error:#}");
    assert_eq!(fake.count("create"), 0, "{:?}", fake.calls());
    assert!(registry::read_at(ledger.path(), NAME).is_none());
}

#[tokio::test]
async fn create_4xx_clears_the_intent() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    *fake.create.lock().unwrap() = Some(Err(
        "vercel POST /v2/sandboxes failed (400 Bad Request)".into()
    ));
    let error = provider(&fake, ledger.path(), 2)
        .create()
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("400"), "{error:#}");
    assert_eq!(fake.count("create"), 1);
    assert_eq!(fake.count("delete"), 0, "a refused create made nothing");
    assert!(
        registry::read_at(ledger.path(), NAME).is_none(),
        "a definite 4xx must clear the intent"
    );
}

#[tokio::test]
async fn failure_after_create_with_failed_delete_keeps_the_record() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let controller = crate::vps::controller::controller_id().unwrap();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi {
        delete_fails: true,
        ..FakeApi::default()
    });
    fake.gets
        .lock()
        .unwrap()
        .push_back(Some(tagged(NAME, &controller)));
    *fake.create.lock().unwrap() = Some(Err("vercel: connection reset by peer".into()));
    provider(&fake, ledger.path(), 2)
        .create()
        .await
        .unwrap_err();
    assert_eq!(
        fake.count("delete"),
        1,
        "cleanup DELETE fires: {:?}",
        fake.calls()
    );
    let kept = registry::read_at(ledger.path(), NAME).expect("intent kept for reconciliation");
    assert_eq!(kept.state, "creating");
    assert_eq!(kept.provider, "vercel");
}

#[tokio::test]
async fn failure_after_create_with_landed_delete_clears_the_record() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let controller = crate::vps::controller::controller_id().unwrap();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.gets
        .lock()
        .unwrap()
        .push_back(Some(tagged(NAME, &controller)));
    fake.gets.lock().unwrap().push_back(None);
    *fake.create.lock().unwrap() = Some(Err("vercel: request timed out".into()));
    provider(&fake, ledger.path(), 2)
        .create()
        .await
        .unwrap_err();
    assert_eq!(fake.count("delete"), 1);
    assert!(registry::read_at(ledger.path(), NAME).is_none());
}

/// THE-4153: after an ambiguous POST, an absent sandbox may still appear, so
/// the intent stays for the reaper's stale-`creating` sweep.
#[tokio::test]
async fn ambiguous_create_with_absent_sandbox_keeps_the_creating_intent() {
    let _state = thegn_core::testenv::IsolatedState::new();
    for failure in [
        "vercel: request timed out",
        "vercel POST /v2/sandboxes failed (503 Service Unavailable)",
    ] {
        let ledger = tempfile::tempdir().unwrap();
        // No queued GET: every lookup answers absent (the 404).
        let fake = Arc::new(FakeApi::default());
        *fake.create.lock().unwrap() = Some(Err(failure.into()));
        provider(&fake, ledger.path(), 2)
            .create()
            .await
            .unwrap_err();
        assert_eq!(fake.count("create"), 1, "{failure}: {:?}", fake.calls());
        assert_eq!(fake.count("get"), 1, "{failure}: {:?}", fake.calls());
        assert_eq!(fake.count("delete"), 0, "{failure}: {:?}", fake.calls());
        let kept = registry::read_at(ledger.path(), NAME)
            .unwrap_or_else(|| panic!("{failure}: the intent must survive"));
        assert_eq!(kept.state, "creating", "{failure}");
        assert_eq!(kept.provider, "vercel", "{failure}");
    }
}

/// THE-4153 review: a same-name retry must not overwrite the unresolved
/// `creating` intent, even with spare capacity, and must not POST again.
#[tokio::test]
async fn same_name_retry_preserves_an_unresolved_creating_intent() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    *fake.create.lock().unwrap() = Some(Err("vercel: request timed out".into()));
    provider(&fake, ledger.path(), 2)
        .create()
        .await
        .unwrap_err();
    let original = registry::read_at(ledger.path(), NAME).expect("intent kept");
    assert_eq!(original.state, "creating");

    *fake.create.lock().unwrap() = Some(Err("vercel create failed (400 Bad Request)".into()));
    provider(&fake, ledger.path(), 2)
        .create()
        .await
        .unwrap_err();
    assert_eq!(
        fake.count("create"),
        1,
        "no second POST: {:?}",
        fake.calls()
    );
    assert_eq!(registry::read_at(ledger.path(), NAME), Some(original));
}

#[tokio::test]
async fn ambiguous_create_keeps_the_intent_when_the_sandbox_is_not_visible_yet() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let controller = crate::vps::controller::controller_id().unwrap();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    {
        let mut gets = fake.gets.lock().unwrap();
        gets.push_back(None);
        gets.push_back(Some(tagged(NAME, &controller)));
    }
    *fake.create.lock().unwrap() = Some(Err(
        "vercel POST /v2/sandboxes failed (503 Service Unavailable)".into(),
    ));

    provider(&fake, ledger.path(), 2)
        .create()
        .await
        .unwrap_err();

    assert_eq!(fake.count("delete"), 0, "{:?}", fake.calls());
    let kept = registry::read_at(ledger.path(), NAME).expect("intent survives an unconfirmed 404");
    assert_eq!(kept.state, "creating");
    assert_eq!(kept.provider, "vercel");
    assert!(fake.get(NAME, false).await.unwrap().is_some());
}

#[tokio::test]
async fn cleanup_never_deletes_an_untagged_sandbox() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    *fake.create.lock().unwrap() = Some(Err("vercel: request timed out".into()));
    fake.gets
        .lock()
        .unwrap()
        .push_back(Some(tagged(NAME, "other-controller")));
    provider(&fake, ledger.path(), 2)
        .create()
        .await
        .unwrap_err();
    assert_eq!(fake.count("delete"), 0, "{:?}", fake.calls());
    assert_eq!(fake.count("delete_snapshot"), 0, "{:?}", fake.calls());
    assert!(registry::read_at(ledger.path(), NAME).is_some());
}

#[tokio::test]
async fn create_conflict_keeps_the_record() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    *fake.create.lock().unwrap() = Some(Err("vercel create failed (409 Conflict)".into()));
    provider(&fake, ledger.path(), 2)
        .create()
        .await
        .unwrap_err();
    // A 409 means the name exists already: it is never deleted, and the
    // intent stays for reconciliation.
    assert_eq!(fake.count("delete"), 0, "{:?}", fake.calls());
    assert!(registry::read_at(ledger.path(), NAME).is_some());
}

#[tokio::test]
async fn create_conflict_adopts_our_tagged_sandbox() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let controller = crate::vps::controller::controller_id().unwrap();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.by_name
        .lock()
        .unwrap()
        .insert(NAME.into(), tagged(NAME, &controller));
    *fake.create.lock().unwrap() = Some(Err("vercel create failed (409 Conflict)".into()));
    let handle = provider(&fake, ledger.path(), 2).create().await.unwrap();
    assert_eq!(handle.id, NAME);
    let ExecKind::Command(argv) = handle.exec else {
        panic!("vercel rides the self-bridge");
    };
    assert_eq!(&argv[1..], ["vercel-exec", NAME, "--"]);
    let record = registry::read_at(ledger.path(), NAME).expect("ready record");
    assert_eq!(record.state, "ready");
    assert_eq!(record.instance_id, NAME);
    assert_eq!(fake.count("delete"), 0, "{:?}", fake.calls());
    assert_eq!(fake.count("policy"), 1, "{:?}", fake.calls());
    assert_eq!(
        fake.policies.lock().unwrap().get(NAME),
        Some(&thegn_core::vercel::api::network_policy_body(&[]))
    );
}

#[tokio::test]
async fn create_conflict_with_untagged_or_foreign_sandbox_is_refused() {
    for foreign in [
        view(NAME, SessionStatus::Running, Some("s")),
        tagged(NAME, "other-controller"),
    ] {
        let _state = thegn_core::testenv::IsolatedState::new();
        let ledger = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeApi::default());
        fake.by_name.lock().unwrap().insert(NAME.into(), foreign);
        *fake.create.lock().unwrap() = Some(Err("vercel create failed (409 Conflict)".into()));
        let error = provider(&fake, ledger.path(), 2)
            .create()
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("already exists"), "{error:#}");
        let record = registry::read_at(ledger.path(), NAME).expect("intent kept");
        assert_eq!(record.state, "creating");
        assert_eq!(fake.count("delete"), 0, "{:?}", fake.calls());
        assert_eq!(fake.count("policy"), 0, "{:?}", fake.calls());
    }
}

#[tokio::test]
async fn create_records_ready_and_returns_the_bridge_handle() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    *fake.create.lock().unwrap() = Some(Ok(view(NAME, SessionStatus::Running, Some("sess_1"))));
    let handle = provider(&fake, ledger.path(), 2).create().await.unwrap();
    assert_eq!(handle.id, NAME);
    let ExecKind::Command(argv) = handle.exec else {
        panic!("vercel rides the self-bridge");
    };
    assert_eq!(&argv[1..], ["vercel-exec", NAME, "--"]);
    let record = registry::read_at(ledger.path(), NAME).expect("ready record");
    assert_eq!(record.state, "ready");
    assert_eq!(record.instance_id, NAME);
    assert_eq!(record.created_at, 1_700_000_000);
    assert!(record.account.starts_with("acct1-"));
}

#[tokio::test]
async fn destroy_deletes_the_snapshots() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let controller = crate::vps::controller::controller_id().unwrap();
    let ledger = tempfile::tempdir().unwrap();
    registry::write_at(ledger.path(), &ledger_record(NAME, "ready")).unwrap();
    let fake = Arc::new(FakeApi {
        snapshots: vec!["snap_1".into(), "snap_2".into(), "snap_3".into()],
        ..FakeApi::default()
    });
    fake.gets
        .lock()
        .unwrap()
        .push_back(Some(tagged(NAME, &controller)));
    fake.gets.lock().unwrap().push_back(None);
    provider(&fake, ledger.path(), 2)
        .destroy(NAME)
        .await
        .unwrap();
    assert_eq!(
        fake.calls(),
        [
            format!("get {NAME}"),
            format!("delete {NAME}"),
            format!("get {NAME}"),
            format!("snapshots {NAME}"),
            "delete_snapshot snap_1".to_string(),
            "delete_snapshot snap_2".to_string(),
            "delete_snapshot snap_3".to_string(),
        ]
    );
    assert!(registry::read_at(ledger.path(), NAME).is_none());
}

/// A sandbox already absent from this account whose ledger record another
/// Vercel account wrote (here: the env's project id changed after create) is
/// not ours to clean: its snapshots by name in this project are left alone and
/// the record survives `destroy` for the account that can still see it.
#[tokio::test]
async fn destroy_of_an_absent_sandbox_refuses_another_accounts_record() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let mut foreign = ledger_record(NAME, "ready");
    foreign.account = "acct1-another-project".into();
    registry::write_at(ledger.path(), &foreign).unwrap();
    let fake = Arc::new(FakeApi {
        snapshots: vec!["snap_1".into()],
        ..FakeApi::default()
    });
    fake.gets.lock().unwrap().push_back(None);
    let error = provider(&fake, ledger.path(), 2)
        .destroy(NAME)
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("another vercel account"),
        "{error:#}"
    );
    assert_eq!(fake.count("snapshots"), 0, "{:?}", fake.calls());
    assert_eq!(fake.count("delete_snapshot"), 0, "{:?}", fake.calls());
    let kept = registry::read_at(ledger.path(), NAME).expect("record kept");
    assert_eq!(kept.account, "acct1-another-project");

    // This account's own record still clears the snapshots and the record.
    let fake = Arc::new(FakeApi {
        snapshots: vec!["snap_1".into()],
        ..FakeApi::default()
    });
    fake.gets.lock().unwrap().push_back(None);
    let own = provider(&fake, ledger.path(), 2);
    let mut mine = ledger_record(NAME, "ready");
    mine.account = own.account().unwrap();
    registry::write_at(ledger.path(), &mine).unwrap();
    own.destroy(NAME).await.unwrap();
    assert_eq!(fake.count("delete_snapshot"), 1, "{:?}", fake.calls());
    assert!(registry::read_at(ledger.path(), NAME).is_none());
}

/// A same-name record owned by another provider is never overwritten or
/// removed by a Vercel destroy, even when the Vercel name is absent.
#[tokio::test]
async fn destroy_of_an_absent_sandbox_refuses_a_foreign_provider_record() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let mut foreign = ledger_record(NAME, "ready");
    foreign.provider = "sprites".into();
    registry::write_at(ledger.path(), &foreign).unwrap();
    let fake = Arc::new(FakeApi {
        snapshots: vec!["snap_1".into()],
        ..FakeApi::default()
    });
    fake.gets.lock().unwrap().push_back(None);
    let error = provider(&fake, ledger.path(), 2)
        .destroy(NAME)
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("provider sprites"),
        "{error:#}"
    );
    assert_eq!(fake.count("delete"), 0, "{:?}", fake.calls());
    assert_eq!(fake.count("snapshots"), 0, "{:?}", fake.calls());
    assert_eq!(fake.count("delete_snapshot"), 0, "{:?}", fake.calls());
    assert_eq!(registry::read_at(ledger.path(), NAME), Some(foreign));
}

/// A present controller-tagged sandbox does not make a foreign-account ledger
/// record ours to delete: refuse before DELETE or snapshot cleanup.
#[tokio::test]
async fn destroy_of_a_present_sandbox_refuses_a_foreign_accounts_record() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let controller = crate::vps::controller::controller_id().unwrap();
    let ledger = tempfile::tempdir().unwrap();
    let mut foreign = ledger_record(NAME, "ready");
    foreign.account = "acct1-another-project".into();
    registry::write_at(ledger.path(), &foreign).unwrap();
    let fake = Arc::new(FakeApi {
        snapshots: vec!["snap_1".into()],
        ..FakeApi::default()
    });
    fake.gets
        .lock()
        .unwrap()
        .push_back(Some(tagged(NAME, &controller)));
    let error = provider(&fake, ledger.path(), 2)
        .destroy(NAME)
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("another vercel account"),
        "{error:#}"
    );
    assert_eq!(fake.count("delete"), 0, "{:?}", fake.calls());
    assert_eq!(fake.count("snapshots"), 0, "{:?}", fake.calls());
    assert_eq!(fake.count("delete_snapshot"), 0, "{:?}", fake.calls());
    assert_eq!(registry::read_at(ledger.path(), NAME), Some(foreign));
}

/// A malformed ledger entry is not absence: destroy refuses before touching
/// the remote sandbox or snapshots and leaves the file intact.
#[tokio::test]
async fn destroy_refuses_a_malformed_ledger_record() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let controller = crate::vps::controller::controller_id().unwrap();
    let ledger = tempfile::tempdir().unwrap();
    std::fs::write(ledger.path().join(format!("{NAME}.json")), b"not json").unwrap();
    let fake = Arc::new(FakeApi {
        snapshots: vec!["snap_1".into()],
        ..FakeApi::default()
    });
    fake.gets
        .lock()
        .unwrap()
        .push_back(Some(tagged(NAME, &controller)));
    let error = provider(&fake, ledger.path(), 2)
        .destroy(NAME)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("malformed"), "{error:#}");
    assert_eq!(fake.count("delete"), 0, "{:?}", fake.calls());
    assert_eq!(fake.count("snapshots"), 0, "{:?}", fake.calls());
    assert_eq!(fake.count("delete_snapshot"), 0, "{:?}", fake.calls());
    assert_eq!(
        std::fs::read(ledger.path().join(format!("{NAME}.json"))).unwrap(),
        b"not json"
    );
}

/// A replacement record published while destroy cleans snapshots survives:
/// retirement matches only the record captured before cleanup.
#[tokio::test]
async fn destroy_keeps_a_replacement_record_published_during_cleanup() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let controller = crate::vps::controller::controller_id().unwrap();
    let ledger = tempfile::tempdir().unwrap();
    let original_provider = provider(&Arc::new(FakeApi::default()), ledger.path(), 2);
    let mut original = ledger_record(NAME, "ready");
    original.account = original_provider.account().unwrap();
    registry::write_at(ledger.path(), &original).unwrap();
    let pause = Arc::new(tokio::sync::Notify::new());
    let fake = Arc::new(FakeApi {
        snapshots: vec!["snap_1".into()],
        snapshots_pause: Mutex::new(Some(pause.clone())),
        ..FakeApi::default()
    });
    {
        let mut gets = fake.gets.lock().unwrap();
        gets.push_back(Some(tagged(NAME, &controller)));
        gets.push_back(None);
    }
    let destroy = {
        let p = Arc::new(provider(&fake, ledger.path(), 2));
        tokio::spawn(async move { p.destroy(NAME).await })
    };
    while fake.count("snapshots") == 0 {
        tokio::task::yield_now().await;
    }
    let mut replacement = ledger_record(NAME, "creating");
    replacement.account = "acct1-replacement".into();
    registry::write_at(ledger.path(), &replacement).unwrap();
    pause.notify_one();
    destroy.await.unwrap().unwrap();
    assert_eq!(fake.count("delete_snapshot"), 1, "{:?}", fake.calls());
    assert_eq!(registry::read_at(ledger.path(), NAME), Some(replacement));
}

/// Failed-create cleanup captures the intent before DELETE and snapshots, so
/// a replacement record published during cleanup survives its retirement.
#[tokio::test]
async fn failed_create_cleanup_keeps_a_replacement_record_published_during_cleanup() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let controller = crate::vps::controller::controller_id().unwrap();
    let ledger = tempfile::tempdir().unwrap();
    let pause = Arc::new(tokio::sync::Notify::new());
    let fake = Arc::new(FakeApi {
        snapshots: vec!["snap_1".into()],
        snapshots_pause: Mutex::new(Some(pause.clone())),
        ..FakeApi::default()
    });
    *fake.create.lock().unwrap() = Some(Err("vercel: connection reset by peer".into()));
    {
        let mut gets = fake.gets.lock().unwrap();
        gets.push_back(Some(tagged(NAME, &controller)));
        gets.push_back(None);
    }
    let create = {
        let p = Arc::new(provider(&fake, ledger.path(), 2));
        tokio::spawn(async move { p.create().await })
    };
    while fake.count("snapshots") == 0 {
        tokio::task::yield_now().await;
    }
    let mut replacement = ledger_record(NAME, "creating");
    replacement.account = "acct1-replacement".into();
    registry::write_at(ledger.path(), &replacement).unwrap();
    pause.notify_one();
    let error = create.await.unwrap().unwrap_err();
    assert!(
        format!("{error:#}").contains("connection reset"),
        "{error:#}"
    );
    assert_eq!(registry::read_at(ledger.path(), NAME), Some(replacement));
}

#[tokio::test]
async fn delete_with_an_incomplete_snapshot_listing_deletes_what_it_saw_and_errs() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let controller = crate::vps::controller::controller_id().unwrap();
    let ledger = tempfile::tempdir().unwrap();
    registry::write_at(ledger.path(), &ledger_record(NAME, "ready")).unwrap();
    let fake = Arc::new(FakeApi {
        snapshots: vec!["snap_1".into(), "snap_2".into()],
        snapshots_incomplete: true,
        ..FakeApi::default()
    });
    fake.gets
        .lock()
        .unwrap()
        .push_back(Some(tagged(NAME, &controller)));
    fake.gets.lock().unwrap().push_back(None);

    let error = provider(&fake, ledger.path(), 2)
        .destroy(NAME)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("did not finish"), "{error:#}");
    assert_eq!(fake.count("delete_snapshot"), 2, "{:?}", fake.calls());
    assert!(registry::read_at(ledger.path(), NAME).is_some());
}

#[tokio::test]
async fn destroy_keeps_the_record_while_the_sandbox_is_still_listed() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let controller = crate::vps::controller::controller_id().unwrap();
    let ledger = tempfile::tempdir().unwrap();
    registry::write_at(ledger.path(), &ledger_record(NAME, "ready")).unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.gets
        .lock()
        .unwrap()
        .push_back(Some(tagged(NAME, &controller)));

    let error = provider(&fake, ledger.path(), 2)
        .destroy(NAME)
        .await
        .unwrap_err();

    assert!(format!("{error:#}").contains("still present"), "{error:#}");
    assert!(registry::read_at(ledger.path(), NAME).is_some());
    assert_eq!(fake.count("snapshots"), 0, "{:?}", fake.calls());
}

#[tokio::test]
async fn destroy_confirms_absence_before_forgetting() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let controller = crate::vps::controller::controller_id().unwrap();
    let ledger = tempfile::tempdir().unwrap();
    registry::write_at(ledger.path(), &ledger_record(NAME, "ready")).unwrap();
    let fake = Arc::new(FakeApi::default());
    {
        let mut gets = fake.gets.lock().unwrap();
        gets.push_back(Some(tagged(NAME, &controller)));
        gets.push_back(Some(tagged(NAME, &controller)));
        gets.push_back(None);
    }

    provider(&fake, ledger.path(), 2)
        .destroy(NAME)
        .await
        .unwrap();

    assert!(registry::read_at(ledger.path(), NAME).is_none());
    assert_eq!(fake.count("get"), 3, "{:?}", fake.calls());
}

#[tokio::test]
async fn wake_never_on_a_stopped_sandbox_errors_without_resuming() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.gets
        .lock()
        .unwrap()
        .push_back(Some(view(NAME, SessionStatus::Stopped, None)));
    let p = provider(&fake, ledger.path(), 2);
    let error = p.session_for(NAME, Wake::Never).await.unwrap_err();
    assert_eq!(error.to_string(), STOPPED_TEXT);
    let error = p
        .run_exec(NAME, &["true".to_string()], None, &[], Wake::Never)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), STOPPED_TEXT);
    assert_eq!(fake.count("resume"), 0, "{:?}", fake.calls());
    assert_eq!(fake.count("run"), 0);
}

#[tokio::test]
async fn wake_allow_resumes_a_stopped_sandbox() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.gets
        .lock()
        .unwrap()
        .push_back(Some(view(NAME, SessionStatus::Stopped, None)));
    *fake.resume.lock().unwrap() = Some(view(NAME, SessionStatus::Running, Some("sess_2")));
    let p = provider(&fake, ledger.path(), 2);
    assert_eq!(p.session_for(NAME, Wake::Allow).await.unwrap(), "sess_2");
    assert_eq!(fake.count("resume"), 1);
}

#[tokio::test]
async fn resume_of_an_expired_snapshot_is_refused_and_nothing_is_deleted() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi {
        resume_expired: true,
        ..FakeApi::default()
    });
    fake.gets
        .lock()
        .unwrap()
        .push_back(Some(view(NAME, SessionStatus::Stopped, None)));

    let error = provider(&fake, ledger.path(), 2)
        .session_for(NAME, Wake::Allow)
        .await
        .unwrap_err();
    assert!(
        error.downcast_ref::<client::SnapshotExpired>().is_some(),
        "{error:#}"
    );
    assert_eq!(fake.count("resume"), 1, "{:?}", fake.calls());
    assert_eq!(fake.count("delete"), 0, "{:?}", fake.calls());
}

#[tokio::test(start_paused = true)]
async fn run_exec_extends_the_session_during_a_long_command() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.by_name.lock().unwrap().insert(
        NAME.into(),
        view(NAME, SessionStatus::Running, Some("sess_1")),
    );
    *fake.run_delay.lock().unwrap() = Some(std::time::Duration::from_secs(12 * 60));

    // Keep the fixed view() timestamp inside the lifetime ceiling so this
    // test exercises the extension rather than the ceiling warning path.
    let mut test_spec = spec(2);
    test_spec.max_lifetime_secs = 10 * 365 * 24 * 60 * 60;
    let api: Arc<dyn Api> = fake.clone();
    let p = VercelProvider::with_client_for_test(test_spec, api, ledger.path().into())
        .expect("test provider admits its spec");
    let task = tokio::spawn(async move {
        p.run_exec(NAME, &["true".to_string()], None, &[], Wake::Allow)
            .await
    });
    tokio::task::yield_now().await;
    tokio::time::advance(std::time::Duration::from_secs(12 * 60)).await;

    let (code, _) = task.await.unwrap().unwrap();
    assert_eq!(code, 0);
    assert_eq!(fake.count("extend"), 1, "{:?}", fake.calls());
}

/// A provider with a lifetime ceiling far enough out for the fixed `view()`
/// creation time, so only the expiry decides whether an extend is due.
fn extendable_provider(fake: &Arc<FakeApi>, ledger: &std::path::Path) -> VercelProvider {
    let mut test_spec = spec(2);
    test_spec.max_lifetime_secs = 10 * 365 * 24 * 60 * 60;
    let api: Arc<dyn Api> = fake.clone();
    VercelProvider::with_client_for_test(test_spec, api, ledger.to_path_buf())
        .expect("test provider admits its spec")
}

/// A tracked expiry with no report behind it.
fn guessed(session: &str, at_ms: i64) -> Expiry {
    Expiry {
        session: session.into(),
        guess_ms: at_ms,
        reported_ms: None,
        extended_ms: None,
    }
}

/// The tracked session and expiry of `NAME`.
fn tracked(p: &VercelProvider) -> (String, i64) {
    let expiry = p.expiry.lock().unwrap();
    let known = expiry.get(NAME).expect("tracked session");
    (known.session.clone(), known.at_ms())
}

/// A create or resume that omits the expiry leaves a guess. The first report
/// replaces it, even when it is much sooner.
#[tokio::test(start_paused = true)]
async fn a_reported_expiry_replaces_the_guess() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.by_name.lock().unwrap().insert(
        NAME.into(),
        SandboxView {
            expires_at_ms: Some(now_ms() + 4 * 60 * 1000),
            ..view(NAME, SessionStatus::Running, Some("sess_1"))
        },
    );
    *fake.run_delay.lock().unwrap() = Some(Duration::from_secs(1));
    let p = extendable_provider(&fake, ledger.path());
    p.remember_session(NAME, "sess_1", true, None);

    p.run_exec(NAME, &["true".to_string()], None, &[], Wake::Allow)
        .await
        .unwrap();
    assert_eq!(fake.count("extend"), 1, "{:?}", fake.calls());
}

/// A GET that already shows the extended timeout while the extend reply is
/// still pending must not make the extension count twice.
#[tokio::test]
async fn a_report_during_a_pending_extend_counts_it_once() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    let before = now_ms() + 7 * 60 * 1000;
    let after = before + i64::try_from(policy::EXTEND_STEP_MS).unwrap();
    fake.by_name.lock().unwrap().insert(
        NAME.into(),
        SandboxView {
            expires_at_ms: Some(before),
            ..view(NAME, SessionStatus::Running, Some("sess_1"))
        },
    );
    let pause = Arc::new(tokio::sync::Notify::new());
    *fake.extend_pause.lock().unwrap() = Some(pause.clone());
    let p = Arc::new(extendable_provider(&fake, ledger.path()));
    let extender = p.clone();
    let task = tokio::spawn(async move { extender.extend_if_due(NAME).await });
    while fake.count("extend") == 0 {
        tokio::task::yield_now().await;
    }
    fake.by_name
        .lock()
        .unwrap()
        .get_mut(NAME)
        .unwrap()
        .expires_at_ms = Some(after);
    assert_eq!(p.extend_if_due(NAME).await.unwrap(), None);
    pause.notify_one();

    assert_eq!(task.await.unwrap().unwrap(), Some(policy::EXTEND_STEP_MS));
    assert_eq!(tracked(&p).1, after);
    assert_eq!(fake.count("extend"), 1, "{:?}", fake.calls());
}

/// Every chrome read is a fresh `vercel-exec` process that knows no expiry for
/// the session. However slow the read, it must not buy session time.
#[tokio::test(start_paused = true)]
async fn slow_capture_execs_from_fresh_providers_never_extend() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.by_name.lock().unwrap().insert(
        NAME.into(),
        view(NAME, SessionStatus::Running, Some("sess_1")),
    );
    // Longer than two check intervals, so a delayed first check is caught too.
    *fake.run_delay.lock().unwrap() = Some(Duration::from_secs(policy::EXTEND_CHECK_SECS * 2 + 1));

    for _ in 0..10 {
        let (code, _) = extendable_provider(&fake, ledger.path())
            .run_exec(NAME, &["true".to_string()], None, &[], Wake::Never)
            .await
            .unwrap();
        assert_eq!(code, 0);
    }
    assert_eq!(fake.count("run"), 10);
    assert_eq!(fake.count("extend"), 0, "{:?}", fake.calls());
    assert_eq!(fake.count("get"), 10, "one session lookup per read");
}

/// A session whose reported expiry is far off is not extended or even checked
/// at the start of an exec; the first check comes one interval in.
#[tokio::test(start_paused = true)]
async fn provisioning_exec_on_a_fresh_session_delays_the_first_check() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.by_name.lock().unwrap().insert(
        NAME.into(),
        SandboxView {
            expires_at_ms: Some(now_ms() + 25 * 60 * 1000),
            ..view(NAME, SessionStatus::Running, Some("sess_1"))
        },
    );
    let p = extendable_provider(&fake, ledger.path());
    let argv = ["true".to_string()];

    let interval = Duration::from_secs(policy::EXTEND_CHECK_SECS);
    *fake.run_delay.lock().unwrap() = Some(interval - Duration::from_secs(1));
    p.run_exec(NAME, &argv, None, &[], Wake::Allow)
        .await
        .unwrap();
    assert_eq!(fake.count("get"), 1, "no check: {:?}", fake.calls());

    *fake.run_delay.lock().unwrap() = Some(interval + Duration::from_secs(1));
    p.run_exec(NAME, &argv, None, &[], Wake::Allow)
        .await
        .unwrap();
    assert_eq!(fake.count("get"), 3, "one check: {:?}", fake.calls());
    assert_eq!(fake.count("extend"), 0, "{:?}", fake.calls());
}

/// The delayed check still extends once the session has become due.
#[tokio::test(start_paused = true)]
async fn provisioning_exec_extends_once_at_the_delayed_check() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    // `now_ms` is wall-clock while tokio time is paused, so the session "ages"
    // by rewriting the tracked expiry before the check fires.
    fake.by_name.lock().unwrap().insert(
        NAME.into(),
        SandboxView {
            expires_at_ms: Some(now_ms() + 12 * 60 * 1000),
            ..view(NAME, SessionStatus::Running, Some("sess_1"))
        },
    );
    *fake.run_delay.lock().unwrap() = Some(Duration::from_secs(policy::EXTEND_CHECK_SECS * 2 + 1));
    let p = Arc::new(extendable_provider(&fake, ledger.path()));
    let runner = p.clone();
    let task = tokio::spawn(async move {
        runner
            .run_exec(NAME, &["true".to_string()], None, &[], Wake::Allow)
            .await
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(fake.count("run"), 1);
    assert_eq!(fake.count("extend"), 0, "{:?}", fake.calls());
    let aged = now_ms() + 7 * 60 * 1000;
    fake.by_name
        .lock()
        .unwrap()
        .get_mut(NAME)
        .unwrap()
        .expires_at_ms = Some(aged);
    p.expiry
        .lock()
        .unwrap()
        .insert(NAME.into(), guessed("sess_1", aged));

    task.await.unwrap().unwrap();
    assert_eq!(fake.count("extend"), 1, "{:?}", fake.calls());
}

/// The reported expiry seeds the estimate and may move it later (another
/// process extended), never earlier (a reply older than our own extend).
#[tokio::test]
async fn reported_expiry_only_moves_the_estimate_forward() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    let p = provider(&fake, ledger.path(), 2);
    let est = || tracked(&p).1;
    let base = now_ms() + 60_000;
    p.remember_session(NAME, "sess_1", true, Some(base));
    assert_eq!(est(), base);
    p.remember_session(NAME, "sess_1", false, Some(base + 5));
    assert_eq!(est(), base + 5);
    p.remember_session(NAME, "sess_1", false, Some(base - 5));
    assert_eq!(est(), base + 5);
    p.remember_session(NAME, "sess_1", false, None);
    assert_eq!(est(), base + 5);
    // A replacement session starts over from its own report.
    p.remember_session(NAME, "sess_2", false, Some(base - 5));
    assert_eq!(est(), base - 5);
}

/// The plan ceiling bounds one session: after a resume (a new session id) the
/// sandbox extends again instead of staying latched for the process lifetime.
#[tokio::test]
async fn extension_ceiling_is_per_session_not_per_sandbox() {
    // CEILING_WARNED is process-global: use a name no other test touches.
    const CEILING_NAME: &str = "tg-vercel-ceiling-session";
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi {
        extend_at_ceiling: true,
        ..FakeApi::default()
    });
    let mut first_view = view(CEILING_NAME, SessionStatus::Running, Some("sess_1"));
    first_view.created_at_ms = Some(now_ms() - 60_000);
    fake.by_name
        .lock()
        .unwrap()
        .insert(CEILING_NAME.into(), first_view);
    let mut test_spec = spec(2);
    test_spec.max_lifetime_secs = 10 * 365 * 24 * 60 * 60;
    let api: Arc<dyn Api> = fake.clone();
    let p = VercelProvider::with_client_for_test(test_spec, api, ledger.path().into())
        .expect("test provider admits its spec");

    assert_eq!(p.extend_if_due(CEILING_NAME).await.unwrap(), None);
    assert_eq!(p.extend_if_due(CEILING_NAME).await.unwrap(), None);
    assert_eq!(
        fake.count("extend"),
        1,
        "latched for sess_1: {:?}",
        fake.calls()
    );

    // The sandbox stopped and resumed: a fresh session with its own ceiling.
    let mut second_view = view(CEILING_NAME, SessionStatus::Running, Some("sess_2"));
    second_view.created_at_ms = Some(now_ms() - 60_000);
    fake.by_name
        .lock()
        .unwrap()
        .insert(CEILING_NAME.into(), second_view);
    assert_eq!(p.extend_if_due(CEILING_NAME).await.unwrap(), None);
    assert!(
        fake.calls()
            .iter()
            .any(|call| call.starts_with("extend sess_2 ")),
        "the new session is extended again: {:?}",
        fake.calls()
    );
    let extend_count = fake.count("extend");
    assert_eq!(p.extend_if_due(CEILING_NAME).await.unwrap(), None);
    assert_eq!(fake.count("extend"), extend_count, "sess_2 remains latched");

    p.forget_session(CEILING_NAME);
    let mut third_view = view(CEILING_NAME, SessionStatus::Running, Some("sess_3"));
    third_view.created_at_ms = Some(now_ms() - 60_000);
    fake.by_name
        .lock()
        .unwrap()
        .insert(CEILING_NAME.into(), third_view);
    assert_eq!(p.extend_if_due(CEILING_NAME).await.unwrap(), None);
    assert!(
        fake.calls()
            .iter()
            .any(|call| call.starts_with("extend sess_3 ")),
        "removing the cached session retires its ceiling marker"
    );
}

#[tokio::test]
async fn late_ceiling_reply_from_old_session_keeps_current_marker() {
    const CEILING_NAME: &str = "tg-vercel-ceiling-late-reply";
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let pause = Arc::new(tokio::sync::Notify::new());
    let fake = Arc::new(FakeApi {
        extend_at_ceiling: true,
        extend_pause: Mutex::new(Some(pause.clone())),
        ..FakeApi::default()
    });
    let mut first_view = view(CEILING_NAME, SessionStatus::Running, Some("sess_old"));
    first_view.created_at_ms = Some(now_ms() - 60_000);
    fake.by_name
        .lock()
        .unwrap()
        .insert(CEILING_NAME.into(), first_view);
    let mut test_spec = spec(2);
    test_spec.max_lifetime_secs = 10 * 365 * 24 * 60 * 60;
    let api: Arc<dyn Api> = fake.clone();
    let p = Arc::new(
        VercelProvider::with_client_for_test(test_spec, api, ledger.path().into())
            .expect("test provider admits its spec"),
    );

    let old_provider = Arc::clone(&p);
    let old_reply = tokio::spawn(async move { old_provider.extend_if_due(CEILING_NAME).await });
    while fake.count("extend") == 0 {
        tokio::task::yield_now().await;
    }

    let mut current_view = view(CEILING_NAME, SessionStatus::Running, Some("sess_current"));
    current_view.created_at_ms = Some(now_ms() - 60_000);
    fake.by_name
        .lock()
        .unwrap()
        .insert(CEILING_NAME.into(), current_view);
    assert_eq!(p.extend_if_due(CEILING_NAME).await.unwrap(), None);
    let current_extend_count = fake.count("extend");
    pause.notify_one();
    assert_eq!(old_reply.await.unwrap().unwrap(), None);

    assert_eq!(p.extend_if_due(CEILING_NAME).await.unwrap(), None);
    assert_eq!(
        fake.count("extend"),
        current_extend_count,
        "the late old response must not clear the current session marker"
    );
}

#[tokio::test(start_paused = true)]
async fn run_exec_surfaces_a_gone_session() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi {
        extend_gone: true,
        ..FakeApi::default()
    });
    fake.by_name.lock().unwrap().insert(
        NAME.into(),
        view(NAME, SessionStatus::Running, Some("sess_1")),
    );
    *fake.run_delay.lock().unwrap() = Some(std::time::Duration::from_secs(12 * 60));

    let mut test_spec = spec(2);
    test_spec.max_lifetime_secs = 10 * 365 * 24 * 60 * 60;
    let api: Arc<dyn Api> = fake.clone();
    let p = VercelProvider::with_client_for_test(test_spec, api, ledger.path().into())
        .expect("test provider admits its spec");
    let task = tokio::spawn(async move {
        p.run_exec(NAME, &["true".to_string()], None, &[], Wake::Allow)
            .await
    });
    tokio::task::yield_now().await;
    tokio::time::advance(std::time::Duration::from_secs(12 * 60)).await;

    let error = task.await.unwrap().unwrap_err();
    assert!(
        error.downcast_ref::<client::SessionGone>().is_some(),
        "{error:#}"
    );
    assert!(fake.count("extend") >= 1, "{:?}", fake.calls());
}

#[tokio::test]
async fn run_exec_short_command_checks_once() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.by_name.lock().unwrap().insert(
        NAME.into(),
        view(NAME, SessionStatus::Running, Some("sess_1")),
    );

    let result = provider(&fake, ledger.path(), 2)
        .run_exec(NAME, &["true".to_string()], None, &[], Wake::Never)
        .await
        .unwrap();
    assert_eq!(result.0, 0);
    assert!(fake.count("get") <= 2, "{:?}", fake.calls());
}

#[tokio::test]
async fn run_exec_retries_once_when_the_session_stopped_under_allow() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi {
        run_stopped: Mutex::new(1),
        ..FakeApi::default()
    });
    fake.gets
        .lock()
        .unwrap()
        .push_back(Some(view(NAME, SessionStatus::Running, Some("sess_1"))));
    fake.gets
        .lock()
        .unwrap()
        .push_back(Some(view(NAME, SessionStatus::Running, Some("sess_2"))));

    let result = provider(&fake, ledger.path(), 2)
        .run_exec(NAME, &["true".to_string()], None, &[], Wake::Allow)
        .await
        .unwrap();
    assert_eq!(result, (0, "ok".to_string()));
    assert_eq!(fake.count("run"), 2, "{:?}", fake.calls());
    assert_eq!(fake.count("get"), 2, "{:?}", fake.calls());
}

#[tokio::test]
async fn run_exec_gives_up_after_the_second_stop() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi {
        run_stopped: Mutex::new(2),
        ..FakeApi::default()
    });
    fake.gets
        .lock()
        .unwrap()
        .push_back(Some(view(NAME, SessionStatus::Running, Some("sess_1"))));

    let error = provider(&fake, ledger.path(), 2)
        .run_exec(NAME, &["true".to_string()], None, &[], Wake::Allow)
        .await
        .unwrap_err();
    assert!(
        error.downcast_ref::<client::SessionStopped>().is_some(),
        "{error:#}"
    );
    assert_eq!(fake.count("run"), 2, "{:?}", fake.calls());
}

#[tokio::test]
async fn run_exec_under_never_reports_stopped_without_retry() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi {
        run_stopped: Mutex::new(1),
        ..FakeApi::default()
    });
    fake.gets
        .lock()
        .unwrap()
        .push_back(Some(view(NAME, SessionStatus::Running, Some("sess_1"))));

    let error = provider(&fake, ledger.path(), 2)
        .run_exec(NAME, &["true".to_string()], None, &[], Wake::Never)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), STOPPED_TEXT);
    assert_eq!(fake.count("run"), 1, "{:?}", fake.calls());
}

fn stream_spec() -> ExecSpec {
    ExecSpec {
        argv: vec!["true".into()],
        tty: false,
        cols: 80,
        rows: 24,
        env: Vec::new(),
        cwd: None,
    }
}

#[tokio::test]
async fn stream_retries_a_stopped_detached_command_once() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi {
        detached_stopped: Mutex::new(1),
        ..FakeApi::default()
    });
    fake.gets.lock().unwrap().extend([
        Some(view(NAME, SessionStatus::Running, Some("sess_1"))),
        Some(view(NAME, SessionStatus::Running, Some("sess_2"))),
    ]);
    let p = Arc::new(provider(&fake, ledger.path(), 2));
    let started = std::cell::Cell::new(0);
    let stop = tokio_util::sync::CancellationToken::new();
    let _session = p
        .clone()
        .open_stream(NAME, &stream_spec(), stop, || {
            started.set(started.get() + 1)
        })
        .await
        .unwrap();
    assert_eq!(started.get(), 1, "only the command that runs is reported");
    assert_eq!(fake.count("run_detached"), 2, "{:?}", fake.calls());
    assert_eq!(fake.count("get"), 4, "{:?}", fake.calls());
}

#[tokio::test]
async fn stream_gives_up_after_the_second_stopped_detached_command() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi {
        detached_stopped: Mutex::new(2),
        ..FakeApi::default()
    });
    fake.gets.lock().unwrap().extend([
        Some(view(NAME, SessionStatus::Running, Some("sess_1"))),
        Some(view(NAME, SessionStatus::Running, Some("sess_2"))),
    ]);
    let p = Arc::new(provider(&fake, ledger.path(), 2));
    let stop = tokio_util::sync::CancellationToken::new();
    let started = std::cell::Cell::new(false);
    let opened = p
        .open_stream(NAME, &stream_spec(), stop, || started.set(true))
        .await;
    let error = match opened {
        Ok(_) => panic!("second stopped detached command unexpectedly succeeded"),
        Err(error) => error,
    };
    assert!(
        error.downcast_ref::<client::SessionStopped>().is_some(),
        "{error:#}"
    );
    assert_eq!(fake.count("run_detached"), 2, "{:?}", fake.calls());
    assert!(!started.get(), "no command ever ran");
}

#[tokio::test]
async fn a_stop_before_the_start_request_starts_no_command() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    let p = Arc::new(provider(&fake, ledger.path(), 2));
    let stop = tokio_util::sync::CancellationToken::new();
    stop.cancel();
    let started = std::cell::Cell::new(false);
    let opened = p
        .open_stream(NAME, &stream_spec(), stop, || started.set(true))
        .await;
    assert!(opened.is_err());
    assert_eq!(fake.count("run_detached"), 0, "{:?}", fake.calls());
    assert!(!started.get(), "no command ever ran");
}

fn pty_spec() -> ExecSpec {
    ExecSpec {
        argv: vec!["sh".into()],
        tty: true,
        cols: 80,
        rows: 24,
        env: Vec::new(),
        cwd: None,
    }
}

#[tokio::test]
async fn interactive_retries_a_stopped_ticket_once() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi {
        interactive_stopped: Mutex::new(1),
        ..FakeApi::default()
    });
    fake.gets.lock().unwrap().extend([
        Some(view(NAME, SessionStatus::Running, Some("sess_1"))),
        Some(view(NAME, SessionStatus::Running, Some("sess_2"))),
    ]);
    let p = provider(&fake, ledger.path(), 2);
    let (_, result) = p.open_exec_reported(NAME, &pty_spec()).await;
    let error = match result {
        Ok(_) => panic!("interactive connect unexpectedly succeeded"),
        Err(error) => error,
    };
    assert!(error.downcast_ref::<client::SessionStopped>().is_none());
    assert_eq!(fake.count("interactive"), 2, "{:?}", fake.calls());
    assert_eq!(fake.count("get"), 4, "{:?}", fake.calls());
}

#[tokio::test]
async fn interactive_gives_up_after_the_second_stopped_ticket() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi {
        interactive_stopped: Mutex::new(2),
        ..FakeApi::default()
    });
    fake.gets.lock().unwrap().extend([
        Some(view(NAME, SessionStatus::Running, Some("sess_1"))),
        Some(view(NAME, SessionStatus::Running, Some("sess_2"))),
    ]);
    let p = provider(&fake, ledger.path(), 2);
    let (_, result) = p.open_exec_reported(NAME, &pty_spec()).await;
    let error = match result {
        Ok(_) => panic!("second stopped interactive ticket unexpectedly succeeded"),
        Err(error) => error,
    };
    assert!(
        error.downcast_ref::<client::SessionStopped>().is_some(),
        "{error:#}"
    );
    assert_eq!(fake.count("interactive"), 2, "{:?}", fake.calls());
}

#[tokio::test]
async fn file_write_retries_a_stopped_upload_once() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi {
        fs_stopped: Mutex::new(1),
        ..FakeApi::default()
    });
    fake.gets.lock().unwrap().extend([
        Some(view(NAME, SessionStatus::Running, Some("sess_1"))),
        Some(view(NAME, SessionStatus::Running, Some("sess_2"))),
    ]);
    let p = provider(&fake, ledger.path(), 2);
    ProviderFiles::write(&p, NAME, "/tmp/file", b"data")
        .await
        .unwrap();
    assert_eq!(fake.count("fs_write"), 2, "{:?}", fake.calls());
    assert_eq!(fake.count("get"), 2, "{:?}", fake.calls());
}

#[tokio::test]
async fn file_write_mkdirs_and_retries_only_when_the_dir_is_missing() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi {
        fs_write_fail: Mutex::new(VecDeque::from(["missing"])),
        gets: Mutex::new(VecDeque::from([Some(view(
            NAME,
            SessionStatus::Running,
            Some("sess_1"),
        ))])),
        ..FakeApi::default()
    });
    let p = provider(&fake, ledger.path(), 2);
    ProviderFiles::write(&p, NAME, "/tmp/file", b"data")
        .await
        .unwrap();
    assert_eq!(fake.count("fs_write"), 2, "{:?}", fake.calls());
    assert_eq!(fake.count("run"), 1, "{:?}", fake.calls());
}

#[tokio::test]
async fn file_write_does_not_retry_a_server_error() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi {
        fs_write_fail: Mutex::new(VecDeque::from(["500"])),
        gets: Mutex::new(VecDeque::from([Some(view(
            NAME,
            SessionStatus::Running,
            Some("sess_1"),
        ))])),
        ..FakeApi::default()
    });
    let p = provider(&fake, ledger.path(), 2);
    assert!(
        ProviderFiles::write(&p, NAME, "/tmp/file", b"data")
            .await
            .is_err()
    );
    assert_eq!(fake.count("fs_write"), 1, "{:?}", fake.calls());
    assert_eq!(fake.count("run"), 0, "{:?}", fake.calls());
}

#[tokio::test]
async fn file_write_gives_up_after_the_second_stopped_upload() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi {
        fs_stopped: Mutex::new(2),
        ..FakeApi::default()
    });
    fake.gets.lock().unwrap().extend([
        Some(view(NAME, SessionStatus::Running, Some("sess_1"))),
        Some(view(NAME, SessionStatus::Running, Some("sess_2"))),
    ]);
    let p = provider(&fake, ledger.path(), 2);
    let error = ProviderFiles::write(&p, NAME, "/tmp/file", b"data")
        .await
        .unwrap_err();
    assert!(
        error.downcast_ref::<client::SessionStopped>().is_some(),
        "{error:#}"
    );
    assert_eq!(fake.count("fs_write"), 2, "{:?}", fake.calls());
}

#[tokio::test]
async fn file_read_retries_a_stopped_read_once() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi {
        fs_stopped: Mutex::new(1),
        ..FakeApi::default()
    });
    fake.gets.lock().unwrap().extend([
        Some(view(NAME, SessionStatus::Running, Some("sess_1"))),
        Some(view(NAME, SessionStatus::Running, Some("sess_2"))),
    ]);
    let p = provider(&fake, ledger.path(), 2);
    let data = ProviderFiles::read(&p, NAME, "/tmp/file").await.unwrap();
    assert_eq!(data, b"ok".to_vec());
    assert_eq!(fake.count("fs_read"), 2, "{:?}", fake.calls());
}

#[tokio::test]
async fn file_read_gives_up_after_the_second_stopped_read() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi {
        fs_stopped: Mutex::new(2),
        ..FakeApi::default()
    });
    fake.gets.lock().unwrap().extend([
        Some(view(NAME, SessionStatus::Running, Some("sess_1"))),
        Some(view(NAME, SessionStatus::Running, Some("sess_2"))),
    ]);
    let p = provider(&fake, ledger.path(), 2);
    let error = ProviderFiles::read(&p, NAME, "/tmp/file")
        .await
        .unwrap_err();
    assert!(
        error.downcast_ref::<client::SessionStopped>().is_some(),
        "{error:#}"
    );
    assert_eq!(fake.count("fs_read"), 2, "{:?}", fake.calls());
}

#[tokio::test(start_paused = true)]
async fn run_exec_keepalive_error_never_fails_the_exec() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi {
        get_fails: true,
        ..FakeApi::default()
    });
    fake.by_name.lock().unwrap().insert(
        NAME.into(),
        view(NAME, SessionStatus::Running, Some("sess_1")),
    );
    *fake.run_delay.lock().unwrap() = Some(std::time::Duration::from_secs(1));

    let p = provider(&fake, ledger.path(), 2);
    let task = tokio::spawn(async move {
        p.run_exec(NAME, &["true".to_string()], None, &[], Wake::Allow)
            .await
    });
    tokio::task::yield_now().await;
    tokio::time::advance(std::time::Duration::from_secs(1)).await;

    let (code, _) = task.await.unwrap().unwrap();
    assert_eq!(code, 0);
    assert!(fake.count("get") >= 2, "{:?}", fake.calls());
}

#[tokio::test]
async fn interactive_open_never_resumes_past_the_lifetime_ceiling() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();

    // (a) Created long ago: refused, never resumed.
    let fake = Arc::new(FakeApi::default());
    fake.gets
        .lock()
        .unwrap()
        .push_back(Some(view(NAME, SessionStatus::Stopped, None)));
    let p = provider(&fake, ledger.path(), 2);
    let error = p.interactive_session(NAME).await.unwrap_err();
    assert!(format!("{error:#}").contains("lifetime"), "{error:#}");
    assert_eq!(fake.count("resume"), 0, "{:?}", fake.calls());

    // (b) Created a minute ago: resumed as usual.
    let fake = Arc::new(FakeApi::default());
    fake.gets.lock().unwrap().push_back(Some(SandboxView {
        created_at_ms: Some(now_ms() - 60_000),
        ..view(NAME, SessionStatus::Stopped, None)
    }));
    *fake.resume.lock().unwrap() = Some(view(NAME, SessionStatus::Running, Some("sess_2")));
    let p = provider(&fake, ledger.path(), 2);
    assert_eq!(p.interactive_session(NAME).await.unwrap(), "sess_2");
    assert_eq!(fake.count("resume"), 1);
}

/// A view with `createdAt` 0 has an unknown age, as every other caller reads
/// it: the terminal open resumes it instead of refusing with the
/// "past its max_lifetime_secs ceiling" message.
#[tokio::test]
async fn interactive_open_treats_a_zero_created_at_as_unknown_age() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.gets.lock().unwrap().push_back(Some(SandboxView {
        created_at_ms: Some(0),
        ..view(NAME, SessionStatus::Stopped, None)
    }));
    *fake.resume.lock().unwrap() = Some(view(NAME, SessionStatus::Running, Some("sess_2")));
    let p = provider(&fake, ledger.path(), 2);
    assert_eq!(p.interactive_session(NAME).await.unwrap(), "sess_2");
    assert_eq!(fake.count("resume"), 1, "{:?}", fake.calls());
}

/// After an extension made from a stale (past) estimate, the stored estimate
/// is `max(stored, now) + step`, so the next check does not extend again early.
#[tokio::test]
async fn extend_if_due_extends_a_stale_estimate_from_now() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.by_name.lock().unwrap().insert(
        NAME.into(),
        view(NAME, SessionStatus::Running, Some("sess_1")),
    );
    let mut test_spec = spec(2);
    test_spec.max_lifetime_secs = 10 * 365 * 24 * 60 * 60;
    let api: Arc<dyn Api> = fake.clone();
    let p = VercelProvider::with_client_for_test(test_spec, api, ledger.path().into())
        .expect("test provider admits its spec");
    let stale = now_ms() - 20 * 60 * 1000;
    p.expiry
        .lock()
        .unwrap()
        .insert(NAME.into(), guessed("sess_1", stale));

    let before = now_ms();
    let ms = p.extend_if_due(NAME).await.unwrap().expect("due");
    let step = i64::try_from(ms).unwrap();
    let (_, est) = tracked(&p);
    assert!(
        est >= before + step,
        "est {est} < now {before} + step {step}"
    );
    // Not due again right away: exactly one extension.
    assert_eq!(p.extend_if_due(NAME).await.unwrap(), None);
    assert_eq!(fake.count("extend"), 1, "{:?}", fake.calls());
}

/// Successful overlapping extends both add their step to the current estimate.
#[tokio::test]
async fn overlapping_extends_both_advance_the_matching_session_estimate() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.by_name.lock().unwrap().insert(
        NAME.into(),
        view(NAME, SessionStatus::Running, Some("sess_1")),
    );
    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let waiting = Arc::new(tokio::sync::Semaphore::new(0));
    *fake.extend_barrier.lock().unwrap() = Some(barrier.clone());
    *fake.extend_waiting.lock().unwrap() = Some(waiting.clone());
    let mut test_spec = spec(2);
    test_spec.max_lifetime_secs = 10 * 365 * 24 * 60 * 60;
    let api: Arc<dyn Api> = fake.clone();
    let provider = Arc::new(
        VercelProvider::with_client_for_test(test_spec, api, ledger.path().into())
            .expect("test provider admits its spec"),
    );
    let stale = now_ms() - 20 * 60 * 1000;
    provider
        .expiry
        .lock()
        .unwrap()
        .insert(NAME.into(), guessed("sess_1", stale));

    let before = now_ms();
    let one = {
        let provider = provider.clone();
        tokio::spawn(async move { provider.extend_if_due(NAME).await })
    };
    let two = {
        let provider = provider.clone();
        tokio::spawn(async move { provider.extend_if_due(NAME).await })
    };
    let permits = waiting.acquire_many(2).await.unwrap();
    permits.forget();
    barrier.wait().await;
    let one = one.await.unwrap().unwrap().expect("first extension");
    let two = two.await.unwrap().unwrap().expect("second extension");

    let (session, estimate) = tracked(&provider);
    let both_steps = i64::try_from(one).unwrap() + i64::try_from(two).unwrap();
    assert_eq!(session, "sess_1");
    assert!(
        estimate >= before + both_steps,
        "{estimate} < {before} + {both_steps}"
    );
    assert_eq!(fake.count("extend"), 2, "{:?}", fake.calls());
}

/// A response for an old session cannot overwrite a replacement session estimate.
#[tokio::test]
async fn extension_response_does_not_overwrite_a_replacement_session_estimate() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.by_name.lock().unwrap().insert(
        NAME.into(),
        view(NAME, SessionStatus::Running, Some("sess_old")),
    );
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let waiting = Arc::new(tokio::sync::Semaphore::new(0));
    *fake.extend_barrier.lock().unwrap() = Some(barrier.clone());
    *fake.extend_waiting.lock().unwrap() = Some(waiting.clone());
    let mut test_spec = spec(2);
    test_spec.max_lifetime_secs = 10 * 365 * 24 * 60 * 60;
    let api: Arc<dyn Api> = fake.clone();
    let provider = Arc::new(
        VercelProvider::with_client_for_test(test_spec, api, ledger.path().into())
            .expect("test provider admits its spec"),
    );
    provider
        .expiry
        .lock()
        .unwrap()
        .insert(NAME.into(), guessed("sess_old", now_ms() - 20 * 60 * 1000));

    let task = {
        let provider = provider.clone();
        tokio::spawn(async move { provider.extend_if_due(NAME).await })
    };
    let permits = waiting.acquire().await.unwrap();
    permits.forget();
    let replacement_estimate = now_ms() + 60 * 60 * 1000;
    provider
        .expiry
        .lock()
        .unwrap()
        .insert(NAME.into(), guessed("sess_new", replacement_estimate));
    barrier.wait().await;
    assert!(task.await.unwrap().unwrap().is_some());

    assert_eq!(
        tracked(&provider),
        ("sess_new".to_string(), replacement_estimate)
    );
}

/// The `vercel-exec` login upload resumes through `resume_interactive`: past
/// the lifetime ceiling it refuses before any resume (no compute is bought).
#[tokio::test]
async fn login_upload_resume_never_resumes_past_the_lifetime_ceiling() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.gets
        .lock()
        .unwrap()
        .push_back(Some(view(NAME, SessionStatus::Stopped, None)));
    *fake.resume.lock().unwrap() = Some(view(NAME, SessionStatus::Running, Some("sess_9")));
    let p = provider(&fake, ledger.path(), 2);
    let error = p.resume_interactive(NAME).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("max_lifetime_secs"),
        "{error:#}"
    );
    assert_eq!(fake.count("resume"), 0, "{:?}", fake.calls());

    // Inside the ceiling it resumes as `resume` would.
    let fake = Arc::new(FakeApi::default());
    fake.gets.lock().unwrap().push_back(Some(SandboxView {
        created_at_ms: Some(now_ms() - 60_000),
        ..view(NAME, SessionStatus::Stopped, None)
    }));
    *fake.resume.lock().unwrap() = Some(view(NAME, SessionStatus::Running, Some("sess_9")));
    let p = provider(&fake, ledger.path(), 2);
    p.resume_interactive(NAME).await.unwrap();
    assert_eq!(fake.count("resume"), 1);
}

#[tokio::test]
async fn stop_session_never_resumes() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.gets
        .lock()
        .unwrap()
        .push_back(Some(view(NAME, SessionStatus::Running, Some("sess_3"))));
    provider(&fake, ledger.path(), 2)
        .stop_session(NAME)
        .await
        .unwrap();
    assert_eq!(fake.calls(), [format!("get {NAME}"), "stop sess_3".into()]);
}

#[tokio::test]
async fn stateful_fake_stop_then_resume_flips_status() {
    let fake = FakeApi {
        stateful: true,
        ..FakeApi::default()
    };
    fake.by_name.lock().unwrap().insert(
        NAME.into(),
        view(NAME, SessionStatus::Running, Some("sess_1")),
    );

    fake.stop("sess_1").await.unwrap();
    let stopped = fake.get(NAME, false).await.unwrap().unwrap();
    assert_eq!(stopped.status, SessionStatus::Stopped);
    assert_eq!(stopped.session_id, None);

    let resumed = fake.get(NAME, true).await.unwrap().unwrap();
    assert_eq!(resumed.status, SessionStatus::Running);
    assert_eq!(resumed.session_id.as_deref(), Some("sess_resumed_1"));
}

#[test]
fn env_allowlist_drops_credentials() {
    // Input data for the filter, not an environment write: named through a
    // const so the state-env ratchet's tuple pattern does not misread it.
    const HOME_VAR: &str = "HOME";
    let env: Vec<(String, String)> = [
        ("VERCEL_TOKEN", "v"),
        ("ANTHROPIC_API_KEY", "a"),
        ("GITHUB_TOKEN", "g"),
        ("THEGN_API_TOKEN", "t"),
        ("THEGN_SIGNING_KEY", "k"),
        ("THEGN_CLIENT_SECRET", "s"),
        ("THEGN_DISPATCH_CAPABILITY", "c"),
        (HOME_VAR, "/root"),
        ("TERM", "xterm-256color"),
        ("LANG", "C.UTF-8"),
        ("LC_ALL", "C.UTF-8"),
        ("COLORTERM", "truecolor"),
        ("THEGN_WORKTREE", "wt"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let kept: Vec<String> = env_allowlisted(&env, "VERCEL_TOKEN")
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    assert_eq!(
        kept,
        ["TERM", "LANG", "LC_ALL", "COLORTERM", "THEGN_WORKTREE"]
    );
}

#[tokio::test]
async fn inventory_page_cap_gives_partial() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi {
        endless: true,
        ..FakeApi::default()
    });
    let p = provider(&fake, ledger.path(), 2);
    match p.sandbox_inventory().await.unwrap() {
        InventoryReport::Partial { .. } => {}
        InventoryReport::Complete(_) => panic!("a page-cap hit must never be Complete"),
    }
    assert_eq!(fake.count("list"), MAX_LIST_PAGES);
    assert!(
        p.list().await.is_err(),
        "list() refuses a partial inventory"
    );
}

#[tokio::test]
async fn inventory_lists_only_our_tagged_sandboxes() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let controller = crate::vps::controller::controller_id().unwrap();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.pages.lock().unwrap().push_back((
        vec![tagged("tg-ours", &controller), tagged("tg-theirs", "other")],
        Some("next".into()),
    ));
    fake.pages
        .lock()
        .unwrap()
        .push_back((vec![tagged("tg-ours-2", &controller)], None));
    let p = provider(&fake, ledger.path(), 2);
    let InventoryReport::Complete(rows) = p.sandbox_inventory().await.unwrap() else {
        panic!("two pages and no cursor is complete");
    };
    let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["tg-ours", "tg-ours-2"]);
    assert_eq!(rows[0].state.as_deref(), Some("running"));
    assert_eq!(rows[0].size.as_deref(), Some("2vcpu"));
}

#[tokio::test]
async fn inexpressible_blocks_are_refused_and_allow_lists_are_cached() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    let open = provider_with_egress(&fake, ledger.path(), &["*"]);
    assert!(
        open.set_network_policy(NAME, &[], &["evil.example".into()])
            .await
            .is_err(),
        "allow-all cannot carry a block"
    );
    let p = provider(&fake, ledger.path(), 2);
    assert!(
        p.set_network_policy(NAME, &["*.github.com".into()], &["gist.github.com".into()])
            .await
            .is_err()
    );
    assert_eq!(fake.count("policy"), 0);
    // Under the default deny a block is already satisfied.
    p.set_network_policy(NAME, &[], &["evil.example".into()])
        .await
        .unwrap();
    assert_eq!(
        fake.policies.lock().unwrap().get(NAME),
        Some(&serde_json::json!({"mode": "deny-all"}))
    );
    p.set_network_policy(NAME, &["github.com".into()], &[])
        .await
        .unwrap();
    let rules = p.get_network_policy(NAME).await.unwrap();
    assert!(
        rules
            .iter()
            .any(|r| r.domain == "github.com" && r.action == "allow")
    );
}

#[tokio::test]
async fn vercel_readback_mismatch_uses_provider_view() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    let p = provider(&fake, ledger.path(), 2);
    p.set_network_policy(NAME, &["github.com".into()], &[])
        .await
        .unwrap();
    *fake.policy_readback.lock().unwrap() = Some(Some(api::ObservedPolicy::Custom {
        allowed_domains: Some(vec!["evil.example".into()]),
    }));

    let readback = p.get_network_policy(NAME).await.unwrap();
    assert!(readback.iter().any(|rule| rule.domain == "evil.example"));
    assert!(!readback.iter().any(|rule| rule.domain == "github.com"));
    assert_ne!(
        readback,
        crate::provider::rules_from(&["github.com".into()], &[]).unwrap()
    );
}

#[tokio::test]
async fn vercel_readback_after_restart_uses_provider_view() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    *fake.policy_readback.lock().unwrap() = Some(Some(api::ObservedPolicy::Custom {
        allowed_domains: Some(vec!["github.com".into()]),
    }));
    let p = provider(&fake, ledger.path(), 2);

    assert_eq!(
        p.get_network_policy(NAME).await.unwrap(),
        crate::provider::rules_from(&["github.com".into()], &[]).unwrap()
    );
}

#[tokio::test]
async fn vercel_mode_only_readback_is_applied_not_verified() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    let p = provider(&fake, ledger.path(), 2);
    p.set_network_policy(NAME, &["github.com".into()], &[])
        .await
        .unwrap();
    *fake.policy_readback.lock().unwrap() = Some(Some(api::ObservedPolicy::Custom {
        allowed_domains: None,
    }));
    assert_eq!(
        p.get_network_policy(NAME).await.unwrap(),
        crate::provider::rules_from(&["github.com".into()], &[]).unwrap()
    );

    let fresh = provider(&fake, ledger.path(), 2);
    let error = fresh.get_network_policy(NAME).await.unwrap_err();
    assert!(error.to_string().contains("only the policy mode"));
}

#[tokio::test]
async fn vercel_failed_policy_set_forgets_rules() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    let p = provider(&fake, ledger.path(), 2);
    p.set_network_policy(NAME, &["github.com".into()], &[])
        .await
        .unwrap();
    *fake.policy_fails.lock().unwrap() = 1;
    assert!(
        p.set_network_policy(NAME, &["other.example".into()], &[])
            .await
            .is_err()
    );
    *fake.policy_readback.lock().unwrap() = Some(Some(api::ObservedPolicy::Custom {
        allowed_domains: None,
    }));
    let error = p.get_network_policy(NAME).await.unwrap_err();
    assert!(error.to_string().contains("only the policy mode"));
}

#[test]
fn create_rejection_classification() {
    let definite = |t: &str| definite_create_rejection(&anyhow!(t.to_string()));
    assert!(definite("create failed (400 Bad Request)"));
    assert!(definite("create failed (HTTP 422)"));
    assert!(!definite("create failed (409 Conflict)"));
    assert!(!definite("create failed (429 Too Many Requests)"));
    assert!(!definite("create failed (503 Service Unavailable)"));
    assert!(!definite("connection reset by peer"));
}

/// A templated env sandbox name (`{repo}-{worktree}-{hash}`): no `tg-` prefix.
const TEMPLATED: &str = "thegn-feature-x-a1b2c3";

fn credential_env() -> Vec<(String, String)> {
    [
        ("GITHUB_TOKEN", "g"),
        ("ANTHROPIC_API_KEY", "a"),
        ("AWS_SECRET_ACCESS_KEY", "s"),
        ("THEGN_SESSION_SECRET", "t"),
        ("THEGN_ROUTE_AUTH", "r"),
        ("VERCEL_TOKEN", "v"),
        ("THEGN_VERCEL_REF", "ref-value"),
        ("TERM", "xterm-256color"),
        ("THEGN_WORKTREE", "wt"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

fn env_keys(body: &serde_json::Value) -> Vec<String> {
    match body.get("env") {
        Some(serde_json::Value::Object(m)) => m.keys().cloned().collect(),
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str())
            .filter_map(|item| item.split_once('=').map(|(key, _)| key.to_string()))
            .collect(),
        _ => Vec::new(),
    }
}

#[tokio::test]
async fn every_sandbox_env_path_drops_credentials_and_the_token_ref() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.gets
        .lock()
        .unwrap()
        .push_back(Some(view(NAME, SessionStatus::Running, Some("sess_e"))));
    let mut custom = spec(2);
    // A token ref that the THEGN_* allowlist alone would pass.
    custom.credential_ref = "env:THEGN_VERCEL_REF".into();
    let api: Arc<dyn Api> = fake.clone();
    let p = VercelProvider::with_client_for_test(custom, api, ledger.path().to_path_buf())
        .expect("test provider admits its spec");
    let env = credential_env();
    let want = ["TERM", "THEGN_WORKTREE"];

    // The PTY start frame.
    let spec = ExecSpec {
        argv: vec!["sh".into()],
        tty: true,
        cols: 80,
        rows: 24,
        env: env.clone(),
        cwd: None,
    };
    let frame: serde_json::Value =
        serde_json::from_str(&p.start_frame(&spec).expect("start frame")).expect("json frame");
    assert_eq!(env_keys(&frame), want, "pty start frame");

    // The stream-mode (detached) command body.
    let detached = p
        .command_body(&spec.argv, None, &spec.env, false)
        .expect("detached body");
    assert_eq!(env_keys(&detached), want, "detached command");
    let detached = thegn_core::vercel::api::with_attach_stdin(detached);
    assert_eq!(detached["attachStdin"], serde_json::json!(true));

    // The one-shot command (capture reads and provisioning steps).
    p.run_exec(NAME, &["true".to_string()], None, &env, Wake::Allow)
        .await
        .expect("run");
    let sent = fake
        .bodies
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("run body");
    assert_eq!(env_keys(&sent), want, "one-shot command");
    for body in [&frame, &detached, &sent] {
        let text = body.to_string();
        for leaked in [
            "ref-value",
            "\"v\"",
            "GITHUB_TOKEN",
            "API_KEY",
            "SECRET",
            "AUTH",
        ] {
            assert!(!text.contains(leaked), "{leaked} in {text}");
        }
    }
}

#[tokio::test]
async fn created_tags_prove_ownership_to_destroy_and_the_reaper_check() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let controller = crate::vps::controller::controller_id().unwrap();
    let owner = "wt-owner-digest";
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    let mut templated = spec(2);
    templated.name = TEMPLATED.into();
    let api: Arc<dyn Api> = fake.clone();
    let p = VercelProvider::with_client_for_test(templated, api, ledger.path().to_path_buf())
        .expect("test provider admits its spec")
        .with_owner(owner.into());
    *fake.create.lock().unwrap() = Some(Ok(view(TEMPLATED, SessionStatus::Running, Some("s1"))));
    p.create().await.expect("create");

    // What Vercel stores is what the create body sent; read it back the way
    // the client parses a sandbox.
    let body = fake.bodies.lock().unwrap()[0].clone();
    let echoed = api::parse_sandbox(&serde_json::json!({
        "name": TEMPLATED,
        "status": "running",
        "currentSessionId": "s1",
        "createdAt": 1_700_000_000_000_i64,
        "tags": body["tags"].clone(),
    }))
    .expect("sandbox parses");

    // The reaper's check: the sanitized controller tag it derives, plus the
    // ledger owner the create recorded.
    let record = registry::read_at(ledger.path(), TEMPLATED).expect("ready record");
    let reaper_tag = policy::tags_for(&controller, "", "")
        .remove(policy::CONTROLLER_TAG)
        .unwrap_or_default();
    assert!(policy::tags_prove_ours(
        &echoed.tags,
        &reaper_tag,
        &record.owner
    ));
    assert!(!policy::tags_prove_ours(
        &echoed.tags,
        "someone-else",
        &record.owner
    ));

    // Inventory lists it (no name prefix), and destroy deletes it.
    fake.pages
        .lock()
        .unwrap()
        .push_back((vec![echoed.clone()], None));
    let InventoryReport::Complete(rows) = p.sandbox_inventory().await.unwrap() else {
        panic!("one page and no cursor is complete");
    };
    assert_eq!(
        rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        [TEMPLATED]
    );
    fake.gets.lock().unwrap().push_back(Some(echoed));
    fake.gets.lock().unwrap().push_back(None);
    p.destroy(TEMPLATED).await.expect("destroy recognises ours");
    assert_eq!(fake.count("delete"), 1, "{:?}", fake.calls());
    assert!(registry::read_at(ledger.path(), TEMPLATED).is_none());
}

#[tokio::test]
async fn destroy_refuses_a_sandbox_tagged_for_another_controller() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.gets
        .lock()
        .unwrap()
        .push_back(Some(tagged(NAME, "another-controller")));
    let error = provider(&fake, ledger.path(), 2)
        .destroy(NAME)
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("refusing to delete"),
        "{error:#}"
    );
    assert_eq!(fake.count("delete"), 0);
}

#[test]
fn env_allowlist_passes_only_tmpfs_login_paths() {
    let env: Vec<(String, String)> = [
        (
            "CLAUDE_CONFIG_DIR",
            "/dev/shm/thegn-login-0123456789abcdef/claude",
        ),
        ("CODEX_HOME", "/dev/shm/thegn-login-0123456789abcdef/codex"),
        (
            "ANTHROPIC_API_KEY",
            "/dev/shm/thegn-login-0123456789abcdef/k",
        ),
        ("VERCEL_TOKEN", "/dev/shm/thegn-login-0123456789abcdef/t"),
        ("TERM", "xterm-256color"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let kept: Vec<String> = env_allowlisted(&env, "VERCEL_TOKEN")
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    assert_eq!(kept, ["CLAUDE_CONFIG_DIR", "CODEX_HOME", "TERM"]);

    for value in [
        "/root/.claude",
        "/dev/shm/other/claude",
        "/dev/shm/thegn-login-0123456789abcdef/../../root/.claude",
    ] {
        let env = vec![("CLAUDE_CONFIG_DIR".to_string(), value.to_string())];
        assert!(env_allowlisted(&env, "VERCEL_TOKEN").is_empty(), "{value}");
    }
    // The token ref name is dropped even when shaped like a login key.
    let env = vec![(
        "CODEX_HOME".to_string(),
        "/dev/shm/thegn-login-0123456789abcdef/codex".to_string(),
    )];
    assert!(env_allowlisted(&env, "env:CODEX_HOME").is_empty());
}

#[tokio::test]
async fn usage_report_never_resumes_a_stopped_sandbox() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    registry::write_at(ledger.path(), &ledger_record(NAME, "ready")).unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.gets
        .lock()
        .unwrap()
        .push_back(Some(view(NAME, SessionStatus::Stopped, None)));
    let (rows, complete) = provider(&fake, ledger.path(), 2)
        .usage_report()
        .await
        .expect("usage report");
    assert!(complete, "{:?}", fake.calls());
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].name, NAME);
    assert_eq!(rows[0].status, "stopped");
    assert_eq!(fake.count("resume"), 0, "{:?}", fake.calls());
    assert_eq!(fake.count("get"), 1, "{:?}", fake.calls());
    assert_eq!(fake.count("usage"), 1, "{:?}", fake.calls());
    assert_eq!(fake.count("snapshot_usage"), 1, "{:?}", fake.calls());
    for op in ["create", "delete", "stop", "extend", "run", "policy"] {
        assert_eq!(fake.count(op), 0, "{op}: {:?}", fake.calls());
    }
}

#[tokio::test]
async fn usage_report_lists_tagged_sandboxes_without_a_get() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let controller = crate::vps::controller::controller_id().unwrap();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.pages
        .lock()
        .unwrap()
        .push_back((vec![tagged("tg-vercel-listed", &controller)], None));
    let (rows, complete) = provider(&fake, ledger.path(), 2)
        .usage_report()
        .await
        .expect("usage report");
    assert!(complete);
    assert_eq!(
        rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
        ["tg-vercel-listed"]
    );
    assert_eq!(rows[0].status, "running");
    assert_eq!(fake.count("get"), 0, "{:?}", fake.calls());
    assert_eq!(fake.count("resume"), 0, "{:?}", fake.calls());
}

#[tokio::test]
async fn usage_report_is_incomplete_on_a_partial_listing() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi {
        endless: true,
        ..FakeApi::default()
    });
    let (_rows, complete) = provider(&fake, ledger.path(), 2)
        .usage_report()
        .await
        .expect("usage report");
    assert!(!complete, "a page-cap listing is a gap");
    assert_eq!(fake.count("resume"), 0);
}

#[tokio::test]
async fn usage_report_prices_snapshots_of_a_gone_sandbox_and_marks_partial_listings() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    registry::write_at(ledger.path(), &ledger_record(NAME, "ready")).unwrap();
    let fake = Arc::new(FakeApi {
        snapshots: vec!["snap_1".into()],
        snapshots_incomplete: true,
        ..FakeApi::default()
    });
    fake.gets.lock().unwrap().push_back(None);

    let (rows, complete) = provider(&fake, ledger.path(), 2)
        .usage_report()
        .await
        .expect("usage report");
    assert!(!complete, "the snapshot listing was partial");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].status, "gone");
    assert!(rows[0].session.is_none());
    assert!(rows[0].snapshots_usd_month > 0.0, "{rows:?}");
    assert_eq!(rows[0].snapshot_bytes, 1024);
    assert_eq!(fake.count("snapshot_usage"), 1, "{:?}", fake.calls());
}

#[tokio::test]
async fn create_body_denies_egress_by_default() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    *fake.create.lock().unwrap() = Some(Ok(view(NAME, SessionStatus::Running, Some("s1"))));
    let p = provider(&fake, ledger.path(), 2);
    p.create().await.expect("create");
    let body = fake.bodies.lock().unwrap()[0].clone();
    assert_eq!(
        body["networkPolicy"],
        serde_json::json!({"mode": "deny-all"})
    );
}

#[tokio::test]
async fn create_body_carries_the_registry_preset() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    *fake.create.lock().unwrap() = Some(Ok(view(NAME, SessionStatus::Running, Some("s1"))));
    let mut s = spec(2);
    s.egress = thegn_core::vercel::egress::resolve(
        thegn_core::config::SandboxEgress::Registries,
        &["example.org".to_string()],
    )
    .unwrap();
    let api: Arc<dyn Api> = fake.clone();
    let p = VercelProvider::with_client_for_test(s, api, ledger.path().to_path_buf())
        .expect("test provider admits its spec");
    p.create().await.expect("create");
    let body = fake.bodies.lock().unwrap()[0].clone();
    assert_eq!(body["networkPolicy"]["mode"], "custom");
    let allowed = body["networkPolicy"]["allowedDomains"].as_array().unwrap();
    assert!(allowed.iter().any(|d| d == "crates.io"), "{allowed:?}");
    assert!(allowed.iter().any(|d| d == "*.example.org"), "{allowed:?}");
}

#[tokio::test]
async fn resume_reapplies_the_configured_egress_policy() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.gets
        .lock()
        .unwrap()
        .push_back(Some(view(NAME, SessionStatus::Stopped, None)));
    *fake.resume.lock().unwrap() = Some(view(NAME, SessionStatus::Running, Some("sess_2")));
    let p = provider(&fake, ledger.path(), 2);
    p.session_for(NAME, Wake::Allow).await.unwrap();
    assert_eq!(fake.count("policy"), 1, "{:?}", fake.calls());
    assert_eq!(
        fake.policies.lock().unwrap().get(NAME),
        Some(&serde_json::json!({"mode": "deny-all"}))
    );
}

#[tokio::test]
async fn failed_resume_policy_put_is_retried_by_the_next_session_for() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.gets.lock().unwrap().extend([
        Some(view(NAME, SessionStatus::Stopped, None)),
        Some(view(NAME, SessionStatus::Running, Some("sess_2"))),
    ]);
    *fake.resume.lock().unwrap() = Some(view(NAME, SessionStatus::Running, Some("sess_2")));
    *fake.policy_fails.lock().unwrap() = 1;
    let p = provider(&fake, ledger.path(), 2);

    let error = p.session_for(NAME, Wake::Allow).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("applying the egress policy on resume failed"),
        "{error:#}"
    );
    assert!(fake.policies.lock().unwrap().get(NAME).is_none());

    // The sandbox is already running, so this call resumes nothing itself.
    assert_eq!(p.session_for(NAME, Wake::Never).await.unwrap(), "sess_2");
    assert_eq!(fake.count("resume"), 1, "{:?}", fake.calls());
    assert_eq!(fake.count("policy"), 2, "{:?}", fake.calls());
    assert_eq!(
        fake.policies.lock().unwrap().get(NAME),
        Some(&serde_json::json!({"mode": "deny-all"}))
    );

    // Same session, debt paid: no further PUT.
    assert_eq!(p.session_for(NAME, Wake::Allow).await.unwrap(), "sess_2");
    assert_eq!(fake.count("policy"), 2, "{:?}", fake.calls());
}

#[tokio::test]
async fn a_session_found_running_gets_no_policy() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.gets.lock().unwrap().extend([
        Some(view(NAME, SessionStatus::Running, Some("sess_1"))),
        Some(view(NAME, SessionStatus::Pending, Some("sess_2"))),
        Some(view(NAME, SessionStatus::Running, Some("sess_2"))),
    ]);
    let p = provider(&fake, ledger.path(), 2);
    assert_eq!(p.session_for(NAME, Wake::Allow).await.unwrap(), "sess_1");
    assert_eq!(p.session_for(NAME, Wake::Allow).await.unwrap(), "sess_2");
    assert_eq!(p.session_for(NAME, Wake::Never).await.unwrap(), "sess_2");
    assert_eq!(fake.count("resume"), 0, "{:?}", fake.calls());
    assert_eq!(fake.count("policy"), 0, "{:?}", fake.calls());
}

#[tokio::test]
async fn a_pending_resume_gets_its_policy_once_running() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.gets.lock().unwrap().extend([
        Some(view(NAME, SessionStatus::Stopped, None)),
        Some(view(NAME, SessionStatus::Running, Some("sess_2"))),
    ]);
    *fake.resume.lock().unwrap() = Some(view(NAME, SessionStatus::Pending, Some("sess_2")));
    let p = provider(&fake, ledger.path(), 2);
    for _ in 0..2 {
        assert_eq!(p.session_for(NAME, Wake::Allow).await.unwrap(), "sess_2");
    }
    assert_eq!(fake.count("policy"), 1, "{:?}", fake.calls());
}

/// A resume whose answer is lost still owes the policy, even if a read sees the
/// sandbox stopped before it comes up.
#[tokio::test]
async fn a_lost_resume_answer_still_owes_the_policy() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi {
        resume_lost: Mutex::new(1),
        ..FakeApi::default()
    });
    fake.gets.lock().unwrap().extend([
        Some(view(NAME, SessionStatus::Stopped, None)),
        Some(view(NAME, SessionStatus::Stopped, None)),
        Some(view(NAME, SessionStatus::Running, Some("sess_2"))),
    ]);
    let p = provider(&fake, ledger.path(), 2);
    p.session_for(NAME, Wake::Allow).await.unwrap_err();
    p.session_for(NAME, Wake::Never).await.unwrap_err();
    assert_eq!(fake.count("policy"), 0, "{:?}", fake.calls());

    for _ in 0..2 {
        assert_eq!(p.session_for(NAME, Wake::Allow).await.unwrap(), "sess_2");
        assert_eq!(fake.count("policy"), 1, "{:?}", fake.calls());
    }
    assert_eq!(fake.count("resume"), 1, "{:?}", fake.calls());
}

/// A refused resume started nothing, so a session found running later was
/// resumed by someone else and keeps its policy.
#[tokio::test]
async fn a_definite_non_resume_owes_no_policy() {
    let _state = thegn_core::testenv::IsolatedState::new();
    for resume_expired in [false, true] {
        let ledger = tempfile::tempdir().unwrap();
        // Without `resume_expired`, the unscripted resume answers "not found".
        let fake = Arc::new(FakeApi {
            resume_expired,
            ..FakeApi::default()
        });
        fake.gets.lock().unwrap().extend([
            Some(view(NAME, SessionStatus::Stopped, None)),
            Some(view(NAME, SessionStatus::Running, Some("sess_2"))),
        ]);
        let p = provider(&fake, ledger.path(), 2);
        p.session_for(NAME, Wake::Allow).await.unwrap_err();
        assert_eq!(p.session_for(NAME, Wake::Allow).await.unwrap(), "sess_2");
        assert_eq!(fake.count("policy"), 0, "{:?}", fake.calls());
    }
}

#[tokio::test]
async fn network_allow_survives_provision_capture_and_resume() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    let running = view(NAME, SessionStatus::Running, Some("sess_1"));
    *fake.create.lock().unwrap() = Some(Ok(running.clone()));
    let allow = ["example.com".to_string()];
    let rules = crate::provider::rules_from(&allow, &[]).unwrap();

    // Provision: create, then admission.
    let p = provider(&fake, ledger.path(), 2);
    p.create().await.unwrap();
    p.set_network_policy(NAME, &allow, &[]).await.unwrap();
    assert_eq!(p.get_network_policy(NAME).await.unwrap(), rules);
    assert!(allows(&fake, "example.com"));
    assert_eq!(fake.count("policy"), 1, "{:?}", fake.calls());

    // Capture: a new process, which also verifies the policy without a re-post.
    fake.gets.lock().unwrap().push_back(Some(running));
    let reader = provider(&fake, ledger.path(), 2);
    reader
        .run_exec(NAME, &["true".into()], None, &[], Wake::Never)
        .await
        .unwrap();
    assert_eq!(reader.get_network_policy(NAME).await.unwrap(), rules);
    assert!(allows(&fake, "example.com"));
    assert_eq!(fake.count("policy"), 1, "{:?}", fake.calls());

    // Resume from another new process: the sandbox-level call, which the client
    // also posts to the running session, so the two policies stay equal.
    fake.policies.lock().unwrap().clear();
    *fake.gets.lock().unwrap() = VecDeque::from([Some(view(NAME, SessionStatus::Stopped, None))]);
    *fake.resume.lock().unwrap() = Some(view(NAME, SessionStatus::Running, Some("sess_2")));
    let bridge = provider(&fake, ledger.path(), 2);
    bridge.session_for(NAME, Wake::Allow).await.unwrap();
    assert!(allows(&fake, "example.com"));
    assert_eq!(fake.count("policy"), 2, "{:?}", fake.calls());

    // Entries removed from the config do not come back on a later resume.
    bridge.record_network_lists(NAME, &[], &[]).await.unwrap();
    let later = provider(&fake, ledger.path(), 2);
    later.session_for(NAME, Wake::Allow).await.unwrap();
    assert_eq!(
        fake.policies.lock().unwrap().get(NAME),
        Some(&serde_json::json!({"mode": "deny-all"}))
    );
}

#[tokio::test]
async fn admission_keeps_the_provider_egress() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    let p = provider_with_egress(&fake, ledger.path(), &["crates.io", "github.com"]);
    p.set_network_policy(NAME, &["example.com".into()], &["github.com".into()])
        .await
        .unwrap();
    assert!(allows(&fake, "crates.io"));
    assert!(allows(&fake, "example.com"));
    assert!(!allows(&fake, "github.com"));
}

#[tokio::test]
async fn a_pending_job_create_never_loses_the_toolchain_hosts() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    let pending = view(NAME, SessionStatus::Pending, Some("sess_1"));
    *fake.create.lock().unwrap() = Some(Ok(pending.clone()));
    fake.gets.lock().unwrap().extend([
        Some(pending),
        Some(view(NAME, SessionStatus::Running, Some("sess_1"))),
    ]);
    let p = provider(&fake, ledger.path(), 2);
    p.create_named_with_lists(NAME, 60_000, NetworkLists::for_job())
        .await
        .unwrap();
    assert!(allows(&fake, "static.rust-lang.org"));
    assert_eq!(p.session_for(NAME, Wake::Never).await.unwrap(), "sess_1");
    assert_eq!(fake.count("policy"), 0, "{:?}", fake.calls());

    // Even a resume from another process sends the job's own policy.
    fake.policies.lock().unwrap().clear();
    *fake.gets.lock().unwrap() = VecDeque::from([Some(view(NAME, SessionStatus::Stopped, None))]);
    *fake.resume.lock().unwrap() = Some(view(NAME, SessionStatus::Running, Some("sess_2")));
    let other = provider(&fake, ledger.path(), 2);
    other.session_for(NAME, Wake::Allow).await.unwrap();
    assert!(allows(&fake, "static.rust-lang.org"));
}

#[tokio::test]
async fn older_policy_success_does_not_settle_a_later_resume() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let ledger = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeApi::default());
    fake.gets.lock().unwrap().extend([
        Some(view(NAME, SessionStatus::Stopped, None)),
        Some(view(NAME, SessionStatus::Stopped, None)),
        Some(view(NAME, SessionStatus::Running, Some("sess_b"))),
    ]);
    *fake.resume.lock().unwrap() = Some(view(NAME, SessionStatus::Running, Some("sess_a")));
    let gate = Arc::new(tokio::sync::Notify::new());
    let waiting = Arc::new(tokio::sync::Semaphore::new(0));
    *fake.policy_pause.lock().unwrap() = Some(gate.clone());
    *fake.policy_waiting.lock().unwrap() = Some(waiting.clone());
    *fake.policy_fails.lock().unwrap() = 1;
    let p = Arc::new(provider(&fake, ledger.path(), 2));

    let first_provider = p.clone();
    let first = tokio::spawn(async move { first_provider.session_for(NAME, Wake::Allow).await });
    waiting.acquire().await.unwrap().forget();

    *fake.resume.lock().unwrap() = Some(view(NAME, SessionStatus::Running, Some("sess_b")));
    assert!(p.session_for(NAME, Wake::Allow).await.is_err());
    gate.notify_one();
    assert_eq!(first.await.unwrap().unwrap(), "sess_a");

    assert_eq!(p.session_for(NAME, Wake::Allow).await.unwrap(), "sess_b");
    assert_eq!(fake.count("policy"), 3, "{:?}", fake.calls());
}
