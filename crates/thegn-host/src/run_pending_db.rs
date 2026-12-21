//! User initiated DB work whose results are applied by the loop.
//!
//! Critical jobs whose database cannot be opened remain retained for retry, so their pending UI status
//! stays until the database returns; this is intentional because those writes have not been lost.

use thegn_core::store::{AccountStore, WorkspaceStore};

/// Sends a terminal failure if a pending-result job disappears before its
/// normal sink runs. If the job panics first (for example in `store_host_def`),
/// this also fires during unwind and reports "database writer unavailable"
/// rather than leaving the UI pending forever.
struct ResultOnDrop<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> ResultOnDrop<F> {
    fn new(notify_failure: F) -> Self {
        Self(Some(notify_failure))
    }

    fn disarm(&mut self) {
        self.0.take();
    }
}

impl<F: FnOnce()> Drop for ResultOnDrop<F> {
    fn drop(&mut self) {
        if let Some(notify_failure) = self.0.take() {
            notify_failure();
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum PendingDbResult {
    AccountAdded {
        pane: u32,
        provider: String,
        name: String,
        dir: String,
    },
    AccountAddFailed {
        provider: String,
        error: String,
    },
    ApplyLayout {
        seq: u64,
        tab: String,
        name: String,
        spec: Option<crate::layout_spec::LayoutSpec>,
    },
    Preset {
        seq: u64,
        group: String,
        worktree: String,
        preset: thegn_core::config::Preset,
        spec: Option<crate::layout_spec::LayoutSpec>,
    },
    Template {
        tab: String,
        worktree: String,
        fallback_commands: Vec<String>,
        spec: Option<crate::layout_spec::LayoutSpec>,
        remember_agent: Option<String>,
    },
    Dropped {
        seq: u64,
        status: String,
    },
    WriteFailed {
        status: String,
    },
    PoolTarget {
        status: String,
    },
    HostAdded {
        name: String,
        defs: Vec<(String, thegn_core::host_config::HostConfig)>,
        then: HostAddThen,
    },
    HostAddFailed {
        status: String,
    },
}

#[derive(Debug, Clone)]
pub(crate) enum HostAddThen {
    Wizard { repo_root: std::path::PathBuf },
    Panel,
}

pub(crate) struct HostAddRequest {
    pub(crate) name: String,
    pub(crate) hc: thegn_core::host_config::HostConfig,
    pub(crate) cfg_has_name: bool,
    pub(crate) then: HostAddThen,
    pub(crate) now: i64,
}

#[derive(Debug, Default)]
pub(crate) struct RequestFence {
    next: u64,
    latest_layout: u64,
}

impl RequestFence {
    fn next(&mut self) -> u64 {
        self.next = self.next.wrapping_add(1);
        self.next
    }

    pub(crate) fn begin_layout(&mut self) -> u64 {
        let seq = self.next();
        self.latest_layout = seq;
        seq
    }

    pub(crate) fn accepts_layout(&self, seq: u64) -> bool {
        self.latest_layout == seq
    }
}

pub(crate) fn apply_dropped_layout_status(
    fence: &RequestFence,
    seq: u64,
    status: String,
    ui_status: &mut String,
) -> bool {
    if !fence.accepts_layout(seq) {
        return false;
    }
    *ui_status = status;
    true
}

#[derive(Debug, Clone)]
pub(crate) enum ApplyLayoutPlan {
    Stale,
    ChangedTab,
    Missing,
    Apply(crate::layout_spec::LayoutSpec),
}

#[derive(Debug, Clone)]
pub(crate) enum PresetDrainPlan {
    Stale,
    ChangedWorktree,
    Apply(crate::layout_spec::LayoutSpec),
    FallBackToCommands,
    NothingToLaunch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PresetApplyOutcome {
    Applied,
    NothingSpawned,
}

pub(crate) fn plan_preset_apply(spawned: bool) -> PresetApplyOutcome {
    if spawned {
        PresetApplyOutcome::Applied
    } else {
        PresetApplyOutcome::NothingSpawned
    }
}

pub(crate) fn plan_preset_drain(
    accepts: bool,
    active_worktree: Option<&str>,
    worktree: &str,
    spec: Option<crate::layout_spec::LayoutSpec>,
    has_commands: bool,
) -> PresetDrainPlan {
    if !accepts {
        PresetDrainPlan::Stale
    } else if active_worktree != Some(worktree) {
        PresetDrainPlan::ChangedWorktree
    } else if let Some(spec) = spec {
        PresetDrainPlan::Apply(spec)
    } else if has_commands {
        PresetDrainPlan::FallBackToCommands
    } else {
        PresetDrainPlan::NothingToLaunch
    }
}

pub(crate) fn plan_apply_layout(
    is_latest: bool,
    active_tab: Option<&str>,
    requested_tab: &str,
    spec: Option<crate::layout_spec::LayoutSpec>,
) -> ApplyLayoutPlan {
    if !is_latest {
        ApplyLayoutPlan::Stale
    } else if active_tab != Some(requested_tab) {
        ApplyLayoutPlan::ChangedTab
    } else if let Some(spec) = spec {
        ApplyLayoutPlan::Apply(spec)
    } else {
        ApplyLayoutPlan::Missing
    }
}

pub(crate) fn account_gone_pane_status(provider: &str, name: &str) -> String {
    format!("Account {provider}:{name} registered; focused pane closed, run the login yourself")
}

/// The line typed into the focused pane to log a freshly added account in.
/// The credential dir comes from `$XDG_STATE_HOME`/`$HOME` and may hold spaces
/// or shell metacharacters, so every word is shell-quoted.
pub(crate) fn account_login_line(home_env: &str, dir: &str, login_argv: &[&str]) -> Option<String> {
    if dir.chars().any(char::is_control) {
        return None;
    }
    Some(format!(
        "{home_env}={} {}\n",
        thegn_core::util::sh_quote(dir),
        login_argv
            .iter()
            .map(|arg| thegn_core::util::sh_quote(arg))
            .collect::<Vec<_>>()
            .join(" ")
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AccountAddDrainStatus {
    LoginQueued,
    PaneNotReading,
    PaneClosed,
}

pub(crate) fn account_add_drain_status(pane_exists: bool, write_ok: bool) -> AccountAddDrainStatus {
    match (pane_exists, write_ok) {
        (false, _) => AccountAddDrainStatus::PaneClosed,
        (true, true) => AccountAddDrainStatus::LoginQueued,
        (true, false) => AccountAddDrainStatus::PaneNotReading,
    }
}

pub(crate) fn dropped_layout_status() -> &'static str {
    "Apply layout: database busy, try again"
}

pub(crate) fn dropped_preset_status(preset: &str) -> String {
    format!("Preset {preset}: database busy, try again")
}

pub(crate) fn template_spec(
    spec: Option<crate::layout_spec::LayoutSpec>,
    fallback_commands: &[String],
) -> Option<crate::layout_spec::LayoutSpec> {
    spec.or_else(|| {
        (!fallback_commands.is_empty())
            .then(|| crate::layout_spec::LayoutSpec::even_split(fallback_commands))
    })
}

pub(crate) fn template_agent_claim(
    template_agent: Option<&str>,
    saved_layout: Option<&crate::layout_spec::LayoutSpec>,
    preset_agent: Option<String>,
) -> Option<String> {
    let explicit_agent = template_agent.is_some_and(|agent| !agent.trim().is_empty());
    (!explicit_agent && saved_layout.is_none())
        .then_some(preset_agent)
        .flatten()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TemplateTabPlan {
    pub(crate) target: usize,
    pub(crate) restore: Option<usize>,
}

#[derive(Debug, Clone)]
pub(crate) struct TemplateDrainPlan {
    pub(crate) target: usize,
    pub(crate) restore: Option<usize>,
    pub(crate) spec: Option<crate::layout_spec::LayoutSpec>,
}

pub(crate) fn template_tab_plan(active: usize, target: usize) -> TemplateTabPlan {
    TemplateTabPlan {
        target,
        restore: (active != target).then_some(active),
    }
}

pub(crate) fn plan_template_drain(
    active: usize,
    target: usize,
    spec: Option<crate::layout_spec::LayoutSpec>,
    fallback_commands: &[String],
) -> TemplateDrainPlan {
    let tabs = template_tab_plan(active, target);
    TemplateDrainPlan {
        target: tabs.target,
        restore: tabs.restore,
        spec: template_spec(spec, fallback_commands),
    }
}

fn spec_from_db(db: &thegn_core::db::Db, name: &str) -> Option<crate::layout_spec::LayoutSpec> {
    db.get_layout(name)
        .ok()
        .flatten()
        .and_then(|json| crate::layout_spec::LayoutSpec::from_json(&json).ok())
}

fn preset_result_from_db(
    db: &thegn_core::db::Db,
    seq: u64,
    group: String,
    worktree: String,
    preset: thegn_core::config::Preset,
) -> PendingDbResult {
    let spec = preset.layout_name().and_then(|name| spec_from_db(db, name));
    PendingDbResult::Preset {
        seq,
        group,
        worktree,
        preset,
        spec,
    }
}

fn send_result(
    tx: &tokio::sync::mpsc::UnboundedSender<PendingDbResult>,
    waker: &termwiz::terminal::TerminalWaker,
    result: PendingDbResult,
) {
    if let Err(error) = tx.send(result) {
        tracing::debug!(target: "thegn::db", %error, "pending DB result receiver is gone");
    }
    if let Err(error) = waker.wake() {
        tracing::debug!(target: "thegn::db", %error, "pending DB result wake failed");
    }
}

fn report_write_result(
    result: Result<(), String>,
    on_err: impl FnOnce(String) -> String,
    notify: impl FnOnce(PendingDbResult),
) {
    if let Err(error) = result {
        notify(PendingDbResult::WriteFailed {
            status: on_err(error),
        });
    }
}

pub(crate) fn queue_reported_write(
    tx: &tokio::sync::mpsc::UnboundedSender<PendingDbResult>,
    waker: &termwiz::terminal::TerminalWaker,
    job: impl FnOnce(&thegn_core::db::Db) -> Result<(), String> + Send + 'static,
    on_err: impl FnOnce(String) -> String + Send + 'static,
) {
    let tx = tx.clone();
    let waker = waker.clone();
    crate::db_task::persist_critical(move |db| {
        report_write_result(job(db), on_err, |result| send_result(&tx, &waker, result));
    });
}

pub(crate) fn queue_pool_target_adjust(
    tx: &tokio::sync::mpsc::UnboundedSender<PendingDbResult>,
    waker: &termwiz::terminal::TerminalWaker,
    cfg: thegn_core::config::Config,
    wt: String,
    delta: i64,
) {
    crate::db_task::persist_critical(pool_target_job(tx, waker, cfg, wt, delta));
}

fn pool_target_job(
    tx: &tokio::sync::mpsc::UnboundedSender<PendingDbResult>,
    waker: &termwiz::terminal::TerminalWaker,
    cfg: thegn_core::config::Config,
    wt: String,
    delta: i64,
) -> impl FnOnce(&thegn_core::db::Db) + Send + 'static {
    let tx = tx.clone();
    let waker = waker.clone();
    let failure_tx = tx.clone();
    let failure_waker = waker.clone();
    let mut result_on_drop = ResultOnDrop::new(move || {
        send_result(
            &failure_tx,
            &failure_waker,
            PendingDbResult::PoolTarget {
                status: "pool target: not saved (database writer unavailable)".into(),
            },
        );
    });
    move |db| {
        run_pool_target_adjust(db, &cfg, &wt, delta, |result| {
            send_result(&tx, &waker, result);
            result_on_drop.disarm();
        });
    }
}

fn run_pool_target_adjust(
    db: &thegn_core::db::Db,
    cfg: &thegn_core::config::Config,
    wt: &str,
    delta: i64,
    notify: impl FnOnce(PendingDbResult),
) {
    let status = crate::handlers::provision::adjust_pool_target(db, cfg, wt, delta);
    notify(PendingDbResult::PoolTarget { status });
}

pub(crate) fn queue_host_add(
    tx: &tokio::sync::mpsc::UnboundedSender<PendingDbResult>,
    waker: &termwiz::terminal::TerminalWaker,
    request: HostAddRequest,
) {
    crate::db_task::persist_critical(host_add_job(tx, waker, request));
}

fn host_add_job(
    tx: &tokio::sync::mpsc::UnboundedSender<PendingDbResult>,
    waker: &termwiz::terminal::TerminalWaker,
    request: HostAddRequest,
) -> impl FnOnce(&thegn_core::db::Db) + Send + 'static {
    let tx = tx.clone();
    let waker = waker.clone();
    let failure_tx = tx.clone();
    let failure_waker = waker.clone();
    let mut result_on_drop = ResultOnDrop::new(move || {
        send_result(
            &failure_tx,
            &failure_waker,
            PendingDbResult::HostAddFailed {
                status: "add host: not saved (database writer unavailable)".into(),
            },
        );
    });
    move |db| {
        let result = crate::handlers::wizard::store_host_def(
            db,
            &request.name,
            &request.hc,
            request.cfg_has_name,
            request.now,
        );
        run_host_add(request, result, |result| {
            send_result(&tx, &waker, result);
            result_on_drop.disarm();
        });
    }
}

fn run_host_add(
    request: HostAddRequest,
    result: Result<(String, Vec<(String, thegn_core::host_config::HostConfig)>), String>,
    notify: impl FnOnce(PendingDbResult),
) {
    match result {
        Ok((alias, defs)) => notify(PendingDbResult::HostAdded {
            name: alias,
            defs,
            then: request.then,
        }),
        Err(error) => notify(PendingDbResult::HostAddFailed {
            status: format!("add host: {error}"),
        }),
    }
}

async fn send_dropped_result(
    done_rx: tokio::sync::oneshot::Receiver<()>,
    seq: u64,
    status: String,
    tx: &tokio::sync::mpsc::UnboundedSender<PendingDbResult>,
) -> bool {
    if done_rx.await.is_ok() {
        return false;
    }
    if let Err(error) = tx.send(PendingDbResult::Dropped { seq, status }) {
        tracing::debug!(target: "thegn::db", %error, "pending DB result receiver is gone");
        return false;
    }
    true
}

pub(crate) fn queue_apply_layout(
    seq: u64,
    tab: String,
    name: String,
    tx: &tokio::sync::mpsc::UnboundedSender<PendingDbResult>,
    waker: &termwiz::terminal::TerminalWaker,
) {
    let tx = tx.clone();
    let wake = waker.clone();
    let fallback_tx = tx.clone();
    let fallback_wake = wake.clone();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    crate::db_task::persist(move |db| {
        send_result(
            &tx,
            &wake,
            PendingDbResult::ApplyLayout {
                seq,
                tab,
                name: name.clone(),
                spec: spec_from_db(db, &name),
            },
        );
        if done_tx.send(()).is_err() {
            tracing::debug!(target: "thegn::db", "layout completion receiver is gone");
        }
    });
    tokio::spawn(async move {
        if send_dropped_result(
            done_rx,
            seq,
            dropped_layout_status().to_owned(),
            &fallback_tx,
        )
        .await
            && let Err(error) = fallback_wake.wake()
        {
            tracing::debug!(target: "thegn::db", %error, "pending DB result wake failed");
        }
    });
}

pub(crate) fn queue_preset_layout(
    seq: u64,
    group: String,
    worktree: String,
    preset: thegn_core::config::Preset,
    tx: &tokio::sync::mpsc::UnboundedSender<PendingDbResult>,
    waker: &termwiz::terminal::TerminalWaker,
) {
    queue_preset_layout_with_enqueue(seq, group, worktree, preset, tx, waker, |job| {
        crate::db_task::persist(job);
    });
}

fn queue_preset_layout_with_enqueue(
    seq: u64,
    group: String,
    worktree: String,
    preset: thegn_core::config::Preset,
    tx: &tokio::sync::mpsc::UnboundedSender<PendingDbResult>,
    waker: &termwiz::terminal::TerminalWaker,
    enqueue: impl FnOnce(Box<dyn FnOnce(&thegn_core::db::Db) + Send + 'static>),
) {
    let job_tx = tx.clone();
    let job_wake = waker.clone();
    let fallback_tx = tx.clone();
    let fallback_wake = waker.clone();
    let dropped_status = dropped_preset_status(&preset.name);
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    enqueue(Box::new(move |db| {
        send_result(
            &job_tx,
            &job_wake,
            preset_result_from_db(db, seq, group, worktree, preset),
        );
        if done_tx.send(()).is_err() {
            tracing::debug!(target: "thegn::db", "preset completion receiver is gone");
        }
    }));
    tokio::spawn(async move {
        if send_dropped_result(done_rx, seq, dropped_status, &fallback_tx).await
            && let Err(error) = fallback_wake.wake()
        {
            tracing::debug!(target: "thegn::db", %error, "pending DB result wake failed");
        }
    });
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn queue_template(
    tab: String,
    worktree: String,
    layout_name: Option<String>,
    fallback_commands: Vec<String>,
    template_agent: Option<String>,
    preset_agent: Option<String>,
    tx: &tokio::sync::mpsc::UnboundedSender<PendingDbResult>,
    waker: &termwiz::terminal::TerminalWaker,
) {
    if let Some(name) = layout_name.filter(|name| !name.trim().is_empty()) {
        let job_tx = tx.clone();
        let job_wake = waker.clone();
        let fallback_tx = tx.clone();
        let fallback_wake = waker.clone();
        let job_tab = tab.clone();
        let job_worktree = worktree.clone();
        let job_commands = fallback_commands.clone();
        let fallback_worktree = worktree.clone();
        let fallback_template_agent = template_agent.clone();
        let fallback_agent = preset_agent.clone();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        crate::db_task::persist(move |db| {
            let spec = spec_from_db(db, &name);
            let remember_agent =
                template_agent_claim(template_agent.as_deref(), spec.as_ref(), preset_agent);
            send_result(
                &job_tx,
                &job_wake,
                PendingDbResult::Template {
                    tab: job_tab,
                    worktree: job_worktree,
                    fallback_commands: job_commands,
                    spec,
                    remember_agent,
                },
            );
            if done_tx.send(()).is_err() {
                tracing::debug!(target: "thegn::db", "template completion receiver is gone");
            }
        });
        tokio::spawn(async move {
            if done_rx.await.is_err() {
                send_result(
                    &fallback_tx,
                    &fallback_wake,
                    PendingDbResult::Template {
                        tab,
                        worktree: fallback_worktree,
                        fallback_commands,
                        spec: None,
                        remember_agent: template_agent_claim(
                            fallback_template_agent.as_deref(),
                            None,
                            fallback_agent,
                        ),
                    },
                );
            }
        });
    } else {
        send_result(
            tx,
            waker,
            PendingDbResult::Template {
                tab,
                worktree,
                fallback_commands,
                spec: None,
                remember_agent: None,
            },
        );
    }
}

pub(crate) fn queue_account_add(
    pane: u32,
    provider: String,
    cfg: thegn_core::config::Config,
    tx: &tokio::sync::mpsc::UnboundedSender<PendingDbResult>,
    waker: &termwiz::terminal::TerminalWaker,
) {
    crate::db_task::persist_critical(account_add_job(pane, provider, cfg, tx, waker));
}

/// The account-add writer job. Like `host_add_job`, a job that is dropped
/// before it runs (closed writer, panic in `add_account`) still reports a
/// terminal failure, so the "Adding … account…" status never sticks.
fn account_add_job(
    pane: u32,
    provider: String,
    cfg: thegn_core::config::Config,
    tx: &tokio::sync::mpsc::UnboundedSender<PendingDbResult>,
    waker: &termwiz::terminal::TerminalWaker,
) -> impl FnOnce(&thegn_core::db::Db) + Send + 'static {
    let tx = tx.clone();
    let wake = waker.clone();
    let failure_tx = tx.clone();
    let failure_waker = waker.clone();
    let failure_provider = provider.clone();
    let mut result_on_drop = ResultOnDrop::new(move || {
        send_result(
            &failure_tx,
            &failure_waker,
            PendingDbResult::AccountAddFailed {
                provider: failure_provider,
                error: "not saved (database writer unavailable)".into(),
            },
        );
    });
    move |db| {
        let result = add_account(db, &provider, &cfg);
        let message = match result {
            Ok((name, dir)) => PendingDbResult::AccountAdded {
                pane,
                provider,
                name,
                dir,
            },
            Err(error) => {
                tracing::warn!(target: "thegn::db", %error, "account add failed");
                PendingDbResult::AccountAddFailed {
                    provider,
                    error: error.to_string(),
                }
            }
        };
        send_result(&tx, &wake, message);
        result_on_drop.disarm();
    }
}

const MAX_NEW_ACCOUNT_PROBES: usize = 64;

fn add_account(
    db: &thegn_core::db::Db,
    provider: &str,
    cfg: &thegn_core::config::Config,
) -> anyhow::Result<(String, String)> {
    if thegn_core::account::provider(provider).is_none() {
        anyhow::bail!("unknown account provider \"{provider}\"");
    }
    let mut taken: std::collections::HashSet<String> = db
        .list_accounts(provider)?
        .into_iter()
        .map(|(name, _, _)| name)
        .collect();
    taken.extend(
        cfg.accounts
            .iter()
            .filter(|account| account.provider == provider)
            .map(|account| account.name.clone()),
    );
    let attempts = taken.len() + MAX_NEW_ACCOUNT_PROBES;
    for n in 1..=attempts {
        let name = format!("acct{n}");
        if taken.contains(&name) {
            continue;
        }
        let (dir, identity) =
            match thegn_core::account::create_managed_home_with_identity(provider, &name) {
                Ok(created) => created,
                Err(thegn_core::account::AccountHomeError::HomeExists { .. }) => continue,
                Err(error) => return Err(error.into()),
            };
        let dir_string = dir.to_string_lossy().into_owned();
        if let Err(error) =
            db.put_account(provider, &name, &dir_string, true, thegn_core::util::now())
        {
            // Without a row the fresh home would read as a forgotten one and
            // burn this name for every later add; release it while it still
            // holds only the owner marker.
            if let Err(cleanup) =
                thegn_core::account::discard_created_home(provider, &name, &identity)
            {
                tracing::warn!(target: "thegn::db", %cleanup, %provider, %name, "unregistered account home cleanup failed");
            }
            return Err(error);
        }
        return Ok((name, dir_string));
    }
    anyhow::bail!("no free managed account name for {provider} after {attempts} attempts")
}

pub(crate) fn persist_account_binding(worktree: String, provider: String, name: String) {
    crate::db_task::persist_critical(move |db| {
        if let Err(error) = set_account_binding(db, &worktree, &provider, &name) {
            tracing::warn!(target: "thegn::db", %error, "account binding persist failed");
        }
    });
}

pub(crate) fn set_account_binding(
    db: &thegn_core::db::Db,
    worktree: &str,
    provider: &str,
    name: &str,
) -> anyhow::Result<()> {
    let slug = super::bundle_scope_slug(db, worktree)?;
    let bind = if slug.is_some() {
        thegn_core::account::Bind::Workspace
    } else {
        thegn_core::account::Bind::Global
    };
    thegn_core::account::set_active(db, bind, worktree, slug.as_deref(), provider, name)
}

pub(crate) fn persist_bundle_binding(worktree: String, name: Option<String>) {
    crate::db_task::persist_critical(move |db| {
        if let Err(error) = set_bundle_binding(db, &worktree, name.as_deref()) {
            tracing::warn!(target: "thegn::db", %error, "bundle binding persist failed");
        }
    });
}

/// Pin (`Some`) or clear (`None`) the env bundle for `worktree` at the scope
/// its workspace gives it. The DB half of [`persist_bundle_binding`], shared
/// with the control API's `bindings.set`.
pub(crate) fn set_bundle_binding(
    db: &thegn_core::db::Db,
    worktree: &str,
    name: Option<&str>,
) -> anyhow::Result<()> {
    let slug = super::bundle_scope_slug(db, worktree)?;
    let bind = if slug.is_some() {
        thegn_core::bundle::Bind::Workspace
    } else {
        thegn_core::bundle::Bind::Global
    };
    match name {
        Some(name) => thegn_core::bundle::set_active(db, bind, worktree, slug.as_deref(), name),
        None => thegn_core::bundle::clear_active(db, bind, worktree, slug.as_deref()),
    }
}

pub(crate) fn persist_identity_binding(worktree: String, name: Option<String>) {
    crate::db_task::persist_critical(move |db| {
        if let Err(error) = set_identity_binding(db, &worktree, name.as_deref()) {
            tracing::warn!(target: "thegn::db", %error, "identity binding persist failed");
        }
    });
}

/// Pin (`Some`) or clear (`None`) the identity for `worktree`; the DB half of
/// [`persist_identity_binding`], shared with the control API's `bindings.set`.
pub(crate) fn set_identity_binding(
    db: &thegn_core::db::Db,
    worktree: &str,
    name: Option<&str>,
) -> anyhow::Result<()> {
    let slug = super::bundle_scope_slug(db, worktree)?;
    let bind = if slug.is_some() {
        thegn_core::bundle::Bind::Workspace
    } else {
        thegn_core::bundle::Bind::Global
    };
    match name {
        Some(name) => thegn_core::identity::set_active(db, bind, worktree, slug.as_deref(), name),
        None => thegn_core::identity::clear_active(db, bind, worktree, slug.as_deref()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_spec() -> crate::layout_spec::LayoutSpec {
        crate::layout_spec::LayoutSpec::even_split(&["one".to_string(), "two".to_string()])
    }

    #[test]
    fn reported_write_sends_exactly_one_failure_and_nothing_on_success() {
        let mut results = Vec::new();
        report_write_result(
            Err("locked".into()),
            |error| format!("failed: {error}"),
            |r| results.push(r),
        );
        report_write_result(
            Ok(()),
            |error| format!("failed: {error}"),
            |r| results.push(r),
        );
        assert!(matches!(
            results.as_slice(),
            [PendingDbResult::WriteFailed { status }] if status == "failed: locked"
        ));
    }

    #[test]
    fn apply_layout_result_for_superseded_seq_is_dropped() {
        let mut fence = RequestFence::default();
        let old = fence.begin_layout();
        let latest = fence.begin_layout();
        assert!(!fence.accepts_layout(old));
        assert!(matches!(
            plan_apply_layout(
                fence.accepts_layout(old),
                Some("repo/main"),
                "repo/main",
                Some(sample_spec())
            ),
            ApplyLayoutPlan::Stale
        ));
        assert!(fence.accepts_layout(latest));
    }

    #[test]
    fn apply_layout_result_for_changed_tab_is_refused() {
        assert!(matches!(
            plan_apply_layout(true, Some("repo/other"), "repo/main", Some(sample_spec())),
            ApplyLayoutPlan::ChangedTab
        ));
    }

    #[test]
    fn preset_drain_plan_covers_fence_worktree_layout_and_fallback() {
        let worktree = "/repo/main";
        let spec = sample_spec();
        let cases = [
            (false, Some(worktree), Some(spec.clone()), true, "stale"),
            (
                true,
                Some("/repo/other"),
                Some(spec.clone()),
                true,
                "changed",
            ),
            (true, Some(worktree), Some(spec.clone()), false, "apply"),
            (true, Some(worktree), None, true, "commands"),
            (true, Some(worktree), None, false, "nothing"),
        ];
        for (accepts, active, candidate, commands, expected) in cases {
            let actual = plan_preset_drain(accepts, active, worktree, candidate, commands);
            match expected {
                "stale" => assert!(matches!(actual, PresetDrainPlan::Stale)),
                "changed" => assert!(matches!(actual, PresetDrainPlan::ChangedWorktree)),
                "apply" => assert!(matches!(actual, PresetDrainPlan::Apply(_))),
                "commands" => assert!(matches!(actual, PresetDrainPlan::FallBackToCommands)),
                "nothing" => assert!(matches!(actual, PresetDrainPlan::NothingToLaunch)),
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn preset_apply_plan_only_marks_spawned_layouts_as_applied() {
        assert_eq!(plan_preset_apply(true), PresetApplyOutcome::Applied);
        assert_eq!(plan_preset_apply(false), PresetApplyOutcome::NothingSpawned);
    }

    #[test]
    fn preset_result_reads_saved_layout_and_keeps_request_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let db = thegn_core::db::Db::open_at(&dir.path().join("thegn.db")).unwrap();
        let expected = sample_spec();
        db.put_layout("saved", &expected.to_json().unwrap())
            .unwrap();
        let preset = thegn_core::config::Preset {
            name: "test".into(),
            layout: Some("saved".into()),
            ..Default::default()
        };
        assert!(matches!(
            preset_result_from_db(&db, 17, "repo/main".into(), "/repo/main".into(), preset),
            PendingDbResult::Preset {
                seq: 17,
                spec: Some(spec),
                ..
            } if spec == expected
        ));
    }

    #[test]
    fn template_drain_plan_applies_to_its_tab_and_restores_previous() {
        let commands = vec!["one".to_string(), "two".to_string()];
        let plan = plan_template_drain(2, 5, None, &commands);
        assert_eq!(plan.target, 5);
        assert_eq!(plan.restore, Some(2));
        assert!(plan.spec.is_some());
        let same_tab = plan_template_drain(5, 5, None, &commands);
        assert_eq!(same_tab.restore, None);
    }

    #[test]
    fn dropped_layout_fallback_sends_a_dropped_result() {
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        drop(done_tx);
        let (result_tx, mut result_rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                send_dropped_result(done_rx, 7, dropped_layout_status().to_owned(), &result_tx)
                    .await
            });
        assert!(matches!(
            result_rx.try_recv(),
            Ok(PendingDbResult::Dropped { seq: 7, status }) if status == dropped_layout_status()
        ));
    }

    #[test]
    fn dropped_preset_queue_fallback_reaches_ui_with_preset_status() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let (result_tx, mut result_rx) = tokio::sync::mpsc::unbounded_channel();
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let mut fence = RequestFence::default();
        let seq = fence.begin_layout();
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                queue_preset_layout_with_enqueue(
                    seq,
                    "group".into(),
                    "/repo/main".into(),
                    thegn_core::config::Preset {
                        name: "review".into(),
                        ..Default::default()
                    },
                    &result_tx,
                    &waker,
                    drop,
                );
                let result = result_rx.recv().await.expect("preset fallback result");
                let PendingDbResult::Dropped { seq, status } = result else {
                    panic!("expected a dropped preset result");
                };
                let mut ui_status = String::new();
                assert!(apply_dropped_layout_status(
                    &fence,
                    seq,
                    status,
                    &mut ui_status,
                ));
                assert_eq!(ui_status, "Preset review: database busy, try again");
                assert!(!ui_status.contains("Apply layout"));
            });
    }

    #[test]
    fn dropped_account_add_job_reports_failure_once_and_running_job_reports_once() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();

        drop(account_add_job(
            7,
            "claude".into(),
            thegn_core::config::Config::default(),
            &tx,
            &waker,
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(PendingDbResult::AccountAddFailed { provider, error })
                if provider == "claude" && error == "not saved (database writer unavailable)"
        ));
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));

        let db = thegn_core::db::Db::open_memory().unwrap();
        account_add_job(
            7,
            "not-a-provider".into(),
            thegn_core::config::Config::default(),
            &tx,
            &waker,
        )(&db);
        assert!(matches!(
            rx.try_recv(),
            Ok(PendingDbResult::AccountAddFailed { provider, error })
                if provider == "not-a-provider" && error.contains("unknown account provider")
        ));
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn closed_writer_drops_account_add_job_and_guard_reports_failure() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        assert!(!crate::db_task::persist_critical_to_closed_writer_for_test(
            account_add_job(
                3,
                "claude".into(),
                thegn_core::config::Config::default(),
                &tx,
                &waker,
            )
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(PendingDbResult::AccountAddFailed { provider, .. }) if provider == "claude"
        ));
    }

    #[test]
    fn template_missing_row_falls_back_to_even_split() {
        let commands = vec!["one".to_string(), "two".to_string()];
        assert!(template_spec(None, &commands).is_some());
        assert!(template_spec(None, &[]).is_none());
    }

    #[test]
    fn template_preset_agent_claim_depends_on_saved_layout_resolution() {
        let saved_layout = sample_spec();
        assert_eq!(
            template_agent_claim(None, Some(&saved_layout), Some("claude".into())),
            None,
            "a resolved saved layout decides what runs"
        );
        assert_eq!(
            template_agent_claim(None, None, Some("claude".into())),
            Some("claude".into()),
            "missing saved layout uses the preset fallback commands"
        );
        assert_eq!(
            template_agent_claim(Some("codex"), None, Some("claude".into())),
            None,
            "an explicit template agent remains authoritative"
        );
    }

    #[test]
    fn account_login_line_quotes_the_credential_dir() {
        assert_eq!(
            account_login_line(
                "CLAUDE_CONFIG_DIR",
                "/home/John Smith/.local/state/thegn/accounts/claude/acct1",
                &["claude", "/login"],
            ),
            Some(
                concat!(
                    "CLAUDE_CONFIG_DIR='/home/John Smith/.local/state/thegn/accounts/claude/acct1' ",
                    "claude /login\n"
                )
                .into()
            )
        );
        assert_eq!(
            account_login_line("CODEX_HOME", "/s/it's;$(x)", &["codex", "login"]),
            Some("CODEX_HOME='/s/it'\\''s;$(x)' codex login\n".into())
        );
        assert_eq!(
            account_login_line("CODEX_HOME", "/state/acct1", &["codex", "login"]),
            Some("CODEX_HOME=/state/acct1 codex login\n".into())
        );
        assert_eq!(
            account_login_line("CODEX_HOME", "/state/has\tcontrol", &["codex", "login"]),
            None
        );
        assert_eq!(
            account_login_line("CODEX_HOME", "/state/has\rcontrol", &["codex", "login"]),
            None
        );
    }

    #[test]
    fn account_add_drain_distinguishes_closed_and_unwritable_panes() {
        assert_eq!(
            account_add_drain_status(false, false),
            AccountAddDrainStatus::PaneClosed
        );
        assert_eq!(
            account_add_drain_status(true, false),
            AccountAddDrainStatus::PaneNotReading
        );
        assert_eq!(
            account_add_drain_status(true, true),
            AccountAddDrainStatus::LoginQueued
        );
    }

    #[test]
    fn account_login_line_quotes_state_paths_with_spaces() {
        assert_eq!(
            account_login_line(
                "CODEX_HOME",
                "/state dir/codex/accounts/work",
                &["codex", "login"]
            ),
            Some("CODEX_HOME='/state dir/codex/accounts/work' codex login\n".into())
        );
    }

    #[test]
    fn account_binding_job_helper_sets_workspace_scope() {
        let dir = tempfile::tempdir().unwrap();
        let db = thegn_core::db::Db::open_at(&dir.path().join("thegn.db")).unwrap();
        db.put_workspace("/repo", "repo", "repo").unwrap();
        db.slug_for_repo("/repo", "repo").unwrap();
        db.put_worktree("repo/main", "/repo", "/repo/main", "main", None, None)
            .unwrap();
        set_account_binding(&db, "/repo/main", "claude", "acct1").unwrap();
        assert_eq!(
            thegn_core::account::active_name(
                &thegn_core::config::Config::default(),
                &db,
                "/repo/main",
                Some("repo"),
                "claude"
            ),
            Some("acct1".to_string())
        );
        assert_eq!(
            thegn_core::account::active_name(
                &thegn_core::config::Config::default(),
                &db,
                "/elsewhere",
                None,
                "claude"
            ),
            None
        );
    }

    #[test]
    fn binding_writes_preserve_global_bindings_when_repo_slug_decode_fails() {
        let state = tempfile::tempdir().unwrap();
        let path = state.path().join("bindings.sqlite");
        let db = thegn_core::db::Db::open_at(&path).unwrap();
        db.put_worktree("repo/main", "/repo", "/repo/main", "main", None, None)
            .unwrap();
        thegn_core::account::set_active(
            &db,
            thegn_core::account::Bind::Global,
            "/repo/main",
            None,
            "claude",
            "global-account",
        )
        .unwrap();
        thegn_core::bundle::set_active(
            &db,
            thegn_core::bundle::Bind::Global,
            "/repo/main",
            None,
            "global-bundle",
        )
        .unwrap();
        thegn_core::identity::set_active(
            &db,
            thegn_core::bundle::Bind::Global,
            "/repo/main",
            None,
            "global-identity",
        )
        .unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "INSERT INTO repo_slugs(repo_path, slug) VALUES('/other', X'00ff')",
                [],
            )
            .unwrap();

        assert!(set_account_binding(&db, "/repo/main", "claude", "workspace-account").is_err());
        assert!(set_bundle_binding(&db, "/repo/main", Some("workspace-bundle")).is_err());
        assert!(set_identity_binding(&db, "/repo/main", None).is_err());

        assert_eq!(
            thegn_core::account::active_name(
                &thegn_core::config::Config::default(),
                &db,
                "/repo/main",
                None,
                "claude"
            ),
            Some("global-account".to_string())
        );
        assert_eq!(
            thegn_core::bundle::active_name(
                &thegn_core::config::Config::default(),
                &db,
                "/repo/main",
                None
            ),
            Some("global-bundle".to_string())
        );
        assert_eq!(
            thegn_core::identity::active_name(&db, "/repo/main", None),
            Some("global-identity".to_string())
        );
    }

    #[test]
    fn account_add_helper_rejects_unknown_provider_with_db_open_at() {
        let dir = tempfile::tempdir().unwrap();
        let db = thegn_core::db::Db::open_at(&dir.path().join("thegn.db")).unwrap();
        let error = add_account(
            &db,
            "not-a-provider",
            &thegn_core::config::Config::default(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("unknown account provider"));
    }

    #[test]
    fn account_add_skips_a_name_whose_row_exists() {
        let state = crate::testenv::IsolatedState::new();
        let db = thegn_core::db::Db::open_at(&state.root().join("accounts.db")).unwrap();
        let existing_dir = thegn_core::account::ensure_managed_home("claude", "acct2").unwrap();
        let existing_dir_string = existing_dir.to_string_lossy().into_owned();
        db.put_account("claude", "acct2", &existing_dir_string, true, 1)
            .unwrap();

        let (name, _) = add_account(&db, "claude", &thegn_core::config::Config::default()).unwrap();

        assert_eq!(name, "acct1");
        let accounts = db.list_accounts("claude").unwrap();
        assert!(accounts.iter().any(|(name, _, _)| name == "acct1"));
        assert!(accounts.iter().any(|(name, _, _)| name == "acct2"));
    }

    #[test]
    fn account_add_releases_the_home_when_the_row_insert_fails() {
        let state = crate::testenv::IsolatedState::new();
        let db_path = state.root().join("accounts.db");
        let db = thegn_core::db::Db::open_at(&db_path).unwrap();
        let raw = rusqlite::Connection::open(&db_path).unwrap();
        raw.execute_batch(
            "CREATE TRIGGER fail_account_insert BEFORE INSERT ON accounts \
             BEGIN SELECT RAISE(ABORT, 'injected insert failure'); END;",
        )
        .unwrap();

        let error = add_account(&db, "claude", &thegn_core::config::Config::default()).unwrap_err();

        assert!(
            error.to_string().contains("injected insert failure"),
            "{error}"
        );
        assert!(!thegn_core::account::managed_dir("claude", "acct1").exists());
        raw.execute_batch("DROP TRIGGER fail_account_insert;")
            .unwrap();
        let (name, _) = add_account(&db, "claude", &thegn_core::config::Config::default()).unwrap();
        assert_eq!(name, "acct1");
    }

    #[test]
    fn account_add_never_adopts_a_forgotten_home() {
        let state = crate::testenv::IsolatedState::new();
        let db = thegn_core::db::Db::open_at(&state.root().join("accounts.db")).unwrap();
        let forgotten = thegn_core::account::ensure_managed_home("claude", "acct1").unwrap();

        let (name, dir) =
            add_account(&db, "claude", &thegn_core::config::Config::default()).unwrap();

        assert_eq!(name, "acct2");
        let expected_dir = thegn_core::account::managed_dir("claude", "acct2");
        assert_eq!(std::path::PathBuf::from(dir), expected_dir);
        assert_eq!(
            db.list_accounts("claude").unwrap(),
            vec![(
                "acct2".to_owned(),
                thegn_core::account::managed_dir("claude", "acct2")
                    .to_string_lossy()
                    .into_owned(),
                true,
            )]
        );
        assert!(forgotten.join(".thegn-account-owner").is_file());
    }

    #[test]
    fn account_add_reserves_config_names_before_creating_homes() {
        let state = crate::testenv::IsolatedState::new();
        let db = thegn_core::db::Db::open_at(&state.root().join("accounts.db")).unwrap();
        let mut cfg = thegn_core::config::Config::default();
        cfg.accounts.push(thegn_core::config::Account {
            name: "acct1".into(),
            provider: "claude".into(),
            dir: Some("/existing/acct1".into()),
        });

        let (name, _) = add_account(&db, "claude", &cfg).unwrap();

        assert_eq!(name, "acct2");
        assert!(!thegn_core::account::managed_dir("claude", "acct1").exists());
    }

    #[test]
    fn pool_target_result_is_sent_on_success_and_failure() {
        use thegn_core::store::WorkspaceStore as _;

        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree(
            "repo/main",
            "/repo",
            "/remote/wt",
            "main",
            Some(r#"{"control_prefix":["provider"],"path":"/remote/wt"}"#),
            None,
        )
        .unwrap();
        let cfg = thegn_core::config::Config::default();
        let mut results = Vec::new();
        run_pool_target_adjust(&db, &cfg, "/remote/wt", 1, |result| results.push(result));
        assert!(matches!(
            results.as_slice(),
            [PendingDbResult::PoolTarget { status }]
                if status == "warm pool target: 1 spare(s)"
        ));

        let db = thegn_core::db::Db::open_memory().unwrap();
        let mut results = Vec::new();
        run_pool_target_adjust(&db, &cfg, "/local/wt", 1, |result| results.push(result));
        assert!(matches!(
            results.as_slice(),
            [PendingDbResult::PoolTarget { status }]
                if status == "warm pool: only for provider (remote) workspaces"
        ));
    }

    #[test]
    fn store_host_def_persists_and_preserves_the_config_duplicate_rule() {
        use thegn_core::store::HostStore as _;

        let (name, hc) =
            thegn_core::host_config::parse_host_target("alice@host.example", None).unwrap();
        let db = thegn_core::db::Db::open_memory().unwrap();
        let (stored_name, defs) =
            crate::handlers::wizard::store_host_def(&db, &name, &hc, false, 123).unwrap();
        assert_eq!(stored_name, name);
        assert!(
            defs.iter()
                .any(|(stored, config)| stored == &name && config.ssh.host == hc.ssh.host)
        );

        let (config_name, config_hc) =
            thegn_core::host_config::parse_host_target("bob@config-only.example", None).unwrap();
        let (config_alias, config_defs) =
            crate::handlers::wizard::store_host_def(&db, &config_name, &config_hc, true, 124)
                .unwrap();
        assert!(config_alias.starts_with("config-only-example-"));
        assert!(
            config_defs
                .iter()
                .any(|(stored, _)| stored == &config_alias)
        );
        assert!(
            db.host_defs()
                .unwrap()
                .iter()
                .any(|(stored, _)| stored == &name)
        );
        assert!(
            !db.host_defs()
                .unwrap()
                .iter()
                .any(|(stored, _)| stored == &config_name)
        );
        assert!(!config_defs.iter().any(|(stored, _)| stored == &config_name));

        let (readded_name, readded) =
            crate::handlers::wizard::store_host_def(&db, &name, &hc, true, 125).unwrap();
        assert_eq!(readded_name, name);
        assert!(
            readded
                .iter()
                .any(|(stored, config)| stored == &name && config.ssh.host == hc.ssh.host)
        );
    }

    #[test]
    fn host_add_result_is_sent_once_on_success_and_failure() {
        let (name, hc) =
            thegn_core::host_config::parse_host_target("alice@host.example", None).unwrap();
        let request = |name: String, hc: thegn_core::host_config::HostConfig| HostAddRequest {
            name,
            hc,
            cfg_has_name: false,
            then: HostAddThen::Panel,
            now: 123,
        };
        let mut results = Vec::new();
        run_host_add(
            request(name.clone(), hc.clone()),
            Ok((
                "stored-alias".into(),
                vec![("stored-alias".into(), hc.clone())],
            )),
            |result| results.push(result),
        );
        assert!(matches!(
            results.as_slice(),
            [PendingDbResult::HostAdded { name: added, defs, then: HostAddThen::Panel }]
                if added == "stored-alias"
                    && matches!(defs.as_slice(), [(stored, config)]
                        if stored == "stored-alias" && config.ssh.host == hc.ssh.host)
        ));

        results.clear();
        run_host_add(request(name, hc), Err("write failed".into()), |result| {
            results.push(result)
        });
        assert!(matches!(
            results.as_slice(),
            [PendingDbResult::HostAddFailed { status }]
                if status == "add host: write failed"
        ));
    }

    #[test]
    fn host_add_submit_does_not_block_on_a_held_write_lock() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }

        let state = crate::testenv::IsolatedState::new();
        drop(thegn_core::db::Db::open().unwrap());
        let lock = rusqlite::Connection::open(state.state_home().join("thegn/thegn.db")).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let started = std::time::Instant::now();
        let status = crate::handlers::host::queue_host_add_from_input(
            "alice@host.example",
            &thegn_core::config::Config::default(),
            &tx,
            &waker,
        );
        assert_eq!(status, "add host: saving…");
        assert!(started.elapsed() < std::time::Duration::from_millis(500));
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));

        lock.execute_batch("ROLLBACK").unwrap();
        drop(lock);
        let (barrier_tx, barrier_rx) = std::sync::mpsc::channel();
        crate::db_task::persist_critical(move |_| {
            if barrier_tx.send(()).is_err() {
                tracing::debug!(target: "thegn::host", "host-add barrier receiver closed");
            }
        });
        barrier_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(PendingDbResult::HostAdded { name, defs, then: HostAddThen::Panel })
                if name == "host-example" && defs.iter().any(|(stored, _)| stored == "host-example")
        ));
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn dropped_host_add_job_reports_unavailable_once_and_running_job_reports_added_once() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let (name, hc) =
            thegn_core::host_config::parse_host_target("alice@host.example", None).unwrap();
        let request = HostAddRequest {
            name: name.clone(),
            hc: hc.clone(),
            cfg_has_name: false,
            then: HostAddThen::Panel,
            now: 123,
        };

        drop(host_add_job(&tx, &waker, request));
        assert!(matches!(
            rx.try_recv(),
            Ok(PendingDbResult::HostAddFailed { status })
                if status == "add host: not saved (database writer unavailable)"
        ));
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));

        let db = thegn_core::db::Db::open_memory().unwrap();
        host_add_job(
            &tx,
            &waker,
            HostAddRequest {
                name: name.clone(),
                hc,
                cfg_has_name: false,
                then: HostAddThen::Panel,
                now: 123,
            },
        )(&db);
        assert!(matches!(
            rx.try_recv(),
            Ok(PendingDbResult::HostAdded { name: added, .. }) if added == name
        ));
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn dropped_pool_target_job_reports_unavailable_once_and_running_job_reports_once() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();

        drop(pool_target_job(
            &tx,
            &waker,
            thegn_core::config::Config::default(),
            "/local/wt".into(),
            1,
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(PendingDbResult::PoolTarget { status })
                if status == "pool target: not saved (database writer unavailable)"
        ));
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));

        let db = thegn_core::db::Db::open_memory().unwrap();
        pool_target_job(
            &tx,
            &waker,
            thegn_core::config::Config::default(),
            "/local/wt".into(),
            1,
        )(&db);
        assert!(matches!(
            rx.try_recv(),
            Ok(PendingDbResult::PoolTarget { status })
                if status == "warm pool: only for provider (remote) workspaces"
        ));
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn closed_writer_drops_host_add_job_and_guard_reports_failure() {
        if !crate::platform::sound_process::test_support::UNIX {
            return;
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (waker, _fixture) = crate::platform::sound_process::test_support::test_waker();
        let (name, hc) =
            thegn_core::host_config::parse_host_target("alice@host.example", None).unwrap();

        assert!(!crate::db_task::persist_critical_to_closed_writer_for_test(
            host_add_job(
                &tx,
                &waker,
                HostAddRequest {
                    name,
                    hc,
                    cfg_has_name: false,
                    then: HostAddThen::Panel,
                    now: 123,
                },
            ),
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(PendingDbResult::HostAddFailed { status })
                if status == "add host: not saved (database writer unavailable)"
        ));
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }
}
