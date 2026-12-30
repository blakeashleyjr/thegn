//! Sprites lifetime reaper (opt-in, `[env.<n>.provider] lifetime_reap = true`),
//! on the hydration cadence beside `vercel_reaper`: destroys sprites this host
//! can prove it owns once older than `max_lifetime_secs`, never a `running`
//! one. Inert unless an env opts in (an early-return config scan: no I/O and
//! no thread at idle).
//!
//! One pass, per account (deduplicated by the ownership scope's account
//! fingerprint):
//! - one paged listing; a `Partial` or `Unknown` listing means no action at
//!   all for that account (an absent sprite cannot be judged);
//! - only ledger records under this host's scope are considered (a sprite with
//!   no record of ours is never touched);
//! - a `ready` record older than the ceiling, aged from the later of the API
//!   `created_at` and its own (adopt writes `now`, so lifetime counts from
//!   adoption), whose sprite is listed
//!   with status `cold` or `warm` is destroyed through
//!   `SpritesProvider::destroy` (which proves ownership again itself);
//! - that destroy, and the lease renewal of a `running` sprite, first read the
//!   sprite's creation marker: a sprite another controller took over is marked
//!   `disowned` and left alone. An unreadable marker also keeps the sprite, and
//!   the next try waits `MARKER_RETRY_AFTER`, since each read can wake it;
//! - a `running` one is skipped and warned about once per sprite per process;
//! - a `creating` record past `[lifecycle] stale_create_secs` whose sprite is absent, and a
//!   `ready` record over 60 s old whose sprite is absent, are removed (the
//!   same rules as `thegn env reap --provider sprites`);
//! - unless the listing holds none of the account's recorded sprites and
//!   several `ready` ones are gone: that is what a token now naming another
//!   organisation looks like, so the records are kept and a warning says so.
//!
//! A record written before the account fingerprint named the Sprites API version
//! may be another version's, so the pass never removes one for its sprite's
//! absence, and never moves one: a listed name does not say whose sprite it is.
//! Reusing or destroying the sprite settles it on the sprite's own creation
//! marker (reading it here could wake the sprite), and `thegn env adopt` on the
//! user's word.
//!
//! Never creates, resumes or execs; no subprocess (soak exec ceiling 0). The
//! `env reap` sprites lease is shared, so this never races an `--apply`.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use thegn_core::config::{Config, EnvConfig, PlacementMode};
use thegn_svc::provider::{
    InventoryReport, Provider, RemoteProvider, SandboxInfo, SpriteMarkerUnreadable,
};
use thegn_svc::sprites::ledger::{self, LEDGER_PROVIDER, OwnerScope};
use thegn_svc::vps::registry::{self, VpsRecord};

const KIND: &str = "sprites";
/// A `ready` record younger than this is never judged orphaned (a create that
/// committed after the listing was taken).
// mechanism: covers the race between the listing and a concurrent create's ledger write
const ORPHAN_GRACE_SECS: i64 = 60;
/// This many gone `ready` sprites, with no recorded sprite listed at all, read
/// as a changed account rather than as that many deletions.
// mechanism: one gone sprite is an ordinary external delete; "several" starts at two
const ACCOUNT_CHANGE_MIN_GONE: usize = 2;

/// How long a pass leaves a sprite alone after its creation marker could not be
/// read.
// mechanism: every try can wake a cold sprite, so retrying each tick would keep it billed
const MARKER_RETRY_AFTER: Duration = Duration::from_secs(6 * 60 * 60);

/// Sprites (account, name) whose marker could not be read, and when.
static MARKER_UNREADABLE: Mutex<BTreeMap<(String, String), Instant>> = Mutex::new(BTreeMap::new());

/// Whether `sprite`'s marker was unreadable less than `MARKER_RETRY_AFTER` ago.
fn marker_backoff(sprite: &(String, String), now: Instant) -> bool {
    let mut seen = MARKER_UNREADABLE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    seen.retain(|_, at| now.saturating_duration_since(*at) < MARKER_RETRY_AFTER);
    seen.contains_key(sprite)
}

/// Reaper tick interval from `[lifecycle] reaper_interval_secs` (floored).
pub(crate) fn tick_interval(cfg: &Config) -> Duration {
    cfg.lifecycle.reaper_interval()
}

/// Sandbox names bound to registered worktrees (offline: never wakes).
#[derive(Debug, Default)]
pub(crate) struct BoundSet {
    by_name: BTreeMap<String, String>,
    unresolved: Vec<String>,
}

impl BoundSet {
    pub(crate) fn unresolved(label: &str) -> Self {
        Self {
            unresolved: vec![label.into()],
            ..Default::default()
        }
    }

    /// The worktree holding `name`; when any binding is unresolved every
    /// name is held (fail closed).
    pub(crate) fn holder(&self, name: &str) -> Option<String> {
        self.by_name.get(name).cloned().or_else(|| {
            (!self.unresolved.is_empty()).then(|| {
                format!(
                    "{} (a worktree whose sandbox could not be resolved)",
                    self.unresolved[0]
                )
            })
        })
    }

    #[cfg(test)]
    pub(crate) fn with(pairs: &[(&str, &str)], unresolved: &[&str]) -> Self {
        Self {
            by_name: pairs
                .iter()
                .map(|(name, worktree)| ((*name).into(), (*worktree).into()))
                .collect(),
            unresolved: unresolved
                .iter()
                .map(|worktree| (*worktree).into())
                .collect(),
        }
    }
}

pub(crate) fn bound_sandboxes(cfg: &Config) -> anyhow::Result<BoundSet> {
    use thegn_core::store::WorkspaceStore;

    let rows = thegn_core::db::Db::open()?.worktrees()?;
    let mut bound = BoundSet::default();
    for row in rows {
        match crate::provider_git::bound_offline(cfg, &row.worktree) {
            Ok(crate::provider_git::OfflineBinding::Bound { sandbox }) => {
                bound.by_name.insert(sandbox, row.worktree);
            }
            Ok(crate::provider_git::OfflineBinding::BoundUnknown) | Err(_) => {
                bound.unresolved.push(row.worktree);
            }
            Ok(crate::provider_git::OfflineBinding::Unbound) => {}
        }
    }
    Ok(bound)
}

/// Threads started by [`tick`] (the test seam for "no thread at idle").
static PASSES_STARTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn is_sprites_provider_env(env: &EnvConfig) -> bool {
    env.placement == PlacementMode::Provider && env.provider.provider.trim() == KIND
}

#[cfg(test)]
fn opts_in(env: &EnvConfig) -> bool {
    is_sprites_provider_env(env)
        && env.provider.lifetime_reap
        && env.provider.max_lifetime_secs > 0
        && env.provider.max_lifetime_secs <= thegn_core::time_policy::MAX_DURATION_SECS
}

/// One throttled reaper and ownership-lease pass. Returns when Sprites is absent.
pub fn tick(cfg: &Config) {
    if !cfg.env.values().any(is_sprites_provider_env) {
        return;
    }
    static GATE: crate::reaper_policy::ReaperGate =
        crate::reaper_policy::ReaperGate::new("sprites_reaper");
    let Some(token) = GATE.try_begin(tick_interval(cfg)) else {
        if let Some(elapsed) =
            GATE.stalled_for(Instant::now(), crate::reaper_policy::STALL_WARN_AFTER)
        {
            let minutes = elapsed.as_secs() / 60;
            tracing::warn!(target: "thegn::provider", "sprites reaper pass has run for {minutes} min; a provider call may be hung; no new pass starts until it ends");
        }
        return;
    };
    let envs: Vec<(String, EnvConfig)> = cfg
        .env
        .iter()
        .filter(|(_, env)| is_sprites_provider_env(env))
        .map(|(name, env)| (name.clone(), env.clone()))
        .collect();
    let cfg = cfg.clone();
    let spawned = crate::reaper_policy::spawn_pass(token, "thegn-sprt-reap", move || {
        run_pass(&cfg, &envs);
    });
    if spawned {
        PASSES_STARTED.fetch_add(1, Ordering::Relaxed);
    } else {
        tracing::warn!(target: "thegn::provider", "sprites reaper thread could not start");
    }
}

/// Whether any env opts into the background lifetime reaper (pure config scan).
#[cfg(test)]
pub(crate) fn reaper_enabled(cfg: &Config) -> bool {
    cfg.env.values().any(opts_in)
}

/// The provider calls one pass makes. Production wraps a scoped
/// [`thegn_svc::provider::SpritesProvider`] on the pass's own runtime; tests
/// use a fake.
pub(crate) trait ReapApi {
    /// The ownership scope (`None` = no controller id or account).
    fn scope(&self) -> Option<OwnerScope>;
    /// The account this env's older records may still be under
    /// (`SpritesProvider::unversioned_account`).
    fn unversioned_account(&self) -> Option<String> {
        None
    }
    /// The account's sprites, every page.
    fn listing(&self) -> Listing;
    /// `SpritesProvider::destroy`: its own ownership proof (ledger, then the
    /// creation marker), then DELETE.
    fn destroy(&self, name: &str) -> Result<()>;
    /// Refreshes a listed running sprite's marker after rechecking the ledger
    /// and that the marker names no other controller.
    fn renew_marker(&self, name: &str) -> Result<()>;
}

/// An account listing with its completeness explicit.
#[derive(Clone)]
pub(crate) enum Listing {
    Complete(Vec<SandboxInfo>),
    Partial(String),
    Unknown(String),
}

struct LiveSprites<'rt> {
    provider: thegn_svc::provider::SpritesProvider,
    rt: &'rt tokio::runtime::Runtime,
}

impl ReapApi for LiveSprites<'_> {
    fn scope(&self) -> Option<OwnerScope> {
        self.provider.scope().cloned()
    }

    fn unversioned_account(&self) -> Option<String> {
        self.provider.unversioned_account().map(str::to_string)
    }

    fn listing(&self) -> Listing {
        match self.rt.block_on(self.provider.sandbox_inventory()) {
            Ok(InventoryReport::Complete(rows)) => Listing::Complete(rows),
            Ok(InventoryReport::Partial { reason, .. }) => Listing::Partial(reason),
            Err(error) => Listing::Unknown(format!("{error:#}")),
        }
    }

    fn destroy(&self, name: &str) -> Result<()> {
        self.rt.block_on(self.provider.destroy(name))
    }

    fn renew_marker(&self, name: &str) -> Result<()> {
        self.rt.block_on(self.provider.renew_owned_marker(name))
    }
}

/// One configured sprites env, as the pass sees it.
pub(crate) struct ReapEnv<'a> {
    pub name: String,
    pub api: Option<Box<dyn ReapApi + 'a>>,
    pub lifetime_reap: bool,
    pub max_lifetime_secs: u64,
}

fn run_pass(cfg: &Config, envs: &[(String, EnvConfig)]) {
    let _lease = match crate::reaper_policy::try_reaper_lease(KIND) {
        Ok(Some(lease)) => lease,
        Ok(None) => {
            tracing::debug!(target: "thegn::provider", "sprites reaper: another thegn process is reconciling sprites");
            return;
        }
        Err(reason) => {
            tracing::debug!(target: "thegn::provider", %reason, "sprites reaper: no lease; skipped");
            return;
        }
    };
    let bound = match bound_sandboxes(cfg) {
        Ok(bound) => bound,
        Err(error) => {
            tracing::debug!(
                target: "thegn::provider",
                error = %format!("{error:#}"),
                "sprites reaper: worktree registry unreadable; every past-lifetime sprite is kept"
            );
            BoundSet::unresolved("registry unreadable")
        }
    };
    let rt = match crate::agent::provider_runtime() {
        Ok(rt) => rt,
        Err(error) => {
            tracing::warn!(target: "thegn::provider", error = %format!("{error:#}"), "sprites reaper: no runtime");
            return;
        }
    };
    let reap_envs: Vec<ReapEnv<'_>> = envs
        .iter()
        .map(|(name, env)| ReapEnv {
            name: name.clone(),
            api: match crate::provider_factory::provider_for_inventory(&env.provider) {
                Ok(Provider::Sprites(provider)) => {
                    Some(Box::new(LiveSprites { provider, rt: &rt }) as Box<dyn ReapApi + '_>)
                }
                _ => None,
            },
            lifetime_reap: env.provider.lifetime_reap,
            max_lifetime_secs: env.provider.max_lifetime_secs,
        })
        .collect();
    let summary = pass(
        &reap_envs,
        &bound,
        thegn_core::util::now_ms(),
        cfg.lifecycle.stale_create_secs(),
    );
    for name in &summary.running {
        if first_running_warning(name) {
            thegn_core::msg::warn(&format!(
                "sprite {name} is past its lifetime but running; not reaped"
            ));
        }
    }
    for (name, holder) in &summary.kept {
        if first_bound_warning(name) {
            if holder.ends_with("could not be resolved)") || holder == "registry unreadable" {
                thegn_core::msg::warn(&format!(
                    "sprite {name} is past its lifetime but kept: {holder}; fix or `thegn wt rm` that worktree so the reaper can judge it"
                ));
            } else {
                thegn_core::msg::warn(&format!(
                    "sprite {name} is past its lifetime but bound to worktree {holder}; not reaped — `thegn env down --worktree {holder}` pulls its commits and destroys it"
                ));
            }
        }
    }
    for change in &summary.account_changes {
        if first_account_change_warning(&change.account) {
            tracing::warn!(target: "thegn::provider", envs = ?change.envs, sprites = ?change.gone, "sprites reaper: a complete listing holds no recorded sprite; the account may have changed; records kept");
            thegn_core::msg::warn(&change.warning());
        }
    }
    if let Some(line) = summary.info_line() {
        thegn_core::msg::info(&line);
    }
}

/// Whether this process has not yet warned that `account` looks changed.
fn first_account_change_warning(account: &str) -> bool {
    static WARNED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    let mut warned = WARNED.lock().unwrap_or_else(PoisonError::into_inner);
    warned
        .get_or_insert_with(HashSet::new)
        .insert(account.to_string())
}

/// Whether this process has not yet warned about `name` running past its
/// lifetime (and records that it now has).
fn first_running_warning(name: &str) -> bool {
    static WARNED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    let mut warned = WARNED.lock().unwrap_or_else(PoisonError::into_inner);
    warned
        .get_or_insert_with(HashSet::new)
        .insert(name.to_string())
}

fn first_bound_warning(name: &str) -> bool {
    static WARNED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    let mut warned = WARNED.lock().unwrap_or_else(PoisonError::into_inner);
    warned
        .get_or_insert_with(HashSet::new)
        .insert(name.to_string())
}

/// What one record warrants (pure).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    Keep,
    /// Over its lifetime and idle: destroy through the provider.
    Destroy,
    /// Over its lifetime but `running`: never reaped, reported once.
    SkipRunning,
    /// A `creating` record past `stale_create_secs` whose sprite is absent.
    ForgetStaleCreating,
    /// A `ready` record past the grace whose sprite is absent.
    ForgetOrphan,
}

/// Classify one in-scope ledger record against a **complete** listing (a
/// partial or unknown one is never classified: the pass skips the account).
/// `row` is the record's sprite in the listing, if listed. Mirrors
/// `cmd::env_reap::sprites::reap`'s record branch (a private module there;
/// copied rather than widened). A listed sprite is aged from the later of the
/// API `created_at` and the record's (as `env reap`), so an adopted sprite's
/// lifetime starts at adoption.
pub(crate) fn classify(
    record: &VpsRecord,
    row: Option<&SandboxInfo>,
    lifetime_secs: u64,
    now_ms: i64,
    stale_create_secs: u64,
) -> Decision {
    let stale_create_secs = i64::try_from(stale_create_secs).unwrap_or(i64::MAX);
    let now_s = now_ms.div_euclid(1000);
    let age_secs = if record.created_at > 0 {
        now_s.checked_sub(record.created_at)
    } else {
        None
    };
    match row {
        Some(row) => {
            let record_ms = if record.created_at > 0 {
                record.created_at.checked_mul(1000)
            } else {
                None
            };
            let start_ms = match (row.created_at_ms, record_ms) {
                (Some(api), Some(rec)) => Some(api.max(rec)),
                (api, rec) => api.or(rec),
            };
            let age_secs = start_ms
                .and_then(|start| now_ms.checked_sub(start))
                .map(|ms| ms.div_euclid(1000));
            // A `creating` record with a listed sprite is a create in flight
            // (or one that crashed after the POST): never judged here.
            if record.state != "ready" {
                return Decision::Keep;
            }
            let Ok(limit) = i64::try_from(lifetime_secs) else {
                return Decision::Keep;
            };
            if limit <= 0 || age_secs.is_none_or(|age| age <= limit) {
                return Decision::Keep;
            }
            match row.state.as_deref().map(str::trim) {
                Some(status) if status.eq_ignore_ascii_case("running") => Decision::SkipRunning,
                // Only a status known to be idle is reaped; anything else is not
                // proven idle.
                Some(status)
                    if status.eq_ignore_ascii_case("cold")
                        || status.eq_ignore_ascii_case("warm") =>
                {
                    Decision::Destroy
                }
                _ => Decision::Keep,
            }
        }
        None => match age_secs {
            Some(age) if record.state == "creating" && age > stale_create_secs => {
                Decision::ForgetStaleCreating
            }
            Some(age) if record.state == "ready" && age > ORPHAN_GRACE_SECS => {
                Decision::ForgetOrphan
            }
            _ => Decision::Keep,
        },
    }
}

/// One account's listing, for [`may_be_another_versions`].
pub(crate) struct AccountListing<'a> {
    pub scope: &'a OwnerScope,
    /// The account's fingerprint before it named the API version, if different.
    pub unversioned: Option<&'a str>,
    /// The sprites of a complete listing (`None` = anything less).
    pub rows: Option<&'a [SandboxInfo]>,
}

/// Whether `record`, written before accounts named the API version, may be for
/// a sprite of another configured version than the account it is under: that
/// version lists a sprite of its name, or its listing is incomplete (pure).
/// Reason to leave the record alone, never proof that it is that version's.
pub(crate) fn may_be_another_versions(record: &VpsRecord, accounts: &[AccountListing<'_>]) -> bool {
    ledger::is_unresolved(record)
        && record.state != "disowned"
        && accounts.iter().any(|account| {
            account.unversioned == Some(record.account.as_str())
                && account.scope.owner == record.owner
                && account
                    .rows
                    .is_none_or(|rows| rows.iter().any(|row| row.id == record.name))
        })
}

/// An account whose complete listing holds none of its recorded sprites.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AccountChange {
    pub account: String,
    pub envs: Vec<String>,
    /// The `ready` records kept although their sprites are not listed.
    pub gone: Vec<String>,
}

impl AccountChange {
    fn warning(&self) -> String {
        format!(
            "none of the {} recorded sprites ({}) is in the Sprites account of [env.{}]; its token may now belong to another organisation, so their records are kept. Restore the earlier token to manage them, or if they are really gone: thegn env reap --provider sprites --apply",
            self.gone.len(),
            self.gone.join(", "),
            self.envs.join("], [env."),
        )
    }
}

/// The names of the gone `ready` sprites when `recorded` against a complete
/// listing looks like a changed account (pure; `None` = it does not). Records
/// that may be another API version's (`accounts`) are not counted as gone.
fn gone_with_account(
    recorded: &[VpsRecord],
    by_name: &BTreeMap<&str, &SandboxInfo>,
    accounts: &[AccountListing<'_>],
    now_ms: i64,
    stale_create_secs: u64,
) -> Option<Vec<String>> {
    if recorded
        .iter()
        .any(|record| by_name.contains_key(record.name.as_str()))
    {
        return None;
    }
    let gone: Vec<String> = recorded
        .iter()
        .filter(|record| {
            classify(record, None, 0, now_ms, stale_create_secs) == Decision::ForgetOrphan
                && !may_be_another_versions(record, accounts)
        })
        .map(|record| record.name.clone())
        .collect();
    (gone.len() >= ACCOUNT_CHANGE_MIN_GONE).then_some(gone)
}

/// What one pass did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Summary {
    pub destroyed: Vec<String>,
    pub forgotten: Vec<String>,
    pub running: Vec<String>,
    pub kept: Vec<(String, String)>,
    pub failed: Vec<(String, String)>,
    pub account_changes: Vec<AccountChange>,
}

impl Summary {
    /// The one summary line for a pass that acted (`None` = nothing done).
    fn info_line(&self) -> Option<String> {
        if self.destroyed.is_empty() && self.forgotten.is_empty() && self.failed.is_empty() {
            return None;
        }
        let failed = if self.failed.is_empty() {
            String::new()
        } else {
            format!("; {} action(s) failed", self.failed.len())
        };
        Some(format!(
            "sprites reaper: destroyed {} over-lifetime sprite(s), removed {} stale record(s){failed}",
            self.destroyed.len(),
            self.forgotten.len()
        ))
    }
}

/// The lifetime an account is reaped at: none unless every sprites env sharing
/// the account opts in with a ceiling (a record carries no env, so the most
/// permissive policy wins), else the largest ceiling.
fn account_lifetime(envs: &[(bool, u64)]) -> u64 {
    if envs.iter().any(|&(reap, lifetime)| {
        !reap || lifetime == 0 || lifetime > thegn_core::time_policy::MAX_DURATION_SECS
    }) {
        return 0;
    }
    envs.iter().map(|&(_, l)| l).max().unwrap_or(0)
}

/// The reap pass (testable core: no config, no stdout). The ledger is the
/// process registry dir (tests isolate it with `IsolatedState`).
pub(crate) fn pass(
    envs: &[ReapEnv<'_>],
    bound: &BoundSet,
    now_ms: i64,
    stale_create_secs: u64,
) -> Summary {
    struct Account<'e> {
        envs: Vec<String>,
        policy: Vec<(bool, u64)>,
        api: &'e dyn ReapApi,
        scope: OwnerScope,
        unversioned: Option<String>,
    }
    let mut accounts: BTreeMap<String, Account<'_>> = BTreeMap::new();
    let mut unresolved_env = false;
    for env in envs {
        let Some(api) = env.api.as_deref() else {
            unresolved_env = true;
            tracing::debug!(target: "thegn::provider", env = %env.name, "sprites reaper: provider unavailable; skipped");
            continue;
        };
        let Some(scope) = api.scope() else {
            unresolved_env = true;
            tracing::debug!(target: "thegn::provider", env = %env.name, "sprites reaper: no ownership scope; skipped");
            continue;
        };
        let account = accounts
            .entry(scope.account.clone())
            .or_insert_with(|| Account {
                envs: Vec::new(),
                policy: Vec::new(),
                api,
                scope,
                unversioned: api.unversioned_account(),
            });
        account.envs.push(env.name.clone());
        account
            .policy
            .push((env.lifetime_reap, env.max_lifetime_secs));
    }

    let mut summary = Summary::default();
    if unresolved_env {
        tracing::warn!(
            target: "thegn::provider",
            "sprites reaper: an env has no buildable provider or ownership scope; lifetime destroys are disabled for this pass"
        );
    }
    // List every account first, so a create racing this pass has already
    // written its intent when the ledger is read below.
    let listed: Vec<(&Account<'_>, Option<Vec<SandboxInfo>>)> = accounts
        .values()
        .map(|account| {
            let rows = match account.api.listing() {
                Listing::Complete(rows) => Some(rows),
                Listing::Partial(reason) | Listing::Unknown(reason) => {
                    tracing::debug!(target: "thegn::provider", envs = ?account.envs, %reason, "sprites reaper: listing incomplete; no deletes");
                    None
                }
            };
            (account, rows)
        })
        .collect();
    let views: Vec<AccountListing<'_>> = listed
        .iter()
        .map(|(account, rows)| AccountListing {
            scope: &account.scope,
            unversioned: account.unversioned.as_deref(),
            rows: rows.as_deref(),
        })
        .collect();
    for (account, rows) in &listed {
        let lifetime = if unresolved_env {
            0
        } else {
            account_lifetime(&account.policy)
        };
        let Some(rows) = rows else {
            continue;
        };
        let owned = match ledger::owned(&account.scope) {
            Ok(owned) => owned,
            Err(error) => {
                tracing::debug!(target: "thegn::provider", error = %format!("{error:#}"), "sprites reaper: ledger unreadable; no deletes");
                continue;
            }
        };
        let by_name: BTreeMap<&str, &SandboxInfo> =
            rows.iter().map(|row| (row.id.as_str(), row)).collect();
        let gone = gone_with_account(&owned.recorded, &by_name, &views, now_ms, stale_create_secs);
        let account_changed = gone.is_some();
        if let Some(gone) = gone {
            summary.account_changes.push(AccountChange {
                account: account.scope.account.clone(),
                envs: account.envs.clone(),
                gone,
            });
        }
        for record in &owned.recorded {
            let row = by_name.get(record.name.as_str()).copied();
            if record.state == "ready"
                && row.is_some_and(|row| {
                    row.state
                        .as_deref()
                        .is_some_and(|state| state.trim().eq_ignore_ascii_case("running"))
                })
                && let Err(error) = account.api.renew_marker(&record.name)
            {
                tracing::debug!(target: "thegn::provider", sprite = %record.name, %error, "sprites ownership lease renewal failed");
            }
            match classify(record, row, lifetime, now_ms, stale_create_secs) {
                Decision::Keep => {}
                Decision::SkipRunning => summary.running.push(record.name.clone()),
                // Two versions have a sprite of this name; the record is for one.
                Decision::Destroy if may_be_another_versions(record, &views) => {}
                Decision::Destroy => {
                    if let Some(holder) = bound.holder(&record.name) {
                        tracing::debug!(
                            target: "thegn::provider",
                            sprite = %record.name,
                            worktree = %holder,
                            "sprites reaper: kept a past-lifetime sprite bound to a worktree; a reaper never wakes a sandbox to look for unpulled work"
                        );
                        summary.kept.push((record.name.clone(), holder));
                    } else {
                        let sprite = (account.scope.account.clone(), record.name.clone());
                        if marker_backoff(&sprite, Instant::now()) {
                            continue;
                        }
                        match account.api.destroy(&record.name) {
                            Ok(()) => summary.destroyed.push(record.name.clone()),
                            Err(error) => {
                                if error.downcast_ref::<SpriteMarkerUnreadable>().is_some() {
                                    MARKER_UNREADABLE
                                        .lock()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .insert(sprite, Instant::now());
                                }
                                tracing::warn!(target: "thegn::provider", sprite = %record.name, error = %format!("{error:#}"), "sprites reaper: not destroyed");
                                summary
                                    .failed
                                    .push((record.name.clone(), format!("{error:#}")));
                            }
                        }
                    }
                }
                // Absence proves nothing when the account may have changed, or when
                // the record may be for an API version that is not configured.
                Decision::ForgetStaleCreating | Decision::ForgetOrphan
                    if account_changed || ledger::is_unresolved(record) => {}
                decision @ (Decision::ForgetStaleCreating | Decision::ForgetOrphan) => {
                    match remove_record(&record.name, &account.scope, decision) {
                        Ok(true) => summary.forgotten.push(record.name.clone()),
                        Ok(false) => {}
                        Err(error) => summary.failed.push((record.name.clone(), error)),
                    }
                }
            }
        }
    }
    summary
}

/// Remove a record the pass judged stale, after re-reading it: it must still
/// be a sprites record of this scope in the same state (as `env reap`).
fn remove_record(
    name: &str,
    scope: &OwnerScope,
    decision: Decision,
) -> std::result::Result<bool, String> {
    let creating = decision == Decision::ForgetStaleCreating;
    match registry::read_checked(name) {
        Ok(Some(record))
            if record.provider == LEDGER_PROVIDER
                && record.owner == scope.owner
                && record.account == scope.account
                && (record.state == "creating") == creating =>
        {
            // Re-checks owner and state under the ledger lock, so a record that
            // changed since the read above is left alone.
            ledger::forget_reaped(scope, &record, creating)
                .map_err(|error| format!("{error:#}"))?;
            Ok(true)
        }
        Ok(Some(_)) => Err("the record changed; left alone".into()),
        Ok(None) => Ok(false),
        Err(error) => Err(format!("ledger unreadable ({error:#}); left alone")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const NOW_MS: i64 = 1_800_000_000_000;
    const NOW_S: i64 = NOW_MS / 1000;
    const STALE: u64 = 3600;

    /// `super::pass` with the test stale-create threshold.
    fn pass(envs: &[ReapEnv<'_>], bound: &BoundSet, now_ms: i64) -> Summary {
        super::pass(envs, bound, now_ms, STALE)
    }

    fn rec(name: &str, state: &str, created_at: i64) -> VpsRecord {
        VpsRecord {
            name: name.into(),
            provider: LEDGER_PROVIDER.into(),
            state: state.into(),
            instance_id: String::new(),
            ip: String::new(),
            created_at,
            // As the ledger stamps every record it writes now.
            intent_id: Some("sprites-account".into()),
            owner: "ctl-a".into(),
            account: "acct1-a".into(),
            worktree: String::new(),
        }
    }

    /// Write a record as a build from before accounts named the API version did.
    fn write_older(name: &str, state: &str, created_at: i64) {
        let mut record = rec(name, state, created_at);
        assert!(!ledger::is_unresolved(&record), "rec() is a current record");
        record.intent_id = None;
        registry::write(&record).unwrap();
    }

    fn row(name: &str, status: Option<&str>) -> SandboxInfo {
        SandboxInfo {
            id: name.into(),
            name: Some(name.into()),
            state: status.map(String::from),
            ..Default::default()
        }
    }

    #[test]
    fn stale_creating_flips_at_the_configured_threshold() {
        let at = |age: i64| classify(&rec("a", "creating", NOW_S - age), None, 0, NOW_MS, 900);
        assert_eq!(at(899), Decision::Keep);
        assert_eq!(at(901), Decision::ForgetStaleCreating);
    }

    #[test]
    fn classify_table() {
        let old = NOW_S - 7200;
        let young = NOW_S - 30;
        let cases: Vec<(&str, VpsRecord, Option<SandboxInfo>, u64, Decision)> = vec![
            (
                "idle over lifetime",
                rec("a", "ready", old),
                Some(row("a", Some("warm"))),
                3600,
                Decision::Destroy,
            ),
            (
                "cold over lifetime",
                rec("a", "ready", old),
                Some(row("a", Some("cold"))),
                3600,
                Decision::Destroy,
            ),
            (
                "running skipped",
                rec("a", "ready", old),
                Some(row("a", Some(" Running "))),
                3600,
                Decision::SkipRunning,
            ),
            (
                "under lifetime kept",
                rec("a", "ready", NOW_S - 600),
                Some(row("a", Some("warm"))),
                3600,
                Decision::Keep,
            ),
            (
                "no ceiling kept",
                rec("a", "ready", old),
                Some(row("a", Some("warm"))),
                0,
                Decision::Keep,
            ),
            (
                "unknown status kept",
                rec("a", "ready", old),
                Some(row("a", None)),
                3600,
                Decision::Keep,
            ),
            (
                "unrecognised status kept",
                rec("a", "ready", old),
                Some(row("a", Some("starting"))),
                3600,
                Decision::Keep,
            ),
            (
                "old sprite adopted recently kept",
                rec("a", "ready", NOW_S - 600),
                Some(SandboxInfo {
                    created_at_ms: Some(NOW_MS - 50 * 3_600_000),
                    ..row("a", Some("warm"))
                }),
                3600,
                Decision::Keep,
            ),
            (
                "api and record both old destroyed",
                rec("a", "ready", old),
                Some(SandboxInfo {
                    created_at_ms: Some(NOW_MS - 50 * 3_600_000),
                    ..row("a", Some("warm"))
                }),
                3600,
                Decision::Destroy,
            ),
            (
                "unknown record age kept",
                rec("a", "ready", 0),
                Some(row("a", Some("warm"))),
                60,
                Decision::Keep,
            ),
            (
                "listed creating kept",
                rec("a", "creating", old),
                Some(row("a", Some("warm"))),
                60,
                Decision::Keep,
            ),
            (
                "stale creating forgotten",
                rec("a", "creating", old),
                None,
                3600,
                Decision::ForgetStaleCreating,
            ),
            (
                "fresh creating kept",
                rec("a", "creating", NOW_S - 600),
                None,
                3600,
                Decision::Keep,
            ),
            (
                "orphan ready forgotten",
                rec("a", "ready", NOW_S - 120),
                None,
                3600,
                Decision::ForgetOrphan,
            ),
            (
                "orphan inside grace kept",
                rec("a", "ready", young),
                None,
                3600,
                Decision::Keep,
            ),
        ];
        for (label, record, row, lifetime, want) in cases {
            assert_eq!(
                classify(&record, row.as_ref(), lifetime, NOW_MS, STALE),
                want,
                "{label}"
            );
        }
    }

    fn env_with(placement: PlacementMode, provider: &str, reap: bool, lifetime: u64) -> EnvConfig {
        let mut env = EnvConfig {
            placement,
            ..Default::default()
        };
        env.provider.provider = provider.into();
        env.provider.lifetime_reap = reap;
        env.provider.max_lifetime_secs = lifetime;
        env
    }

    fn cfg_with(env: EnvConfig) -> Config {
        let mut cfg = Config::default();
        cfg.env.insert("sx".into(), env);
        cfg
    }

    #[test]
    fn reaper_enabled_table() {
        use PlacementMode as P;
        let cases = [
            (P::Provider, "sprites", true, 60, true),
            (P::Provider, " sprites ", true, 3600, true),
            (P::Provider, "sprites", false, 60, false),
            (P::Provider, "sprites", true, 0, false),
            (P::Local, "sprites", true, 60, false),
            (P::Provider, "vercel", true, 60, false),
            (P::Provider, "fly", true, 60, false),
        ];
        for (placement, provider, reap, lifetime, want) in cases {
            let cfg = cfg_with(env_with(placement, provider, reap, lifetime));
            assert_eq!(
                reaper_enabled(&cfg),
                want,
                "{placement:?} {provider} reap={reap} lifetime={lifetime}"
            );
        }
        assert!(!reaper_enabled(&Config::default()));
    }

    #[test]
    fn tick_without_a_sprites_env_starts_no_thread() {
        let before = PASSES_STARTED.load(Ordering::Relaxed);
        tick(&Config::default());
        assert_eq!(PASSES_STARTED.load(Ordering::Relaxed), before);
    }

    #[test]
    fn first_running_warning_is_once_per_sprite() {
        assert!(first_running_warning("sx-test-warn-once"));
        assert!(!first_running_warning("sx-test-warn-once"));
        assert!(first_running_warning("sx-test-warn-other"));
    }

    #[test]
    fn pass_renews_running_owned_sprite_without_lifetime_reaping() {
        let _state = crate::testenv::IsolatedState::new();
        write("sx-live-renew", "ready", NOW_S, "ctl-a");
        let fake = fake(Listing::Complete(vec![row(
            "sx-live-renew",
            Some("running"),
        )]));

        let summary = pass(
            &[reap_env("sx-renew", &fake, false, 0)],
            &BoundSet::default(),
            NOW_MS,
        );

        assert_eq!(fake.renewals.lock().unwrap().as_slice(), &["sx-live-renew"]);
        assert!(summary.destroyed.is_empty());
    }

    struct Fake {
        scope: Option<OwnerScope>,
        listing: Mutex<Option<Listing>>,
        destroys: Mutex<Vec<String>>,
        renewals: Mutex<Vec<String>>,
        lists: std::sync::atomic::AtomicUsize,
    }

    impl ReapApi for Arc<Fake> {
        fn scope(&self) -> Option<OwnerScope> {
            self.scope.clone()
        }
        fn listing(&self) -> Listing {
            self.lists.fetch_add(1, Ordering::Relaxed);
            self.listing
                .lock()
                .unwrap()
                .clone()
                .expect("listed once per account per pass")
        }
        fn destroy(&self, name: &str) -> Result<()> {
            self.destroys.lock().unwrap().push(name.to_string());
            if name.starts_with("sx-unreadable") {
                return Err(SpriteMarkerUnreadable {
                    sprite: name.into(),
                    reason: "test".into(),
                }
                .into());
            }
            if let Some(Listing::Complete(rows)) = self.listing.lock().unwrap().as_mut() {
                rows.retain(|row| row.id != name);
            }
            if let Some(scope) = &self.scope {
                ledger::forget(scope, name)?;
            }
            Ok(())
        }
        fn renew_marker(&self, name: &str) -> Result<()> {
            self.renewals.lock().unwrap().push(name.to_string());
            Ok(())
        }
    }

    fn scope() -> OwnerScope {
        OwnerScope {
            owner: "ctl-a".into(),
            account: "acct1-a".into(),
        }
    }

    fn fake(listing: Listing) -> Arc<Fake> {
        Arc::new(Fake {
            scope: Some(scope()),
            listing: Mutex::new(Some(listing)),
            destroys: Mutex::new(Vec::new()),
            renewals: Mutex::new(Vec::new()),
            lists: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn reap_env(name: &str, fake: &Arc<Fake>, reap: bool, lifetime: u64) -> ReapEnv<'static> {
        ReapEnv {
            name: name.into(),
            api: Some(Box::new(fake.clone()) as Box<dyn ReapApi>),
            lifetime_reap: reap,
            max_lifetime_secs: lifetime,
        }
    }

    fn write(name: &str, state: &str, created_at: i64, owner: &str) {
        let mut record = rec(name, state, created_at);
        record.owner = owner.into();
        registry::write(&record).unwrap();
    }

    /// An idle over-lifetime sprite, a running one, a young one, a foreign
    /// one (another controller's record), an unrecorded one, a gone record and
    /// a stale `creating` record.
    fn seed() -> Arc<Fake> {
        write("sx-old", "ready", NOW_S - 7200, "ctl-a");
        write("sx-busy", "ready", NOW_S - 7200, "ctl-a");
        write("sx-young", "ready", NOW_S - 60, "ctl-a");
        write("sx-foreign", "ready", NOW_S - 7200, "ctl-b");
        write("sx-gone", "ready", NOW_S - 600, "ctl-a");
        write("sx-stale", "creating", NOW_S - 7200, "ctl-a");
        fake(Listing::Complete(vec![
            row("sx-old", Some("warm")),
            row("sx-busy", Some("running")),
            row("sx-young", Some("warm")),
            row("sx-foreign", Some("cold")),
            row("owner-personal", Some("cold")),
        ]))
    }

    #[test]
    fn pass_destroys_exactly_the_over_lifetime_idle_sprite() {
        let _state = crate::testenv::IsolatedState::new();
        let fake = seed();
        let summary = pass(
            &[reap_env("sx", &fake, true, 3600)],
            &BoundSet::default(),
            NOW_MS,
        );
        assert_eq!(*fake.destroys.lock().unwrap(), vec!["sx-old".to_string()]);
        assert_eq!(summary.destroyed, vec!["sx-old".to_string()]);
        assert_eq!(summary.running, vec!["sx-busy".to_string()]);
        let mut forgotten = summary.forgotten.clone();
        forgotten.sort();
        assert_eq!(
            forgotten,
            vec!["sx-gone".to_string(), "sx-stale".to_string()]
        );
        assert!(summary.failed.is_empty());
        assert!(registry::read_checked("sx-gone").unwrap().is_none());
        assert!(registry::read_checked("sx-stale").unwrap().is_none());
        assert!(registry::read_checked("sx-foreign").unwrap().is_some());
        assert!(registry::read_checked("sx-young").unwrap().is_some());
        assert!(summary.info_line().is_some());
    }

    #[test]
    fn unreadable_marker_is_not_retried_every_pass() {
        let _state = crate::testenv::IsolatedState::new();
        let name = "sx-unreadable-backoff";
        write(name, "ready", NOW_S - 7200, "ctl-a");
        let fake = fake(Listing::Complete(vec![row(name, Some("cold"))]));
        let envs = [reap_env("sx", &fake, true, 3600)];
        let first = pass(&envs, &BoundSet::default(), NOW_MS);
        assert_eq!(first.failed.len(), 1);
        let second = pass(&envs, &BoundSet::default(), NOW_MS);
        assert_eq!(second, Summary::default());
        assert_eq!(fake.destroys.lock().unwrap().len(), 1, "one wake");
        assert!(registry::read_checked(name).unwrap().is_some());

        let sprite = (scope().account, name.to_string());
        assert!(marker_backoff(&sprite, Instant::now()));
        assert!(!marker_backoff(
            &sprite,
            Instant::now() + MARKER_RETRY_AFTER
        ));
    }

    #[test]
    fn unavailable_sibling_env_disables_lifetime_destroys_for_the_pass() {
        let _state = crate::testenv::IsolatedState::new();
        write("sx-old", "ready", NOW_S - 7200, "ctl-a");
        let fake = fake(Listing::Complete(vec![row("sx-old", Some("warm"))]));
        let unresolved = ReapEnv {
            name: "sx-unresolved".into(),
            api: None,
            lifetime_reap: false,
            max_lifetime_secs: 0,
        };

        let summary = pass(
            &[reap_env("sx-opted-in", &fake, true, 3600), unresolved],
            &BoundSet::default(),
            NOW_MS,
        );

        assert!(fake.destroys.lock().unwrap().is_empty());
        assert!(summary.destroyed.is_empty());
        assert!(registry::read_checked("sx-old").unwrap().is_some());
    }

    #[test]
    fn unscoped_sibling_env_disables_lifetime_destroys_for_the_pass() {
        let _state = crate::testenv::IsolatedState::new();
        write("sx-old", "ready", NOW_S - 7200, "ctl-a");
        let fake = fake(Listing::Complete(vec![row("sx-old", Some("warm"))]));
        let unscoped = ReapEnv {
            name: "sx-unscoped".into(),
            api: Some(Box::new(Arc::new(Fake {
                scope: None,
                listing: Mutex::new(Some(Listing::Complete(Vec::new()))),
                destroys: Mutex::new(Vec::new()),
                renewals: Mutex::new(Vec::new()),
                lists: std::sync::atomic::AtomicUsize::new(0),
            })) as Box<dyn ReapApi>),
            lifetime_reap: false,
            max_lifetime_secs: 0,
        };

        let summary = pass(
            &[reap_env("sx-opted-in", &fake, true, 3600), unscoped],
            &BoundSet::default(),
            NOW_MS,
        );

        assert!(fake.destroys.lock().unwrap().is_empty());
        assert!(summary.destroyed.is_empty());
        assert!(registry::read_checked("sx-old").unwrap().is_some());
    }

    #[test]
    fn reaper_inventory_cases_are_table_driven() {
        // Background-pass activity evidence is offline worktree binding plus
        // inventory status; the Tasks API keep-awake heartbeat is not polled.
        #[derive(Clone, Copy)]
        struct Case {
            name: &'static str,
            recorded: bool,
            status: &'static str,
            listed: bool,
            expected_destroyed: bool,
            expected_record_after: bool,
            expected_forgotten: bool,
        }
        let cases = [
            Case {
                name: "sx-idle",
                recorded: true,
                status: "cold",
                listed: true,
                expected_destroyed: true,
                expected_record_after: false,
                expected_forgotten: false,
            },
            Case {
                name: "sx-unledgered",
                recorded: false,
                status: "cold",
                listed: true,
                expected_destroyed: false,
                expected_record_after: false,
                expected_forgotten: false,
            },
            Case {
                name: "sx-bound",
                recorded: true,
                status: "warm",
                listed: true,
                expected_destroyed: false,
                expected_record_after: true,
                expected_forgotten: false,
            },
            Case {
                name: "sx-running",
                recorded: true,
                status: "running",
                listed: true,
                expected_destroyed: false,
                expected_record_after: true,
                expected_forgotten: false,
            },
            Case {
                name: "sx-gone",
                recorded: true,
                status: "cold",
                listed: false,
                expected_destroyed: false,
                expected_record_after: false,
                expected_forgotten: true,
            },
        ];
        let _state = crate::testenv::IsolatedState::new();
        let mut rows = Vec::new();
        for case in cases {
            if case.recorded {
                write(case.name, "ready", NOW_S - 7200, "ctl-a");
            }
            if case.listed {
                let mut inventory_row = row(case.name, Some(case.status));
                // The reaper keeps a sprite at exactly the lifetime boundary;
                // make this fixture one second older so it is a destroy case.
                inventory_row.created_at_ms = Some(NOW_MS - 3_601_000);
                rows.push(inventory_row);
            }
        }
        let fake = fake(Listing::Complete(rows));
        let bound = BoundSet::with(&[("sx-bound", "/wt/bound")], &[]);
        let summary = pass(&[reap_env("sx", &fake, true, 3600)], &bound, NOW_MS);
        let expected_destroyed: Vec<String> = cases
            .iter()
            .filter(|case| case.expected_destroyed)
            .map(|case| case.name.to_string())
            .collect();
        assert_eq!(*fake.destroys.lock().unwrap(), expected_destroyed);
        assert_eq!(summary.destroyed, expected_destroyed);
        assert_eq!(summary.kept, vec![("sx-bound".into(), "/wt/bound".into())]);
        assert_eq!(summary.running, vec!["sx-running"]);
        let expected_forgotten: Vec<String> = cases
            .iter()
            .filter(|case| case.expected_forgotten)
            .map(|case| case.name.to_string())
            .collect();
        assert_eq!(summary.forgotten, expected_forgotten);
        for case in cases {
            let inventory = fake.listing.lock().unwrap().clone().unwrap();
            let remains_in_inventory = match inventory {
                Listing::Complete(rows) => rows.iter().any(|row| row.id == case.name),
                Listing::Partial(_) | Listing::Unknown(_) => unreachable!(),
            };
            assert_eq!(
                remains_in_inventory,
                case.listed && !case.expected_destroyed,
                "{}",
                case.name
            );
            assert_eq!(
                registry::read_checked(case.name).unwrap().is_some(),
                case.expected_record_after,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn reaper_drops_stale_ledger_row() {
        let _state = crate::testenv::IsolatedState::new();
        write("sx-gone", "ready", NOW_S - 600, "ctl-a");
        let fake = fake(Listing::Complete(Vec::new()));

        let summary = pass(
            &[reap_env("sx", &fake, true, 3600)],
            &BoundSet::default(),
            NOW_MS,
        );

        assert!(fake.destroys.lock().unwrap().is_empty());
        assert_eq!(summary.forgotten, vec!["sx-gone"]);
        assert!(registry::read_checked("sx-gone").unwrap().is_none());
    }

    /// THE-4682: a token that now names another organisation lists none of the
    /// recorded sprites; that must not drop the only proof they are ours.
    #[test]
    fn pass_keeps_every_record_when_a_complete_listing_has_none_of_them() {
        for rows in [Vec::new(), vec![row("someone-elses", Some("warm"))]] {
            let _state = crate::testenv::IsolatedState::new();
            let names = ["sx-a", "sx-b", "sx-c"];
            for name in names {
                write(name, "ready", NOW_S - 7200, "ctl-a");
            }
            write("sx-stale", "creating", NOW_S - 7200, "ctl-a");
            let fake = fake(Listing::Complete(rows));
            // Not opted in: record removal never needed the opt-in.
            let summary = pass(
                &[reap_env("sx", &fake, false, 0)],
                &BoundSet::default(),
                NOW_MS,
            );
            assert!(summary.forgotten.is_empty());
            assert!(summary.failed.is_empty());
            for name in names.into_iter().chain(["sx-stale"]) {
                assert!(registry::read_checked(name).unwrap().is_some(), "{name}");
            }
            let [change] = summary.account_changes.as_slice() else {
                panic!("one warning: {summary:?}");
            };
            assert_eq!(change.gone, names);
            let warning = change.warning();
            assert!(warning.contains("another organisation"), "{warning}");
            assert!(warning.contains("[env.sx]"), "{warning}");
            assert!(warning.contains("sx-a, sx-b, sx-c"), "{warning}");
        }
    }

    /// One recorded sprite in the listing proves the account is the same one.
    #[test]
    fn pass_forgets_several_gone_records_when_another_is_listed() {
        let _state = crate::testenv::IsolatedState::new();
        for name in ["sx-a", "sx-b", "sx-live"] {
            write(name, "ready", NOW_S - 7200, "ctl-a");
        }
        let fake = fake(Listing::Complete(vec![row("sx-live", Some("warm"))]));
        let summary = pass(
            &[reap_env("sx", &fake, false, 0)],
            &BoundSet::default(),
            NOW_MS,
        );
        assert_eq!(summary.forgotten, vec!["sx-a", "sx-b"]);
        assert!(summary.account_changes.is_empty());
    }

    /// An API version 2 env of the same token reference as `fake()`'s account.
    struct Versioned(Arc<Fake>);

    impl ReapApi for Versioned {
        fn scope(&self) -> Option<OwnerScope> {
            Some(OwnerScope {
                account: "acct1-a-v2".into(),
                ..scope()
            })
        }
        fn unversioned_account(&self) -> Option<String> {
            Some("acct1-a".into())
        }
        fn listing(&self) -> Listing {
            self.0.listing()
        }
        fn destroy(&self, name: &str) -> Result<()> {
            self.0.destroy(name)
        }
        fn renew_marker(&self, name: &str) -> Result<()> {
            self.0.renew_marker(name)
        }
    }

    fn versioned_env(name: &str, fake: &Arc<Fake>) -> ReapEnv<'static> {
        ReapEnv {
            name: name.into(),
            api: Some(Box::new(Versioned(fake.clone())) as Box<dyn ReapApi>),
            lifetime_reap: false,
            max_lifetime_secs: 0,
        }
    }

    fn account_of(name: &str) -> Option<String> {
        registry::read_checked(name)
            .unwrap()
            .map(|record| record.account)
    }

    /// A sprite of the recorded name in version 2 does not say whose it is: the
    /// record stays, is not judged absent, and authorises no destroy.
    #[test]
    fn older_records_never_move_on_a_listed_name() {
        let _state = crate::testenv::IsolatedState::new();
        for name in ["sx-one", "sx-two", "sx-both", "sx-gone"] {
            write_older(name, "ready", NOW_S - 7200);
        }
        write("sx-current", "ready", NOW_S - 7200, "ctl-a");
        let one = fake(Listing::Complete(vec![
            row("sx-one", Some("warm")),
            row("sx-both", Some("warm")),
        ]));
        let two = fake(Listing::Complete(vec![
            row("sx-two", Some("warm")),
            row("sx-both", Some("warm")),
        ]));
        let envs = [
            reap_env("one", &one, true, 3600),
            ReapEnv {
                lifetime_reap: true,
                max_lifetime_secs: 3600,
                ..versioned_env("two", &two)
            },
        ];
        let summary = pass(&envs, &BoundSet::default(), NOW_MS);
        assert_eq!(one.lists.load(Ordering::Relaxed), 1);
        assert_eq!(two.lists.load(Ordering::Relaxed), 1, "each is listed");
        assert_eq!(summary.forgotten, vec!["sx-current"], "not an older one");
        assert_eq!(summary.destroyed, vec!["sx-one"], "only version 1 has it");
        assert!(two.destroys.lock().unwrap().is_empty());
        for name in ["sx-two", "sx-both", "sx-gone"] {
            assert_eq!(account_of(name).as_deref(), Some("acct1-a"), "{name}");
        }
    }

    /// Only version 1 is configured, and it still lists one of its own current
    /// records; the older records of the version 2 env that was removed stay.
    #[test]
    fn a_live_current_record_does_not_let_the_pass_forget_older_ones() {
        let _state = crate::testenv::IsolatedState::new();
        write("sx-live", "ready", NOW_S - 7200, "ctl-a");
        write("sx-gone", "ready", NOW_S - 7200, "ctl-a");
        for name in ["sx-a", "sx-b", "sx-c"] {
            write_older(name, "ready", NOW_S - 7200);
        }
        write_older("sx-stale", "creating", NOW_S - 7200);
        let one = fake(Listing::Complete(vec![row("sx-live", Some("warm"))]));
        let summary = pass(
            &[reap_env("one", &one, false, 0)],
            &BoundSet::default(),
            NOW_MS,
        );
        assert_eq!(summary.forgotten, vec!["sx-gone"]);
        for name in ["sx-live", "sx-a", "sx-b", "sx-c", "sx-stale"] {
            assert_eq!(account_of(name).as_deref(), Some("acct1-a"), "{name}");
        }
    }

    #[test]
    fn older_records_survive_while_an_api_versions_listing_is_incomplete() {
        let _state = crate::testenv::IsolatedState::new();
        for name in ["sx-one", "sx-two"] {
            write_older(name, "ready", NOW_S - 7200);
        }
        let one = fake(Listing::Complete(vec![row("sx-one", Some("warm"))]));
        let two = fake(Listing::Unknown("503".into()));
        let envs = [reap_env("one", &one, false, 0), versioned_env("two", &two)];
        let summary = pass(&envs, &BoundSet::default(), NOW_MS);
        assert_eq!(summary, Summary::default());
        assert_eq!(account_of("sx-two").as_deref(), Some("acct1-a"));
    }

    /// Switching an env to version 2 leaves the older records alone, listed there
    /// by name or not.
    #[test]
    fn older_records_survive_without_a_version_1_env() {
        let _state = crate::testenv::IsolatedState::new();
        write_older("sx-one", "ready", NOW_S - 7200);
        write_older("sx-two", "ready", NOW_S - 7200);
        let two = fake(Listing::Complete(vec![row("sx-two", Some("warm"))]));
        let summary = pass(&[versioned_env("two", &two)], &BoundSet::default(), NOW_MS);
        assert_eq!(summary, Summary::default());
        assert_eq!(account_of("sx-one").as_deref(), Some("acct1-a"));
        assert_eq!(account_of("sx-two").as_deref(), Some("acct1-a"));
    }

    #[test]
    fn reaper_is_idempotent() {
        let _state = crate::testenv::IsolatedState::new();
        write("sx-gone", "ready", NOW_S - 600, "ctl-a");
        write("sx-old", "ready", NOW_S - 7200, "ctl-a");
        let fake = fake(Listing::Complete(vec![row("sx-old", Some("cold"))]));
        let envs = [reap_env("sx", &fake, true, 3600)];

        let first = pass(&envs, &BoundSet::default(), NOW_MS);
        assert!(matches!(
            fake.listing.lock().unwrap().as_ref().unwrap(),
            Listing::Complete(rows) if rows.is_empty()
        ));
        assert!(registry::read_checked("sx-old").unwrap().is_none());
        let second = pass(&envs, &BoundSet::default(), NOW_MS);

        assert_eq!(first.destroyed, vec!["sx-old"]);
        assert_eq!(first.forgotten, vec!["sx-gone"]);
        assert_eq!(second, Summary::default());
        assert_eq!(*fake.destroys.lock().unwrap(), vec!["sx-old"]);
        assert!(matches!(
            fake.listing.lock().unwrap().as_ref().unwrap(),
            Listing::Complete(rows) if rows.is_empty()
        ));
        assert!(registry::read_checked("sx-old").unwrap().is_none());
        assert_eq!(fake.lists.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn pass_partial_or_unknown_listing_deletes_nothing() {
        for listing in [
            Listing::Partial("page cap".into()),
            Listing::Unknown("503".into()),
        ] {
            let _state = crate::testenv::IsolatedState::new();
            write("sx-old", "ready", NOW_S - 7200, "ctl-a");
            write("sx-gone", "ready", NOW_S - 600, "ctl-a");
            let fake = fake(listing);
            let summary = pass(
                &[reap_env("sx", &fake, true, 60)],
                &BoundSet::default(),
                NOW_MS,
            );
            assert!(fake.destroys.lock().unwrap().is_empty());
            assert_eq!(summary, Summary::default());
            assert!(summary.info_line().is_none());
            assert!(registry::read_checked("sx-gone").unwrap().is_some());
        }
    }

    #[test]
    fn pass_lists_once_per_account_and_respects_a_non_opted_in_sibling() {
        let _state = crate::testenv::IsolatedState::new();
        write("sx-old", "ready", NOW_S - 7200, "ctl-a");
        let fake = fake(Listing::Complete(vec![row("sx-old", Some("warm"))]));
        // Two envs on one account; one does not opt in, so no lifetime applies.
        let summary = pass(
            &[
                reap_env("a", &fake, true, 60),
                reap_env("b", &fake, false, 0),
            ],
            &BoundSet::default(),
            NOW_MS,
        );
        assert_eq!(fake.lists.load(Ordering::Relaxed), 1);
        assert!(fake.destroys.lock().unwrap().is_empty());
        assert!(summary.destroyed.is_empty());
    }

    #[test]
    fn pass_without_scope_skips_api_but_scoped_non_reaping_env_lists_for_renewal() {
        let _state = crate::testenv::IsolatedState::new();
        let unscoped = Arc::new(Fake {
            scope: None,
            listing: Mutex::new(None),
            destroys: Mutex::new(Vec::new()),
            renewals: Mutex::new(Vec::new()),
            lists: std::sync::atomic::AtomicUsize::new(0),
        });
        let off = fake(Listing::Complete(Vec::new()));
        let summary = pass(
            &[
                reap_env("a", &unscoped, true, 60),
                reap_env("b", &off, false, 60),
            ],
            &BoundSet::default(),
            NOW_MS,
        );
        assert_eq!(unscoped.lists.load(Ordering::Relaxed), 0);
        assert_eq!(off.lists.load(Ordering::Relaxed), 1);
        assert_eq!(summary, Summary::default());
    }

    /// THE-3476: a sibling env that does not opt in and whose provider (or
    /// scope) cannot be resolved may share the account, so the opted-in env's
    /// lifetime must not destroy anything; stale records are still dropped.
    #[test]
    fn pass_unresolved_non_opted_in_sibling_blocks_lifetime_destroys() {
        for b_api in ["no provider", "no scope"] {
            let _state = crate::testenv::IsolatedState::new();
            write("sx-old", "ready", NOW_S - 7200, "ctl-a");
            write("sx-gone", "ready", NOW_S - 600, "ctl-a");
            let fake = fake(Listing::Complete(vec![row("sx-old", Some("warm"))]));
            let unscoped = Arc::new(Fake {
                scope: None,
                listing: Mutex::new(None),
                destroys: Mutex::new(Vec::new()),
                renewals: Mutex::new(Vec::new()),
                lists: std::sync::atomic::AtomicUsize::new(0),
            });
            let b = if b_api == "no provider" {
                ReapEnv {
                    name: "b".into(),
                    api: None,
                    lifetime_reap: false,
                    max_lifetime_secs: 0,
                }
            } else {
                reap_env("b", &unscoped, false, 0)
            };
            let summary = pass(
                &[reap_env("a", &fake, true, 3600), b],
                &BoundSet::default(),
                NOW_MS,
            );
            assert!(fake.destroys.lock().unwrap().is_empty(), "{b_api}");
            assert!(summary.destroyed.is_empty(), "{b_api}");
            assert_eq!(summary.forgotten, vec!["sx-gone".to_string()], "{b_api}");
            assert!(registry::read_checked("sx-old").unwrap().is_some());
        }
    }

    #[test]
    fn pass_keeps_a_bound_over_lifetime_sprite() {
        let _state = crate::testenv::IsolatedState::new();
        let fake = seed();
        let bound = BoundSet::with(&[("sx-old", "/wt/sx")], &[]);
        let summary = pass(&[reap_env("sx", &fake, true, 3600)], &bound, NOW_MS);
        assert!(fake.destroys.lock().unwrap().is_empty());
        assert_eq!(summary.kept, vec![("sx-old".into(), "/wt/sx".into())]);
        assert!(summary.destroyed.is_empty());
    }

    #[test]
    fn pass_keeps_all_when_a_binding_is_unresolved() {
        let _state = crate::testenv::IsolatedState::new();
        let fake = seed();
        let bound = BoundSet::with(&[], &["/wt/unresolved"]);
        let summary = pass(&[reap_env("sx", &fake, true, 3600)], &bound, NOW_MS);
        assert!(fake.destroys.lock().unwrap().is_empty());
        assert_eq!(
            summary.kept,
            vec![(
                "sx-old".into(),
                "/wt/unresolved (a worktree whose sandbox could not be resolved)".into()
            )]
        );
    }

    #[test]
    fn account_lifetime_is_the_most_permissive() {
        assert_eq!(account_lifetime(&[(true, 60), (true, 3600)]), 3600);
        assert_eq!(account_lifetime(&[(true, 60), (false, 3600)]), 0);
        assert_eq!(account_lifetime(&[(true, 60), (true, 0)]), 0);
        assert_eq!(account_lifetime(&[]), 0);
    }
}
