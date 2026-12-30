//! The Lead's MCP wiring (THE-2171, THE-2188): a host-minted, scoped pairing
//! token on a dedicated loopback listener, the `thegn mcp proxy --profile` hub,
//! and `thegn mcp wire --lead`.
//!
//! ## The privilege boundary
//!
//! The daemon's unix socket grants implicit admin to any same-uid peer, so the
//! Lead (an agent with a shell tool, sandboxed with that socket masked) talks to
//! the daemon only through its own loopback listener (`local_admin = false`,
//! see `daemon::lead_caps::listener`) with a bearer token minted here:
//!
//! - scopes = `[lead] scopes` clamped by the `[mcp.serve]` ceiling (and the
//!   active profile's overlay); clamp-only, `admin`/`exec` never;
//! - labelled with the tab's caller id; that tab's older pairing is revoked
//!   first, so a token lives until the tab's next spawn (a TTL is queued
//!   separately);
//! - written only to an owner-only per-tab `mcp-<tab>.json` beneath
//!   `$XDG_STATE_HOME/thegn/lead-control/`, a directory deliberately distinct
//!   from (and never inside) the Lead's writable notes dir.
//!
//! No daemon means no Lead tools: [`prepare`] bails rather than inventing an
//! in-process path.

use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use thegn_core::config::Config;
use thegn_core::control::{Scope, ScopeSet};
use thegn_core::fsperm::PrivateDir;
use thegn_core::store::ControlStore;

/// The control dir, relative to `$XDG_STATE_HOME`. Not `thegn/lead`: that is
/// the default `[lead] notes_dir`, which the Lead can write.
pub(crate) const CONTROL_DIR_REL: &str = "thegn/lead-control";
/// The daemon's Lead listener address file inside [`CONTROL_DIR_REL`].
pub(crate) const CONTROL_ADDR_FILE: &str = "control-addr.json";
/// The pairing label of a bare Lead (`wire --lead`); tab Leads use their
/// `lead:<group>/<tab>` caller id.
pub(crate) const PAIRING_LABEL: &str = "lead";

const NO_LISTENER: &str = "no Lead listener: the daemon is not running, or was started before \
                           [lead] was added; restart it from the Lead setup (Alt i) or run \
                           `thegn daemon stop`, then reopen thegn";
/// The refusal when the daemon is disabled. Fixed text: the docs and tests
/// cite it.
const DAEMON_DISABLED: &str = "[daemon] enabled = false: the Lead's tools need the daemon; enable \
                               it, then `thegn daemon stop` and reopen thegn";
const MAX_ADDR_FILE_BYTES: u64 = 4096;

/// What a Lead tab's agent needs for its MCP server: extra agent argv, env,
/// and paths the sandbox must leave readable.
#[allow(dead_code, reason = "consumed by b152 lane 8 (Lead launch)")]
#[derive(Debug, Clone, Default)]
pub(crate) struct LeadMcpPlan {
    pub agent_args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub readable: Vec<std::path::PathBuf>,
    /// The Lead listener's loopback address from `control-addr.json` (b155):
    /// the isolated network namespace forwards exactly this port.
    pub control_addr: Option<SocketAddr>,
}

/// Open (creating owner-only as needed) the Lead control dir beneath
/// `state_home`.
pub(crate) fn control_dir_in(state_home: &Path) -> Result<PrivateDir> {
    // The anchor may be absent on a first run; only that creation path uses
    // `ensure_private_dir` (an existing anchor is never re-tightened).
    if !state_home.exists() {
        thegn_core::fsperm::ensure_private_dir(state_home)
            .with_context(|| format!("could not create state home {}", state_home.display()))?;
    }
    thegn_core::fsperm::ensure_private_dir_beneath(state_home, Path::new(CONTROL_DIR_REL))
        .context("could not secure the Lead control directory")
}

/// The `control-addr.json` body for `addr`.
pub(crate) fn control_addr_json(addr: SocketAddr) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({ "addr": addr.to_string() }))
        .expect("serialize a socket address")
}

/// Publish the daemon's Lead listener address (owner-only, atomic).
pub(crate) fn write_control_addr(state_home: &Path, addr: SocketAddr) -> Result<PathBuf> {
    let dir = control_dir_in(state_home)?;
    dir.write_owner_only_atomic(CONTROL_ADDR_FILE, &control_addr_json(addr))
        .with_context(|| format!("write {}", dir.path().join(CONTROL_ADDR_FILE).display()))
}

/// Parse `control-addr.json`, refusing anything but a loopback address (the
/// token must never be sent off-host because of a tampered file).
pub(crate) fn parse_control_addr(bytes: &[u8]) -> Result<SocketAddr> {
    #[derive(serde::Deserialize)]
    struct File {
        addr: String,
    }
    let file: File = serde_json::from_slice(bytes).context("malformed control-addr.json")?;
    let addr: SocketAddr = file
        .addr
        .parse()
        .with_context(|| format!("control-addr.json: bad address {:?}", file.addr))?;
    anyhow::ensure!(
        addr.ip().is_loopback(),
        "control-addr.json: {addr} is not a loopback address"
    );
    Ok(addr)
}

/// The address the daemon published, read without creating or following
/// anything: the Lead can write the control dir's parent, so a link, a
/// non-regular file or an oversized one is refused, not read. A missing dir or
/// file reads as "no listener".
pub(crate) fn read_published_addr(state_home: &Path) -> Result<SocketAddr> {
    let dir = thegn_core::fsperm::open_existing_dir_beneath(state_home, Path::new(CONTROL_DIR_REL))
        .context("could not open the Lead control directory")?
        .ok_or_else(|| anyhow::anyhow!(NO_LISTENER))?;
    let bytes = dir
        .read_regular(CONTROL_ADDR_FILE, MAX_ADDR_FILE_BYTES)
        .with_context(|| format!("read {}", dir.path().join(CONTROL_ADDR_FILE).display()))?
        .ok_or_else(|| anyhow::anyhow!(NO_LISTENER))?;
    parse_control_addr(&bytes)
}

fn read_control_addr(dir: &PrivateDir) -> Result<SocketAddr> {
    let file = match dir.open_regular_nofollow(CONTROL_ADDR_FILE) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => anyhow::bail!(NO_LISTENER),
        Err(e) => {
            return Err(e)
                .with_context(|| format!("read {}", dir.path().join(CONTROL_ADDR_FILE).display()));
        }
    };
    let mut bytes = Vec::new();
    file.take(MAX_ADDR_FILE_BYTES).read_to_end(&mut bytes)?;
    parse_control_addr(&bytes)
}

/// The Lead token's scopes: `[lead] scopes` clamped by the `[mcp.serve]`
/// ceiling and the profile overlay. Clamp-only: the Lead can never widen
/// `[mcp.serve]`, and `admin`/`exec` are never granted whatever the inputs.
pub(crate) fn clamp_lead_scopes(
    global: Option<ScopeSet>,
    profile: Option<ScopeSet>,
    lead: ScopeSet,
) -> ScopeSet {
    let (set, _) = thegn_core::control::resolve_serve_scopes(
        global,
        profile,
        None,
        Some(lead),
        ScopeSet::of(&[Scope::Read]),
    );
    set.intersect(ScopeSet::of(&[
        Scope::Read,
        Scope::Write,
        Scope::Git,
        Scope::MergeAdd,
    ]))
}

fn lead_scopes(cfg: &Config, lead: &thegn_core::config_lead::LeadConfig) -> ScopeSet {
    let global = cfg.mcp.serve.scope_set();
    let profile = cfg
        .profiles
        .get(&thegn_core::profile::name())
        .and_then(|p| p.mcp_serve.scope_set());
    clamp_lead_scopes(global, profile, lead.scope_set())
}

/// Revoke every live token whose label matches `pred`. Returns how many were
/// revoked.
fn revoke_pairings_where(
    store: &dyn ControlStore,
    now: i64,
    pred: impl Fn(&str) -> bool,
) -> Result<usize> {
    let mut n = 0;
    for row in store.pairings()? {
        if pred(&row.label) && row.revoked_at.is_none() {
            store.revoke_pairing(&row.pairing_id, now)?;
            n += 1;
        }
    }
    Ok(n)
}

/// Revoke every live token of one Lead tab (`label`). Returns how many were
/// revoked.
fn revoke_lead_pairings(store: &dyn ControlStore, now: i64, label: &str) -> Result<usize> {
    revoke_pairings_where(store, now, |l| l == label)
}

/// The caller id (and pairing label) of one headless turn:
/// `lead:wake/<run_id>`. Minting revokes the label's older pairing, so a label
/// shared between turns would let one turn cut off another's token.
pub(crate) fn wake_caller(run_id: &str) -> String {
    format!("{WAKE_CALLER_PREFIX}{run_id}")
}

const WAKE_CALLER_PREFIX: &str = "lead:wake/";

/// Revoke the token of the ended headless turn `caller` and remove its
/// `mcp-<label>.json` (the label is never reused, so nothing would overwrite
/// the file). No other turn or tab is touched: anything that is not a
/// `lead:wake/<run_id>` label is refused, so a stale lease row can never name
/// an interactive tab.
pub(crate) fn revoke_wake_token(caller: &str) -> Result<usize> {
    if !caller.starts_with(WAKE_CALLER_PREFIX) {
        anyhow::bail!("{caller:?} is not a headless Lead turn label");
    }
    let db = thegn_core::db::Db::open()?;
    revoke_launch_token_in(&db, &thegn_core::util::xdg_state_home(), now_ms(), caller)
}

/// Revoke every live Lead token, whatever its tab. Returns how many were
/// revoked.
fn revoke_all_lead_pairings(store: &dyn ControlStore, now: i64) -> Result<usize> {
    revoke_pairings_where(store, now, |l| l == PAIRING_LABEL || l.starts_with("lead:"))
}

/// The caller id (and pairing label) of Lead tab `tab` of `group`:
/// `lead:<group>/<tab>`. The one source for both `launch` and the close path,
/// so a revoke always names the label the spawn minted.
pub(crate) fn tab_caller(group: &str, tab: usize) -> String {
    format!("lead:{group}/{tab}")
}

/// Parse a [`tab_caller`] label back into `(group, tab index)`. Anything else
/// (the bare `lead` label, a foreign label) is `None`.
fn parse_tab_caller(label: &str) -> Option<(&str, usize)> {
    let (group, tab) = label.strip_prefix("lead:")?.rsplit_once('/')?;
    if tab.is_empty() || !tab.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((group, tab.parse().ok()?))
}

/// Whether closing the Lead tab `closing` invalidates the pairing `label`.
///
/// Tab indices shift on close (`Vec::remove`): the tab that was at `i + 1` is
/// now at `i`, but its running agent still holds the token labelled `i + 1`
/// and its env still says `THEGN_CALLER=lead:<group>/<i + 1>`. Left live, that
/// label would be ambiguous: the next tab spawned at index `i + 1` would
/// revoke a token another tab is using, and the shifted tab's own respawn (at
/// `i`) would never revoke its old one. So every label of the same group at
/// or above the closed index is revoked; each surviving tab re-mints under its
/// new index on its next spawn (`mint_lead_token` revokes first anyway).
/// A non-tab caller (the bare `wire --lead` label) invalidates only itself.
pub(crate) fn invalidated_by_close(closing: &str, label: &str) -> bool {
    match (parse_tab_caller(closing), parse_tab_caller(label)) {
        (Some((group, closed)), Some((other_group, index))) => {
            group == other_group && index >= closed
        }
        _ => label == closing,
    }
}

/// Revoke the token of the closed Lead tab `caller` (plus every label the
/// close shifted, see [`invalidated_by_close`]) and remove those tabs'
/// `mcp-<tab>.json` from the control dir. Blocking DB + disk I/O: callers on
/// the loop must run it through `sched::spawn_bg`. Returns how many tokens
/// were revoked.
///
/// The config carries nothing the revoke needs today; it stays in the
/// signature so a later pairing TTL or profile scoping lands without touching
/// the callers.
pub(crate) fn revoke_tab_token(_cfg: &Config, caller: &str) -> Result<usize> {
    let db = thegn_core::db::Db::open()?;
    revoke_tab_token_in(&db, &thegn_core::util::xdg_state_home(), now_ms(), caller)
}

/// Revoke a closed Lead tab's control token (and every label the close
/// shifted, see [`invalidated_by_close`]) and remove its `mcp-<tab>.json`,
/// OFF the loop: the DB write and the unlink run on the bounded background
/// pool, never on the caller. A no-op unless `[lead]` is enabled and `group`
/// is the Lead group. Tab 0 revokes the whole group.
pub(crate) fn revoke_closed_tab_off_loop(cfg: &Config, group: &str, tab: usize) {
    if !crate::lead::enabled(cfg) || !crate::lead::group::is_lead_group(group) {
        return;
    }
    let caller = tab_caller(group, tab);
    let cfg = cfg.clone();
    let admission = crate::sched::spawn_bg(move || match revoke_tab_token(&cfg, &caller) {
        Ok(revoked) => {
            tracing::debug!(target: "thegn::lead", %caller, revoked, "revoked closed Lead tab token");
        }
        // best-effort: a failed revoke leaves the token live until the
        // listener's next start (or the tab index's next mint) revokes it;
        // the close itself must not fail on it.
        Err(error) => {
            tracing::warn!(target: "thegn::lead", %caller, error = %format!("{error:#}"), "revoking a closed Lead tab token failed");
        }
    });
    if admission != crate::sched::Admission::Admitted {
        tracing::warn!(target: "thegn::lead", group, tab, ?admission, "Lead tab token revoke not scheduled");
    }
}

fn revoke_tab_token_in(
    store: &dyn ControlStore,
    state_home: &Path,
    now: i64,
    caller: &str,
) -> Result<usize> {
    // Every label the close touches, live or already revoked: a revoked
    // token's file may still be on disk. One scan serves both the revoke and
    // the file list: the pairings table keeps every revoked row.
    let mut labels: Vec<String> = Vec::new();
    let mut revoked = 0;
    for row in store.pairings()? {
        if !invalidated_by_close(caller, &row.label) {
            continue;
        }
        if row.revoked_at.is_none() {
            store.revoke_pairing(&row.pairing_id, now)?;
            revoked += 1;
        }
        labels.push(row.label);
    }
    labels.push(caller.to_string());
    labels.sort();
    labels.dedup();
    remove_mcp_files_in(state_home, &labels)?;
    Ok(revoked)
}

/// Revoke only `caller`'s token and file after a launch fails post-mint.
/// Unlike a close, this does not shift tab indices or revoke higher tabs.
pub(super) fn revoke_launch_token_in(
    store: &dyn ControlStore,
    state_home: &Path,
    now: i64,
    caller: &str,
) -> Result<usize> {
    let revoked = revoke_lead_pairings(store, now, caller)?;
    remove_mcp_files_in(state_home, &[caller.to_string()])?;
    Ok(revoked)
}

/// Remove the `mcp-<label>.json` of each label, through the held control-dir
/// handle only (`unlinkat` beneath it, never following a link; a sanitized
/// file name can never leave it). An absent control dir is never created
/// here: nothing was ever written. Returns how many files were removed.
fn remove_mcp_files_in(state_home: &Path, labels: &[String]) -> Result<usize> {
    if !state_home.join(CONTROL_DIR_REL).is_dir() {
        return Ok(0);
    }
    let dir = control_dir_in(state_home)?;
    let mut removed = 0;
    for label in labels {
        let file = mcp_file_name(label);
        if dir
            .remove_file(&file)
            .with_context(|| format!("remove {}", dir.path().join(&file).display()))?
        {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Revoke every Lead token at the Lead listener's start. The listener binds a
/// fresh port each start, so no running Lead can hold a usable token for it:
/// every Lead tab still open was wired to the previous address and re-mints on
/// its next spawn. Must run before the new address is published, so a mint
/// against the new listener is never caught by it.
pub(crate) fn revoke_stale_lead_tokens() -> Result<usize> {
    let db = thegn_core::db::Db::open()?;
    revoke_all_lead_pairings(&db, now_ms())
}

/// The per-tab Lead MCP config file name inside [`CONTROL_DIR_REL`].
pub(crate) fn mcp_file_name(caller: &str) -> String {
    format!(
        "mcp-{}.json",
        caller
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            })
            .collect::<String>()
    )
}

/// Mint one Lead tab's control token (approved at mint: the host is trusted),
/// revoking that tab's older tokens first. Returns the bearer token and its
/// pairing ID, so failed publication can revoke only this mint.
///
/// The token expires `ttl_secs` after mint (`[lead] token_ttl_secs`, b155);
/// active use slides it forward (`auth::slide_lead_expiry`), capped at
/// mint + 7 days. `0` (only reachable from tests) mints without an expiry.
pub(super) fn mint_lead_token(
    store: &dyn ControlStore,
    scopes: ScopeSet,
    now: i64,
    label: &str,
    ttl_secs: u64,
) -> Result<MintedLeadToken> {
    revoke_lead_pairings(store, now, label)?;
    let minted = thegn_svc::control::auth::mint(
        thegn_core::control::TokenKind::Control,
        scopes,
        label,
        None,
        lead_token_expiry(now, ttl_secs),
        now,
    );
    store.put_pairing(&minted.row)?;
    Ok(MintedLeadToken {
        token: minted.token,
        pairing_id: minted.row.pairing_id,
    })
}

pub(super) struct MintedLeadToken {
    pub token: String,
    pub pairing_id: String,
}

/// `now + ttl` in unix ms, or `None` for a zero TTL.
fn lead_token_expiry(now: i64, ttl_secs: u64) -> Option<i64> {
    (ttl_secs > 0).then(|| {
        let ttl_ms = i64::try_from(ttl_secs)
            .unwrap_or(i64::MAX)
            .saturating_mul(1000);
        now.saturating_add(ttl_ms)
    })
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| thegn_core::time_policy::saturating_i64(d.as_millis()))
        .unwrap_or(0)
}

/// Whether two directories nest (either inside the other, or equal). Compared
/// lexically and, when both resolve, canonically.
fn dirs_nest(a: &Path, b: &Path) -> bool {
    let lexical = a.starts_with(b) || b.starts_with(a);
    let canonical = match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a.starts_with(&b) || b.starts_with(&a),
        _ => false,
    };
    lexical || canonical
}

/// Prepare the MCP plan for one Lead tab.
pub(crate) fn prepare(cfg: &Config, notes_dir: &Path, caller: &str) -> Result<LeadMcpPlan> {
    prepare_in(
        cfg,
        notes_dir,
        caller,
        &thegn_core::util::xdg_state_home(),
        &|scopes, label| {
            let ttl = cfg
                .lead
                .as_ref()
                .map_or(thegn_core::config_lead::DEFAULT_TOKEN_TTL_SECS, |l| {
                    l.token_ttl_secs
                });
            let db = thegn_core::db::Db::open()?;
            mint_lead_token(&db, scopes, now_ms(), label, ttl)
        },
        &|pairing_id| {
            let db = thegn_core::db::Db::open()?;
            Ok(if db.revoke_pairing(pairing_id, now_ms())? {
                1
            } else {
                0
            })
        },
    )
}

/// Mints the Lead token for the clamped scopes (the DB is opened only after
/// every refusal has passed).
type Mint<'a> = &'a dyn Fn(ScopeSet, &str) -> Result<MintedLeadToken>;
type Revoke<'a> = &'a dyn Fn(&str) -> Result<usize>;

fn prepare_in(
    cfg: &Config,
    notes_dir: &Path,
    caller: &str,
    state_home: &Path,
    mint: Mint<'_>,
    revoke: Revoke<'_>,
) -> Result<LeadMcpPlan> {
    let lead = cfg
        .lead
        .as_ref()
        .context("[lead] is not configured (or is clamped off on this channel)")?;
    anyhow::ensure!(cfg.daemon.enabled, DAEMON_DISABLED);
    let harness = crate::daemon::agent_open::harness_for_agent(cfg, &lead.agent).map(|h| h.id());
    if harness != Some("claude") {
        anyhow::bail!(
            "the Lead's MCP wiring supports claude only for now ([lead] agent {} runs {})",
            lead.agent,
            harness.unwrap_or("an unknown harness")
        );
    }
    let dir = control_dir_in(state_home)?;
    anyhow::ensure!(
        !dirs_nest(dir.path(), notes_dir),
        "[lead] notes_dir {} overlaps the Lead control dir {}: pick a notes_dir outside it",
        notes_dir.display(),
        dir.path().display()
    );
    let addr = read_control_addr(&dir)?;

    let exe = std::env::current_exe().context("resolve the thegn executable")?;
    let exe = exe.to_string_lossy();
    let hub_profile = cfg
        .mcp_proxy
        .profiles
        .get(&lead.mcp_profile)
        .is_some_and(|servers| !servers.is_empty())
        .then_some(lead.mcp_profile.as_str());
    let scopes = lead_scopes(cfg, lead);
    let minted = mint(scopes, caller)?;
    let csv = scopes.to_csv();
    let control_addr = addr;
    let addr = addr.to_string();
    let doc = thegn_core::mcp::wire::lead_entries(&thegn_core::mcp::wire::LeadEntries {
        command: &exe,
        scopes_csv: &csv,
        control_addr: &addr,
        control_token: &minted.token,
        caller,
        hub_profile,
    });
    let bytes = match serde_json::to_vec_pretty(&doc).context("serialize the Lead mcp.json") {
        Ok(bytes) => bytes,
        Err(error) => {
            revoke(&minted.pairing_id)
                .context(format!("revoke Lead token after prepare failed: {error:#}"))?;
            return Err(error);
        }
    };
    let file = mcp_file_name(caller);
    let path = match dir
        .write_owner_only_atomic(&file, &bytes)
        .with_context(|| format!("write {}", dir.path().join(&file).display()))
    {
        Ok(path) => path,
        Err(error) => {
            revoke(&minted.pairing_id)
                .context(format!("revoke Lead token after prepare failed: {error:#}"))?;
            return Err(error);
        }
    };
    Ok(LeadMcpPlan {
        agent_args: vec![
            "--mcp-config".into(),
            path.to_string_lossy().into_owned(),
            "--strict-mcp-config".into(),
        ],
        env: Vec::new(),
        readable: vec![dir.path().to_path_buf()],
        control_addr: Some(control_addr),
    })
}

/// `thegn mcp proxy [--profile <name>]`.
pub(crate) fn run_proxy(cfg: &Config, profile: Option<&str>) -> Result<()> {
    crate::mcp_proxy::run_shim(cfg, profile)
}

/// `thegn mcp wire --lead [--remove]`: write (or remove) the Lead's private
/// mcp.json without spawning anything — a debugging aid. Never touches the
/// user's `~/.claude*` settings: the Lead never uses them.
pub(crate) fn wire_cli(cfg: &Config, remove: bool) -> Result<()> {
    let state_home = thegn_core::util::xdg_state_home();
    if remove {
        let dir = control_dir_in(&state_home)?;
        let file = mcp_file_name(PAIRING_LABEL);
        let removed = dir
            .remove_file(&file)
            .with_context(|| format!("remove {}", dir.path().join(&file).display()))?;
        let db = thegn_core::db::Db::open()?;
        let revoked = revoke_all_lead_pairings(&db, now_ms())?;
        thegn_core::outln!(
            "{} {} (revoked {revoked} Lead token{})",
            if removed { "removed" } else { "nothing at" },
            dir.path().join(&file).display(),
            if revoked == 1 { "" } else { "s" }
        );
        return Ok(());
    }
    let lead = cfg
        .lead
        .as_ref()
        .context("[lead] is not configured (or is clamped off on this channel)")?;
    prepare(cfg, &lead.notes_dir_resolved(), PAIRING_LABEL)?;
    thegn_core::outln!(
        "{}",
        state_home
            .join(CONTROL_DIR_REL)
            .join(mcp_file_name(PAIRING_LABEL))
            .display()
    );
    thegn_core::outln!(
        "(only the bare `lead` pairing was rotated; running tab Leads keep working)"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lead_cfg(agent_cmd: &str) -> Config {
        let mut cfg = Config::default();
        cfg.agents.push(
            toml::from_str(&format!("name = \"lead-agent\"\ncommand = \"{agent_cmd}\"")).unwrap(),
        );
        cfg.lead = Some(thegn_core::config_lead::LeadConfig {
            agent: "lead-agent".into(),
            ..Default::default()
        });
        cfg.daemon.enabled = true;
        cfg
    }

    fn no_store(_: ScopeSet, _: &str) -> Result<MintedLeadToken> {
        panic!("no token may be minted before the refusal")
    }

    fn no_revoke(_: &str) -> Result<usize> {
        panic!("no token may need revoking before the refusal")
    }

    #[test]
    fn prepare_refuses_when_control_addr_is_absent() {
        let state = tempfile::tempdir().unwrap();
        let notes = tempfile::tempdir().unwrap();
        let err = prepare_in(
            &lead_cfg("claude"),
            notes.path(),
            "lead",
            state.path(),
            &no_store,
            &no_revoke,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), NO_LISTENER);
        for needle in [
            "no Lead listener:",
            "was started before",
            "`thegn daemon stop`",
            "Alt i",
        ] {
            assert!(NO_LISTENER.contains(needle), "{needle}");
        }
        assert!(
            !state
                .path()
                .join(CONTROL_DIR_REL)
                .join(mcp_file_name("lead"))
                .exists()
        );
    }

    #[test]
    fn prepare_refuses_without_lead_daemon_or_claude() {
        let state = tempfile::tempdir().unwrap();
        let notes = tempfile::tempdir().unwrap();
        let mut cfg = lead_cfg("claude");
        cfg.lead = None;
        assert!(
            prepare_in(
                &cfg,
                notes.path(),
                "lead",
                state.path(),
                &no_store,
                &no_revoke
            )
            .is_err()
        );

        let mut cfg = lead_cfg("claude");
        cfg.daemon.enabled = false;
        let err = prepare_in(
            &cfg,
            notes.path(),
            "lead",
            state.path(),
            &no_store,
            &no_revoke,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), DAEMON_DISABLED);
        assert!(
            err.to_string().contains("then `thegn daemon stop`"),
            "{err}"
        );

        let err = prepare_in(
            &lead_cfg("codex"),
            notes.path(),
            "lead",
            state.path(),
            &no_store,
            &no_revoke,
        )
        .unwrap_err();
        assert!(
            err.to_string().starts_with(
                "the Lead's MCP wiring supports claude only for now ([lead] agent lead-agent runs "
            ),
            "{err}"
        );
    }

    #[test]
    fn prepare_refuses_a_notes_dir_overlapping_the_control_dir() {
        let state = tempfile::tempdir().unwrap();
        let notes = state.path().join("thegn");
        let err = prepare_in(
            &lead_cfg("claude"),
            &notes,
            "lead",
            state.path(),
            &no_store,
            &no_revoke,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("overlaps the Lead control dir"),
            "{err}"
        );
    }

    #[test]
    fn prepare_mints_a_clamped_token_and_writes_a_private_mcp_json() {
        let state = tempfile::tempdir().unwrap();
        let notes = tempfile::tempdir().unwrap();
        write_control_addr(state.path(), "127.0.0.1:4242".parse().unwrap()).unwrap();
        let mut cfg = lead_cfg("claude");
        // A read-only ceiling clamps the default `[lead] scopes` (read,write).
        cfg.mcp.serve.scopes = Some(vec!["read".into()]);
        cfg.mcp_proxy
            .profiles
            .insert("lead".into(), vec!["todoist".into()]);
        let db = thegn_core::db::Db::open_memory().unwrap();
        // An older Lead token, which the new mint must revoke.
        let old = mint_lead_token(&db, ScopeSet::of(&[Scope::Read]), 1, "lead", 0).unwrap();
        assert!(!old.token.is_empty());
        let ttl = cfg.lead.as_ref().unwrap().token_ttl_secs;
        let mint =
            |scopes: ScopeSet, label: &str| mint_lead_token(&db, scopes, now_ms(), label, ttl);
        let plan = prepare_in(&cfg, notes.path(), "lead", state.path(), &mint, &no_revoke).unwrap();

        let dir = state.path().join(CONTROL_DIR_REL);
        let path = dir.join(mcp_file_name("lead"));
        assert_eq!(
            plan.agent_args,
            [
                "--mcp-config".to_string(),
                path.to_string_lossy().into_owned(),
                "--strict-mcp-config".to_string()
            ]
        );
        assert_eq!(plan.readable, std::slice::from_ref(&dir));
        assert_eq!(plan.control_addr, Some("127.0.0.1:4242".parse().unwrap()));
        crate::platform::test_assert_owner_only_permissions(&path, &dir);
        let doc: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let serve = &doc["mcpServers"]["thegn"];
        assert_eq!(serve["args"][3], "read");
        assert_eq!(serve["env"]["THEGN_CONTROL_ADDR"], "127.0.0.1:4242");
        assert_eq!(serve["env"]["THEGN_CALLER"], "lead");
        assert_eq!(
            doc["mcpServers"]["thegn-lead-hub"]["args"],
            serde_json::json!(["mcp", "proxy", "--profile", "lead"])
        );

        let rows = db.pairings().unwrap();
        let live: Vec<_> = rows.iter().filter(|r| r.revoked_at.is_none()).collect();
        assert_eq!(live.len(), 1, "older Lead tokens are revoked");
        assert_eq!(live[0].label, PAIRING_LABEL);
        assert_eq!(live[0].scope, "read", "clamped by the read-only ceiling");
        assert!(live[0].approved_at.is_some());
        let ttl_ms = i64::try_from(ttl).unwrap() * 1000;
        let expires = live[0].expires_at.expect("a Lead token carries an expiry");
        assert_eq!(
            expires - live[0].created_at,
            ttl_ms,
            "expires at mint + ttl"
        );
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn prepare_infers_claude_from_a_quoted_executable_path_without_a_harness() {
        let state = tempfile::tempdir().unwrap();
        let notes = tempfile::tempdir().unwrap();
        write_control_addr(state.path(), "127.0.0.1:4242".parse().unwrap()).unwrap();
        let cfg = lead_cfg("'/opt/My Tools/claude' --flag");
        let db = thegn_core::db::Db::open_memory().unwrap();
        let ttl = cfg.lead.as_ref().unwrap().token_ttl_secs;
        let mint =
            |scopes: ScopeSet, label: &str| mint_lead_token(&db, scopes, now_ms(), label, ttl);

        let plan = prepare_in(&cfg, notes.path(), "lead", state.path(), &mint, &no_revoke)
            .expect("quoted executable basename infers Claude");

        assert_eq!(plan.control_addr, Some("127.0.0.1:4242".parse().unwrap()));
    }

    #[test]
    fn prepare_revokes_minted_token_when_mcp_file_write_fails() {
        let state = tempfile::tempdir().unwrap();
        let notes = tempfile::tempdir().unwrap();
        write_control_addr(state.path(), "127.0.0.1:4242".parse().unwrap()).unwrap();
        let file = state
            .path()
            .join(CONTROL_DIR_REL)
            .join(mcp_file_name("lead"));
        std::fs::create_dir(&file).unwrap();
        let db = thegn_core::db::Db::open_memory().unwrap();
        let cfg = lead_cfg("claude");
        let ttl = cfg.lead.as_ref().unwrap().token_ttl_secs;
        let mint =
            |scopes: ScopeSet, label: &str| mint_lead_token(&db, scopes, now_ms(), label, ttl);
        let revoke = |pairing_id: &str| {
            Ok(if db.revoke_pairing(pairing_id, now_ms())? {
                1
            } else {
                0
            })
        };

        let error =
            prepare_in(&cfg, notes.path(), "lead", state.path(), &mint, &revoke).unwrap_err();

        assert!(error.to_string().contains("write "), "{error}");
        let pairings = db.pairings().unwrap();
        assert_eq!(pairings.len(), 1);
        assert!(pairings[0].revoked_at.is_some());
    }

    #[test]
    fn prepare_write_failure_revokes_its_pairing_and_preserves_a_newer_same_label_pairing() {
        let state = tempfile::tempdir().unwrap();
        let notes = tempfile::tempdir().unwrap();
        write_control_addr(state.path(), "127.0.0.1:4242".parse().unwrap()).unwrap();
        let cfg = lead_cfg("claude");
        let db = thegn_core::db::Db::open_memory().unwrap();
        let ttl = cfg.lead.as_ref().unwrap().token_ttl_secs;
        let mint = |scopes: ScopeSet, label: &str| {
            let failed_call = mint_lead_token(&db, scopes, now_ms(), label, ttl)?;
            let _newer_call = mint_lead_token(&db, scopes, now_ms(), label, ttl)?;
            Ok(failed_call)
        };
        let revoke = |pairing_id: &str| {
            Ok(if db.revoke_pairing(pairing_id, now_ms())? {
                1
            } else {
                0
            })
        };
        let path = state
            .path()
            .join(CONTROL_DIR_REL)
            .join(mcp_file_name("lead"));
        std::fs::create_dir(&path).unwrap();

        let error =
            prepare_in(&cfg, notes.path(), "lead", state.path(), &mint, &revoke).unwrap_err();
        assert!(error.to_string().contains("write "), "{error}");
        let rows = db.pairings().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows.iter().filter(|row| row.revoked_at.is_none()).count(),
            1,
            "the newer pairing stays live after the older publication fails"
        );
    }

    #[test]
    fn tab_caller_is_the_launch_label_and_parses_back() {
        assert_eq!(tab_caller("lead", 0), "lead:lead/0");
        assert_eq!(tab_caller("lead", 12), "lead:lead/12");
        assert_eq!(parse_tab_caller(&tab_caller("lead", 3)), Some(("lead", 3)));
        assert_eq!(parse_tab_caller("lead:a/b/7"), Some(("a/b", 7)));
        assert_eq!(parse_tab_caller(PAIRING_LABEL), None);
        assert_eq!(parse_tab_caller("lead:lead/"), None);
        assert_eq!(parse_tab_caller("lead:lead/-1"), None);
        assert_eq!(parse_tab_caller("lead:lead/+1"), None);
        assert_eq!(parse_tab_caller("other:lead/1"), None);
    }

    #[test]
    fn closing_a_tab_invalidates_it_and_every_shifted_tab_above_it() {
        let closing = tab_caller("lead", 1);
        let set: Vec<&str> = [
            "lead:lead/0",
            "lead:lead/1",
            "lead:lead/2",
            "lead:lead/10",
            "lead:other/5",
            PAIRING_LABEL,
            "cli",
        ]
        .into_iter()
        .filter(|l| invalidated_by_close(&closing, l))
        .collect();
        assert_eq!(set, ["lead:lead/1", "lead:lead/2", "lead:lead/10"]);
        // The bare label invalidates only itself.
        assert!(invalidated_by_close(PAIRING_LABEL, PAIRING_LABEL));
        assert!(!invalidated_by_close(PAIRING_LABEL, "lead:lead/0"));
    }

    #[test]
    fn revoke_tab_token_revokes_at_or_above_and_removes_files_beneath_the_control_dir_only() {
        let state = tempfile::tempdir().unwrap();
        let db = thegn_core::db::Db::open_memory().unwrap();
        let ro = ScopeSet::of(&[Scope::Read]);
        for label in ["lead:lead/0", "lead:lead/1", "lead:lead/2", PAIRING_LABEL] {
            mint_lead_token(&db, ro, 1, label, 0).unwrap();
        }
        let dir = control_dir_in(state.path()).unwrap();
        for label in ["lead:lead/0", "lead:lead/1", "lead:lead/2"] {
            dir.write_owner_only_atomic(&mcp_file_name(label), b"{}")
                .unwrap();
        }
        // A same-named file outside the control dir must never be touched.
        let outside = state.path().join(mcp_file_name("lead:lead/1"));
        std::fs::write(&outside, b"keep").unwrap();

        let revoked = revoke_tab_token_in(&db, state.path(), 2, "lead:lead/1").unwrap();
        assert_eq!(revoked, 2);
        let mut live: Vec<String> = db
            .pairings()
            .unwrap()
            .into_iter()
            .filter(|r| r.revoked_at.is_none())
            .map(|r| r.label)
            .collect();
        live.sort();
        assert_eq!(live, [PAIRING_LABEL, "lead:lead/0"]);

        let ctl = state.path().join(CONTROL_DIR_REL);
        assert!(ctl.join(mcp_file_name("lead:lead/0")).exists());
        assert!(!ctl.join(mcp_file_name("lead:lead/1")).exists());
        assert!(!ctl.join(mcp_file_name("lead:lead/2")).exists());
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep");

        // Idempotent: a second close of the same index revokes nothing new.
        assert_eq!(
            revoke_tab_token_in(&db, state.path(), 3, "lead:lead/1").unwrap(),
            0
        );
    }

    /// A `Db`-backed store that counts its full-table `pairings()` scans.
    struct ScanCountingStore(thegn_core::db::Db, std::cell::Cell<usize>);

    impl ControlStore for ScanCountingStore {
        fn put_route_credential_rotation(
            &self,
            row: &thegn_core::store::RouteCredentialRotation,
        ) -> anyhow::Result<()> {
            self.0.put_route_credential_rotation(row)
        }
        fn route_credential_rotations(
            &self,
        ) -> anyhow::Result<Vec<thegn_core::store::RouteCredentialRotation>> {
            self.0.route_credential_rotations()
        }
        fn delete_route_credential_rotation(&self, operation_id: &str) -> anyhow::Result<()> {
            self.0.delete_route_credential_rotation(operation_id)
        }
        fn put_daemon(&self, row: &thegn_core::store::DaemonRow) -> anyhow::Result<()> {
            self.0.put_daemon(row)
        }
        fn daemons(&self) -> anyhow::Result<Vec<thegn_core::store::DaemonRow>> {
            self.0.daemons()
        }
        fn daemons_in_scope(
            &self,
            scope: &str,
        ) -> anyhow::Result<Vec<thegn_core::store::DaemonRow>> {
            self.0.daemons_in_scope(scope)
        }
        fn daemons_in_scope_newest(
            &self,
            scope: &str,
            limit: usize,
        ) -> anyhow::Result<Vec<thegn_core::store::DaemonRow>> {
            self.0.daemons_in_scope_newest(scope, limit)
        }
        fn expired_daemons_in_scope(
            &self,
            scope: &str,
            heartbeat_before: i64,
            limit: usize,
        ) -> anyhow::Result<Vec<thegn_core::store::DaemonRow>> {
            self.0
                .expired_daemons_in_scope(scope, heartbeat_before, limit)
        }
        fn del_daemon(&self, daemon_id: &str) -> anyhow::Result<()> {
            self.0.del_daemon(daemon_id)
        }
        fn touch_daemon_heartbeat(&self, daemon_id: &str, now_ms: i64) -> anyhow::Result<()> {
            self.0.touch_daemon_heartbeat(daemon_id, now_ms)
        }
        fn live_daemons(
            &self,
            scope: &str,
            now_ms: i64,
            ttl_ms: i64,
        ) -> anyhow::Result<Vec<thegn_core::store::DaemonRow>> {
            self.0.live_daemons(scope, now_ms, ttl_ms)
        }
        fn freshest_live_daemon(
            &self,
            scope: &str,
            now_ms: i64,
            ttl_ms: i64,
        ) -> anyhow::Result<Option<thegn_core::store::DaemonRow>> {
            self.0.freshest_live_daemon(scope, now_ms, ttl_ms)
        }
        fn put_lease(
            &self,
            session_id: &str,
            daemon_id: &str,
            client_id: Option<&str>,
            kind: &str,
            expires_at: Option<i64>,
            now_ms: i64,
        ) -> anyhow::Result<i64> {
            self.0
                .put_lease(session_id, daemon_id, client_id, kind, expires_at, now_ms)
        }
        fn leases(&self, daemon_id: &str) -> anyhow::Result<Vec<thegn_core::store::LeaseRow>> {
            self.0.leases(daemon_id)
        }
        fn refresh_lease(&self, lease_id: i64, expires_at: i64) -> anyhow::Result<()> {
            self.0.refresh_lease(lease_id, expires_at)
        }
        fn release_lease(&self, lease_id: i64) -> anyhow::Result<()> {
            self.0.release_lease(lease_id)
        }
        fn release_session_leases(&self, session_id: &str) -> anyhow::Result<()> {
            self.0.release_session_leases(session_id)
        }
        fn reap_expired_leases(
            &self,
            daemon_id: &str,
            now_ms: i64,
        ) -> anyhow::Result<Vec<thegn_core::store::LeaseRow>> {
            self.0.reap_expired_leases(daemon_id, now_ms)
        }
        fn clear_daemon_leases(&self, daemon_id: &str) -> anyhow::Result<()> {
            self.0.clear_daemon_leases(daemon_id)
        }
        fn put_pairing(&self, row: &thegn_core::store::PairingRow) -> anyhow::Result<()> {
            self.0.put_pairing(row)
        }
        fn pairings(&self) -> anyhow::Result<Vec<thegn_core::store::PairingRow>> {
            self.1.set(self.1.get() + 1);
            self.0.pairings()
        }
        fn pairing_by_id(
            &self,
            pairing_id: &str,
        ) -> anyhow::Result<Option<thegn_core::store::PairingRow>> {
            self.0.pairing_by_id(pairing_id)
        }
        fn pairing_for_auth(
            &self,
            pairing_id: &str,
            now_ms: i64,
        ) -> anyhow::Result<Option<thegn_core::store::PairingRow>> {
            self.0.pairing_for_auth(pairing_id, now_ms)
        }
        fn approve_pairing(&self, pairing_id: &str, now_ms: i64) -> anyhow::Result<bool> {
            self.0.approve_pairing(pairing_id, now_ms)
        }
        fn redeem_pairing_code(
            &self,
            pairing_id: &str,
            now_ms: i64,
        ) -> anyhow::Result<Option<thegn_core::store::PairingRow>> {
            self.0.redeem_pairing_code(pairing_id, now_ms)
        }
        fn replace_parked_phone_token(
            &self,
            code_id: &str,
            peer: &str,
            token_hash: &str,
            expires_at: Option<i64>,
            now_ms: i64,
        ) -> anyhow::Result<Option<thegn_core::store::PairingRow>> {
            self.0
                .replace_parked_phone_token(code_id, peer, token_hash, expires_at, now_ms)
        }
        fn revoke_pairing(&self, pairing_id: &str, now_ms: i64) -> anyhow::Result<bool> {
            self.0.revoke_pairing(pairing_id, now_ms)
        }
        fn slide_pairing_expiry(&self, pairing_id: &str, expires_at: i64) -> anyhow::Result<bool> {
            self.0.slide_pairing_expiry(pairing_id, expires_at)
        }
        fn bind_pairing_peer(&self, pairing_id: &str, peer: &str) -> anyhow::Result<bool> {
            self.0.bind_pairing_peer(pairing_id, peer)
        }
        fn has_live_bound_peer(&self, peer: &str, now_ms: i64) -> anyhow::Result<bool> {
            self.0.has_live_bound_peer(peer, now_ms)
        }
        fn pending_pairing(
            &self,
            pairing_id: &str,
            now_ms: i64,
        ) -> anyhow::Result<Option<thegn_core::store::PairingRow>> {
            self.0.pending_pairing(pairing_id, now_ms)
        }
        fn pairing_code(
            &self,
            pairing_id: &str,
        ) -> anyhow::Result<Option<thegn_core::store::PairingRow>> {
            self.0.pairing_code(pairing_id)
        }
    }

    impl thegn_core::store::IdempotencyStore for ScanCountingStore {
        fn idempotency_record(
            &self,
            identity: &thegn_core::idempotency::IdempotencyKey,
        ) -> anyhow::Result<Option<thegn_core::idempotency::IdempotencyRecord>> {
            self.0.idempotency_record(identity)
        }
        fn insert_idempotency_if_absent(
            &self,
            row: &thegn_core::idempotency::IdempotencyRecord,
        ) -> anyhow::Result<bool> {
            self.0.insert_idempotency_if_absent(row)
        }
        fn complete_idempotency(
            &self,
            row: &thegn_core::idempotency::IdempotencyRecord,
            completed_ms: i64,
        ) -> anyhow::Result<bool> {
            self.0.complete_idempotency(row, completed_ms)
        }
        fn release_idempotency(
            &self,
            row: &thegn_core::idempotency::IdempotencyRecord,
        ) -> anyhow::Result<bool> {
            self.0.release_idempotency(row)
        }
        fn mark_idempotency_unknown(
            &self,
            identity: &thegn_core::idempotency::IdempotencyKey,
        ) -> anyhow::Result<bool> {
            self.0.mark_idempotency_unknown(identity)
        }
        fn evict_idempotency(
            &self,
            now_ms: i64,
        ) -> anyhow::Result<Vec<thegn_core::idempotency::IdempotencyKey>> {
            self.0.evict_idempotency(now_ms)
        }
        fn delete_idempotency_principal(&self, principal: &str) -> anyhow::Result<usize> {
            self.0.delete_idempotency_principal(principal)
        }
    }

    #[test]
    fn revoke_tab_token_scans_the_pairings_table_once() {
        let state = tempfile::tempdir().unwrap();
        let store = ScanCountingStore(
            thegn_core::db::Db::open_memory().unwrap(),
            std::cell::Cell::new(0),
        );
        let ro = ScopeSet::of(&[Scope::Read]);
        for label in ["lead:lead/0", "lead:lead/1", "lead:lead/2"] {
            mint_lead_token(&store.0, ro, 1, label, 0).unwrap();
        }
        let revoked = revoke_tab_token_in(&store, state.path(), 2, "lead:lead/1").unwrap();
        assert_eq!(revoked, 2);
        // The pairings table keeps every revoked row, so each extra scan
        // costs a read of the whole history: a close reads it once.
        assert_eq!(store.1.get(), 1);
    }

    #[test]
    fn a_failed_launch_revokes_only_its_own_token_and_file() {
        let state = tempfile::tempdir().unwrap();
        let db = thegn_core::db::Db::open_memory().unwrap();
        let ro = ScopeSet::of(&[Scope::Read]);
        let labels = ["lead:lead/0", "lead:lead/1", "lead:lead/2"];
        for label in labels {
            mint_lead_token(&db, ro, 1, label, 0).unwrap();
        }
        let dir = control_dir_in(state.path()).unwrap();
        for label in labels {
            dir.write_owner_only_atomic(&mcp_file_name(label), b"{}")
                .unwrap();
        }
        // Tab 1's respawn fails after its mint: tabs 0 and 2 keep running and
        // must keep their tokens (a close would revoke tab 2 too).
        let revoked = revoke_launch_token_in(&db, state.path(), 2, "lead:lead/1").unwrap();
        assert_eq!(revoked, 1);
        let mut live: Vec<String> = db
            .pairings()
            .unwrap()
            .into_iter()
            .filter(|r| r.revoked_at.is_none())
            .map(|r| r.label)
            .collect();
        live.sort();
        assert_eq!(live, ["lead:lead/0", "lead:lead/2"]);
        let ctl = state.path().join(CONTROL_DIR_REL);
        assert!(ctl.join(mcp_file_name("lead:lead/0")).exists());
        assert!(!ctl.join(mcp_file_name("lead:lead/1")).exists());
        assert!(ctl.join(mcp_file_name("lead:lead/2")).exists());
    }

    #[test]
    fn overlapping_headless_turns_keep_their_tokens_until_each_ends() {
        let state = tempfile::tempdir().unwrap();
        let db = thegn_core::db::Db::open_memory().unwrap();
        let dir = control_dir_in(state.path()).unwrap();
        let ro = ScopeSet::of(&[Scope::Read]);
        let start = |run_id: &str, now: i64| {
            let caller = wake_caller(run_id);
            let minted = mint_lead_token(&db, ro, now, &caller, 0).unwrap();
            dir.write_owner_only_atomic(&mcp_file_name(&caller), b"{}")
                .unwrap();
            (caller, minted.pairing_id)
        };
        let live = |(caller, pairing_id): &(String, String)| {
            let row = db.pairing_by_id(pairing_id).unwrap().unwrap();
            let file = state
                .path()
                .join(CONTROL_DIR_REL)
                .join(mcp_file_name(caller));
            assert_eq!(row.revoked_at.is_none(), file.exists(), "{caller}");
            row.revoked_at.is_none()
        };
        let first = start("a", 1);
        let second = start("b", 2);
        assert!(live(&first), "the second mint must not revoke the first");
        assert!(live(&second));
        assert_eq!(
            revoke_launch_token_in(&db, state.path(), 3, &first.0).unwrap(),
            1
        );
        assert!(!live(&first));
        assert!(live(&second), "the first turn's end spares the second");
        assert_eq!(
            revoke_launch_token_in(&db, state.path(), 4, &second.0).unwrap(),
            1
        );
        assert!(!live(&second));
    }

    #[test]
    fn mcp_file_removal_never_creates_an_absent_control_dir() {
        let state = tempfile::tempdir().unwrap();
        assert_eq!(
            remove_mcp_files_in(state.path(), &["lead:lead/0".to_string()]).unwrap(),
            0
        );
        assert!(!state.path().join(CONTROL_DIR_REL).exists());
    }

    #[test]
    fn lead_scopes_are_clamp_only() {
        let rw = ScopeSet::of(&[Scope::Read, Scope::Write]);
        let ro = ScopeSet::of(&[Scope::Read]);
        // A read-only ceiling can never be widened by `[lead] scopes`.
        assert_eq!(clamp_lead_scopes(Some(ro), None, rw), ro);
        assert_eq!(clamp_lead_scopes(Some(rw), Some(ro), rw), ro);
        assert_eq!(clamp_lead_scopes(None, None, rw), rw);
        // admin/exec never survive, whatever the inputs.
        let all = ScopeSet::universe();
        let got = clamp_lead_scopes(Some(all), None, all);
        assert!(!got.contains(Scope::Admin) && !got.contains(Scope::Exec));
        assert!(got.contains(Scope::Read) && got.contains(Scope::Write));
    }

    #[test]
    fn control_addr_round_trips_and_refuses_non_loopback() {
        let addr: SocketAddr = "127.0.0.1:5151".parse().unwrap();
        assert_eq!(parse_control_addr(&control_addr_json(addr)).unwrap(), addr);
        assert!(parse_control_addr(br#"{"addr":"10.0.0.2:80"}"#).is_err());
        assert!(parse_control_addr(b"nope").is_err());
    }

    #[test]
    fn control_addr_file_is_owner_only_and_outside_the_default_notes_dir() {
        let state = tempfile::tempdir().unwrap();
        let path = write_control_addr(state.path(), "127.0.0.1:1".parse().unwrap()).unwrap();
        crate::platform::test_assert_owner_only_permissions(&path, path.parent().unwrap());
        // `[lead] notes_dir` defaults to `<state>/thegn/lead`.
        assert!(!dirs_nest(
            &state.path().join(CONTROL_DIR_REL),
            &state.path().join("thegn/lead")
        ));
    }
}
