//! Loop-side plugin state + drain handler.
//!
//! The off-loop host (`crate::plugins`) discovers plugins, runs their
//! processes and forwards their NDJSON messages here; this module owns the
//! per-plugin [`PluginRuntime`] state machines and applies verbs at drain
//! time. Everything on the drain path is non-blocking: notification records
//! are flushed off-loop by [`flush_alerts`], `host.call` dispatch happens on
//! the [`Dispatcher`] thread (which answers the plugin directly through its
//! [`SessionWriter`], never re-entering the loop), and respawns are scheduled
//! through `crate::plugins::PluginsHost::respawn`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use thegn_core::plugin_api::{
    API_VERSION, Alert, AuditDecision, Capability, Contribution, Event, EventKind, ExtensionPoint,
    HOST_VERB_SUPPORT, HostVerb, IoRequest, NegotiatedManifest, PluginApiError, PluginId,
    PluginMode, PluginRuntime, PluginSpec, RowRole, RowUpdate, RpcError, RpcErrorCode, RpcMessage,
    RpcResponse, SupportState, SurfaceId, View, WorktreeFieldCaps,
};
use thegn_svc::issue::IssueCaps;
use thegn_svc::plugin::session::SessionFailure;
use thegn_svc::plugin::{LoadedPlugin, SessionEvent, SessionWriter};

use crate::chrome::FrameModel;
use crate::plugin_damage::PluginDamage;
use crate::plugins::inbox::{PluginInbox, RejectedRequest};
use crate::plugins::{LoadedState, OneShotStart, PluginMsg, PluginRx, PluginsHost, SessionGen};

const MAX_PENDING_ALERTS_PER_PLUGIN: usize = 16;
// The inbox/toast row is display text, so keep its stricter host-side cap.
const MAX_ALERT_MESSAGE_BYTES: usize = 1024;
const _: () = assert!(MAX_ALERT_MESSAGE_BYTES <= thegn_core::plugin_api::MAX_ALERT_MESSAGE_BYTES);
/// Global per-drain byte budget for the alert outbox across all plugins
/// (`source.len() + message.len()` summed over `pending_alerts`).
const MAX_PENDING_ALERT_BYTES: usize = 64 * 1024;
const _: () = assert!(
    MAX_PENDING_ALERT_BYTES
        >= MAX_ALERT_MESSAGE_BYTES + thegn_core::plugin_api::MAX_ALERT_SOURCE_BYTES
);
const MAX_FEED_BRIDGES: usize = crate::plugins::feed_hub::MAX_FEED_SUBSCRIBERS;
const MAX_SUBSCRIPTIONS_PER_PLUGIN: usize = thegn_core::plugin_api::MAX_PLUGIN_SUBSCRIPTIONS;
const MAX_PLUGIN_MESSAGES_PER_DRAIN: usize = 256;
const DISPATCH_QUEUE_CAPACITY: usize = 64;
const MAX_DISPATCH_IN_FLIGHT_PER_PLUGIN: usize = 8;
const DISPATCH_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);
const MAX_ROW_UPDATES_PER_MESSAGE: usize = 256;
const MAX_ROW_FIELDS_PER_PLUGIN: usize = 8;
const MAX_ROW_WORKTREES_PER_FIELD: usize = 256;
const MAX_ROW_WORKTREE_KEY_BYTES: usize = 4096;
const MAX_ROW_TEXT_BYTES: usize = 256;
const MAX_ROW_TEXT_CELLS: usize = 48;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RowValue {
    pub text: String,
    pub role: RowRole,
    /// API 0.6 `ttl_secs`: the value is dropped at this instant (a one-shot
    /// loop deadline via [`PluginsState::next_row_expiry`], never a cadence).
    pub expires_at: Option<std::time::Instant>,
    /// API 0.6 `until_scan`: the value is dropped on its worktree's next
    /// changed glyph scan ([`emit_changed_scans`]).
    pub until_scan: bool,
}

impl RowValue {
    /// What the sidebar shows. Expiry metadata is not display, so refreshing a
    /// TTL with identical text and role is not damage.
    fn same_display(&self, other: &Self) -> bool {
        self.text == other.text && self.role == other.role
    }
}

/// One field's values, keyed by the worktree key the plugin sent.
pub(crate) type RowFieldValues = BTreeMap<String, RowValue>;
pub(crate) type RowFieldSnapshot = BTreeMap<(String, String), RowFieldValues>;

fn same_display_values(old: &RowFieldValues, new: &RowFieldValues) -> bool {
    old.len() == new.len()
        && old
            .iter()
            .zip(new)
            .all(|((old_key, old), (new_key, new))| old_key == new_key && old.same_display(new))
}

/// One live (or dead-but-remembered) plugin on the loop side.
pub(crate) struct PluginEntry {
    pub apps: BTreeMap<String, crate::apps::plugin::SharedApp>,
    pub plugin: LoadedPlugin,
    pub runtime: PluginRuntime,
    grants: std::collections::HashSet<Capability>,
    /// Generation of the resident process whose writer and events are live.
    pub session: Option<SessionGen>,
    /// Highest generation whose exit or replacement has been observed.
    pub retired: Option<SessionGen>,
    /// Exit received before the worker published that generation's writer.
    pub pending_exit: Option<SessionGen>,
    /// `Some` while a resident session is alive; `None` for one-shot plugins
    /// and dead residents.
    pub writer: Option<SessionWriter>,
    /// A live event-feed subscription for this resident generation.
    pub feed_sub: Option<crate::plugins::feed_hub::FeedSubscription>,
    /// Contributions currently in effect, selected during manifest negotiation.
    /// Runtime `register` messages confirm these declarations but cannot add to them.
    pub contributions: Vec<Contribution>,
    /// How many restarts have been *attempted* (drives the backoff schedule).
    pub restarts: u32,
    /// Restart cap reached: dead until a config reload rebuilds the state.
    pub disabled: bool,
    /// Live `provider.call` correlation for resident plugins with provider
    /// contributions (`ExtensionPoint::IssueProvider`); `None` otherwise.
    pub bridge: Option<std::sync::Arc<thegn_svc::plugin::ProviderBridge>>,
    focus_tickets: Mutex<BTreeMap<String, FocusTicket>>,
    /// Status text of the last reported one-shot failure; cleared by a
    /// successful run so a recurring scheduled failure is reported once.
    last_one_shot_failure: Option<String>,
}

struct FocusTicket {
    surface: String,
    session: SessionGen,
    epoch: u64,
    deadline: std::time::Instant,
}

/// Loop-side plugin state: entries by plugin id (BTreeMap ⇒ stable statusbar
/// order) plus the outboxes the loop flushes off-thread after each drain.
pub(crate) struct PluginsState {
    pub plugins: BTreeMap<String, PluginEntry>,
    pub(crate) row_fields: RowFieldSnapshot,
    pub(crate) loading: bool,
    /// Notifications raised via the `notify` verb this drain, recorded to the
    /// inbox off-loop by [`flush_alerts`]. `(plugin id, alert)`.
    pub pending_alerts: Vec<(String, Alert)>,
    /// Number of alerts dropped per plugin in the current outbox batch.
    pending_alert_drops: BTreeMap<String, usize>,
    /// Running `source.len() + message.len()` over `pending_alerts`.
    pending_alert_bytes: usize,
    /// Alerts dropped per plugin because the global byte budget was reached.
    pending_alert_byte_drops: BTreeMap<String, usize>,
    inbox: Option<Arc<PluginInbox>>,
    /// Lazily started `host.call` dispatcher (a thread is only spawned once a
    /// plugin actually calls).
    dispatcher: Option<Dispatcher>,
    counters: crate::plugin_stats::Totals,
    /// Shared config for dispatcher daemon discovery and the event-feed hub.
    cfg: Arc<thegn_core::config::Config>,
    feed_hub: crate::plugins::feed_hub::FeedHub,
    navigation_epoch: u64,
    active_app: String,
    modal_owns_input: bool,
}

impl PluginsState {
    pub(crate) fn new(cfg: thegn_core::config::Config) -> Self {
        let cfg = Arc::new(cfg);
        Self {
            plugins: BTreeMap::new(),
            row_fields: BTreeMap::new(),
            loading: true,
            pending_alerts: Vec::new(),
            pending_alert_drops: BTreeMap::new(),
            pending_alert_bytes: 0,
            pending_alert_byte_drops: BTreeMap::new(),
            inbox: None,
            dispatcher: None,
            counters: crate::plugin_stats::Totals::default(),
            cfg: Arc::clone(&cfg),
            feed_hub: crate::plugins::feed_hub::FeedHub::new(
                crate::plugins::feed_hub::daemon_source(cfg),
            ),
            navigation_epoch: 0,
            active_app: String::new(),
            modal_owns_input: false,
        }
    }

    pub(crate) fn user_input(&mut self) {
        self.navigation_epoch = self.navigation_epoch.wrapping_add(1);
    }

    pub(crate) fn update_app_context(&mut self, active_app: &str, modal_owns_input: bool) {
        if self.active_app != active_app {
            self.navigation_epoch = self.navigation_epoch.wrapping_add(1);
            self.active_app = active_app.to_owned();
        }
        self.modal_owns_input = modal_owns_input;
        if let Some(inbox) = &self.inbox {
            inbox.set_active_app(active_app);
        }
    }

    pub(crate) fn next_app_deadline(&self) -> Option<std::time::Instant> {
        self.plugins
            .values()
            .flat_map(|entry| entry.apps.values())
            .filter_map(|app| {
                app.lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .next_deadline()
            })
            .min()
    }

    /// The earliest TTL expiry across the row store. `None` when no stored
    /// value carries a TTL, so idle stays a true block.
    pub(crate) fn next_row_expiry(&self) -> Option<std::time::Instant> {
        self.row_fields
            .values()
            .flat_map(BTreeMap::values)
            .filter_map(|value| value.expires_at)
            .min()
    }

    /// The single loop deadline the plugins contribute to the one timed poll
    /// site: the earliest app request or row expiry. Equal to
    /// [`Self::next_app_deadline`] when no row carries a TTL.
    pub(crate) fn next_loop_deadline(&self) -> Option<std::time::Instant> {
        match (self.next_app_deadline(), self.next_row_expiry()) {
            (Some(app), Some(row)) => Some(app.min(row)),
            (app, row) => app.or(row),
        }
    }

    /// Remove every row value whose TTL is due at `now`. Returns true when
    /// anything was removed (sidebar content damage).
    pub(crate) fn expire_rows(&mut self, now: std::time::Instant) -> bool {
        self.retain_row_values(|_, value| value.expires_at.is_none_or(|at| at > now))
    }

    /// Remove `until_scan` values keyed by any changed worktree's path or
    /// branch (resolved by `crate::plugin_row_sync::row_store_keys`, the
    /// same keys the sidebar projection reads). Returns true when anything was
    /// removed.
    pub(crate) fn drop_until_scan(&mut self, changed: &[ScannedWorktree<'_>]) -> bool {
        let keys: std::collections::BTreeSet<&str> = changed
            .iter()
            .flat_map(|(path, branch)| crate::plugin_row_sync::row_store_keys(path, *branch))
            .flatten()
            .collect();
        if keys.is_empty() {
            return false;
        }
        self.retain_row_values(|key, value| !(value.until_scan && keys.contains(key.as_str())))
    }

    /// Keep the row values `keep` accepts; a field left empty is removed, as
    /// an empty push removes it.
    fn retain_row_values(&mut self, mut keep: impl FnMut(&String, &RowValue) -> bool) -> bool {
        let mut removed = false;
        self.row_fields.retain(|_, values| {
            let before = values.len();
            values.retain(|key, value| keep(key, value));
            removed |= values.len() != before;
            !values.is_empty()
        });
        removed
    }

    fn has_until_scan_rows(&self) -> bool {
        self.row_fields
            .values()
            .flat_map(BTreeMap::values)
            .any(|value| value.until_scan)
    }

    pub(crate) fn app_tabs(&self) -> Vec<crate::apps::plugin::AppTabDescriptor> {
        let mut tabs = Vec::new();
        for (plugin, entry) in &self.plugins {
            for contribution in &entry.contributions {
                if contribution.extension_point != ExtensionPoint::AppTab {
                    continue;
                }
                let Some(surface) = contribution.surface.as_ref() else {
                    continue;
                };
                let Some(shared) = entry.apps.get(contribution.id.as_str()) else {
                    continue;
                };
                tabs.push(crate::apps::plugin::AppTabDescriptor {
                    id: format!("plugin:{plugin}:{}", contribution.id.as_str()),
                    label: contribution.label.clone(),
                    surface: surface.as_str().to_owned(),
                    shared: shared.clone(),
                });
            }
        }
        tabs
    }

    pub(crate) fn take_focus_request(&mut self) -> Option<String> {
        for (plugin, entry) in &self.plugins {
            for contribution in &entry.contributions {
                if contribution.extension_point != ExtensionPoint::AppTab {
                    continue;
                }
                if let Some(app) = entry.apps.get(contribution.id.as_str()) {
                    let mut app = app.lock().unwrap_or_else(|error| error.into_inner());
                    if app.focus_requested {
                        app.focus_requested = false;
                        return Some(format!("plugin:{plugin}:{}", contribution.id.as_str()));
                    }
                }
            }
        }
        None
    }

    /// Lazily start the host.call dispatcher, sharing the config without
    /// cloning the full value on each request.
    fn dispatcher(&mut self) -> &mut Dispatcher {
        self.dispatcher
            .get_or_insert_with(|| Dispatcher::spawn(Arc::clone(&self.cfg)))
    }
}

/// Scope-check one `host.call` capability id against a plugin's granted scope
/// set, through the same catalog + `required_scope` lattice every other door
/// uses. Pure; unit-tested.
pub(crate) fn host_call_check(spec: &PluginSpec, cap: &str) -> Result<(), RpcError> {
    let Some(row) = thegn_core::capability::CATALOG
        .iter()
        .find(|r| r.id.as_str() == cap)
    else {
        return Err(RpcError::new(
            RpcErrorCode::Invalid,
            format!("unknown capability {cap}"),
        ));
    };
    // Plugin reachability is scope-based (THE-3965): every routed row the
    // catalog does not exclude, with its reason. `merge.add` is excluded too,
    // but keeps its own scope-checked `Denied` answer below so its audit
    // records the target it was refused for.
    if row.verb != thegn_core::control::Verb::MergeAdd
        && let Some(why) = row.plugin_exclusion()
    {
        return Err(RpcError::new(
            RpcErrorCode::Unsupported,
            format!("{cap} is not exposed on the plugin surface: {why}"),
        ));
    }
    let need = thegn_core::control::required_scope(row.verb);
    if !spec.scope_set().allows(need) {
        return Err(RpcError::new(
            RpcErrorCode::Denied,
            format!("{cap} requires the {need:?} scope, which this plugin was not granted"),
        ));
    }
    if !spec
        .manifest
        .capabilities
        .iter()
        .any(|declared| declared.kind() == "control" && declared.target() == cap)
    {
        Err(RpcError::new(
            RpcErrorCode::Denied,
            format!("{cap} was not declared as a control capability by this plugin"),
        ))
    } else if row.verb == thegn_core::control::Verb::MergeAdd {
        // Plugin host.call dispatch uses the local control client, whose
        // daemon credential is local-admin. Until the daemon accepts a
        // non-forgeable plugin/session entitlement bound to a canonical
        // worktree and branch, forwarding merge.add would widen this
        // plugin grant to local-admin authority.
        Err(RpcError::new(
            RpcErrorCode::Denied,
            "plugin merge.add is disabled until the daemon can authorize a canonical worktree and branch for this plugin session",
        ))
    } else {
        Ok(())
    }
}

/// Enforce the canonical verb support/mode row and declared API before dispatch.
/// Reserved verbs are refused with a typed unsupported error before dispatch
/// and before any capability audit. A one-shot process can print any valid
/// wire verb, but resident-only request/reply verbs must not become
/// accidentally supported merely because decoding succeeds; each verb's
/// `since` version must also fit the manifest.
fn host_verb_check(spec: &PluginSpec, verb: HostVerb) -> Result<(), RpcError> {
    let row = HOST_VERB_SUPPORT
        .iter()
        .find(|row| row.verb == verb)
        .expect("HostVerb::ALL and HOST_VERB_SUPPORT are pinned to the same set");
    if row.state == SupportState::Reserved {
        return Err(RpcError::new(
            RpcErrorCode::Unsupported,
            format!(
                "{} is reserved by this host and not implemented ({})",
                verb.method_name(),
                row.owner
            ),
        ));
    }
    if row.state != SupportState::Wired || !row.modes.contains(&spec.mode) {
        return Err(RpcError::new(
            RpcErrorCode::Unsupported,
            format!(
                "{} is not supported for {} plugins; supported modes: {}",
                verb.method_name(),
                spec.mode.wire_name(),
                row.modes
                    .iter()
                    .map(|mode| mode.wire_name())
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        ));
    }
    if row.since > spec.manifest.api {
        return Err(RpcError::new(
            RpcErrorCode::Unsupported,
            format!(
                "{} requires plugin API {}; this plugin declares {}",
                verb.method_name(),
                row.since,
                spec.manifest.api
            ),
        ));
    }
    Ok(())
}

/// Argument-level authorization for the capabilities whose admission depends on
/// what is asked for, not only on the verb's scope (THE-3965). `host.call`
/// forwards over the local-admin control socket, which would admit anything the
/// verb-level check let through, so the plugin's own grant is enforced here.
/// Pure; unit-tested.
pub(crate) fn host_call_args_check(
    spec: &PluginSpec,
    cap: &str,
    params: &serde_json::Value,
) -> Result<(), RpcError> {
    let text = |key: &str| params.get(key).and_then(serde_json::Value::as_str);
    let refusal = match cap {
        "actions.invoke" => thegn_core::action_authz::agent_invoke_refusal(
            text("id").unwrap_or(""),
            spec.scope_set(),
            |target| target.plugin_exclusion().map(str::to_owned),
        ),
        "views.get" => thegn_core::action_authz::agent_topic_refusal(text("topic").unwrap_or(""))
            .map(str::to_owned),
        _ => None,
    };
    match refusal {
        Some(why) => Err(RpcError::new(RpcErrorCode::Denied, why)),
        None => Ok(()),
    }
}

/// Private params key carrying the caller's grant to `dispatch_one` for `hello`
/// (the reply's scopes are clamped to it); the handler overwrites every
/// plugin-supplied `hello` param, so a plugin cannot set it.
const HELLO_HELD_SCOPES_KEY: &str = "\0held_scopes";

/// Apply the pure scope decision and record it in the plugin runtime's audit
/// stream before any control dispatch. Both successful and denied calls use
/// this path, including unknown or deliberately unexposed capabilities.
fn authorize_host_call(
    entry: &mut PluginEntry,
    cap: &str,
    params: &serde_json::Value,
) -> Result<(), RpcError> {
    let result = host_call_check(&entry.plugin.spec, cap)
        .and_then(|()| host_call_args_check(&entry.plugin.spec, cap, params));
    let target = (cap == "merge.add")
        .then(|| params.get("worktree").and_then(serde_json::Value::as_str))
        .flatten();
    entry.runtime.record_host_call_decision_in_session(
        entry.plugin.spec.manifest.id.clone(),
        cap,
        if result.is_ok() {
            AuditDecision::Granted
        } else {
            AuditDecision::Denied
        },
        target,
        entry.session,
    );
    result
}

/// The grant set a plugin's [`PluginRuntime`] is built with. The negotiated
/// grants (empty today — the host contract grants nothing wholesale) are
/// widened with the host-side policy for what a loaded plugin may always do:
/// drive the surfaces of its accepted contributions, keep its own namespaced
/// state, and — when a `NotificationSource` contribution was accepted — raise
/// alerts under its own id (plus any `notify:*` capability it declared).
pub(crate) fn effective_grants(
    neg: &NegotiatedManifest,
    spec: &PluginSpec,
) -> std::collections::HashSet<Capability> {
    let mut grants = neg.granted.clone();
    let id = spec.manifest.id.as_str();
    grants.insert(Capability::new("state", id));
    let mut notification_source = false;
    for c in &neg.accepted_contributions {
        match c.extension_point {
            ExtensionPoint::WorktreeField => {
                grants.insert(Capability::new("surface", "rowfield"));
            }
            ExtensionPoint::AppTab => {
                grants.insert(Capability::new("surface", "app"));
            }
            ExtensionPoint::StatusBarSegment => {
                grants.insert(Capability::new("surface", "statusbar"));
            }
            ExtensionPoint::NotificationSource => {
                grants.insert(Capability::new("surface", "notification"));
                notification_source = true;
            }
            _ => {}
        }
    }
    if notification_source {
        grants.insert(Capability::new("notify", id));
        for cap in &spec.manifest.capabilities {
            if cap.kind() == "notify" {
                grants.insert(cap.clone());
            }
        }
    }
    grants
}

fn gate_app_tabs(contributions: &mut Vec<Contribution>, allowed: bool) -> Vec<Contribution> {
    if allowed {
        return Vec::new();
    }
    let mut removed = Vec::new();
    contributions.retain(|contribution| {
        if contribution.extension_point == ExtensionPoint::AppTab {
            removed.push(contribution.clone());
            false
        } else {
            true
        }
    });
    removed
}

/// Build one loop-side entry from a discovery result.
fn build_entry(st: LoadedState) -> (PluginEntry, Vec<Contribution>) {
    let mut negotiated = st.negotiated;
    let mut contributions = negotiated.accepted_contributions.clone();
    let removed = gate_app_tabs(
        &mut contributions,
        crate::channel_state::allows(thegn_core::channel::Feature::PluginApps),
    );
    negotiated.accepted_contributions = contributions.clone();
    negotiated.granted = effective_grants(&negotiated, &st.plugin.spec);
    let grants = negotiated.granted.clone();
    let bridge = st.writer.as_ref().and_then(|w| {
        contributions
            .iter()
            .any(|c| c.extension_point == ExtensionPoint::IssueProvider)
            .then(|| {
                thegn_svc::plugin::ProviderBridge::new(w.clone(), st.plugin.spec.run_timeout())
            })
    });
    let requests = Arc::new(Mutex::new(crate::apps::plugin::RequestLedger::default()));
    let app_background = st.plugin.spec.background
        && st.plugin.spec.mode == PluginMode::Resident
        && st
            .plugin
            .spec
            .manifest
            .capabilities
            .iter()
            .any(|c| c.as_str() == "background:sync");
    let apps = contributions
        .iter()
        .filter(|contribution| {
            contribution.extension_point == ExtensionPoint::AppTab && contribution.surface.is_some()
        })
        .map(|contribution| {
            let mut app = crate::apps::plugin::AppState::new(app_background);
            app.writer = st.writer.clone();
            app.session = st.session;
            app.timeout = st.plugin.spec.run_timeout();
            app.requests = requests.clone();
            (
                contribution.id.as_str().to_owned(),
                Arc::new(Mutex::new(app)),
            )
        })
        .collect();
    (
        PluginEntry {
            apps,
            runtime: PluginRuntime::new(negotiated),
            grants,
            plugin: st.plugin,
            session: st.session,
            retired: None,
            pending_exit: None,
            writer: st.writer,
            feed_sub: None,
            contributions,
            restarts: 0,
            disabled: false,
            bridge,
            focus_tickets: Mutex::new(BTreeMap::new()),
            last_one_shot_failure: None,
        },
        removed,
    )
}

/// Publish the live issue-provider bridges to the process-global registry
/// the hydration workers read (`crate::plugin_providers`). Called after any
/// event that changes the live set (load, exit, respawn, disable).
fn sync_provider_registry(state: &PluginsState) {
    let rows = state
        .plugins
        .iter()
        .filter(|(_, e)| !e.disabled)
        .filter_map(|(id, e)| {
            let bridge = e.bridge.clone()?;
            let label = e
                .contributions
                .iter()
                .find(|c| c.extension_point == ExtensionPoint::IssueProvider)
                .map(|c| c.label.clone())
                .unwrap_or_else(|| id.clone());
            let caps = e
                .contributions
                .iter()
                .find(|c| c.extension_point == ExtensionPoint::IssueProvider)
                .map(|c| {
                    IssueCaps::from_json(&c.caps).unwrap_or_else(|error| {
                        tracing::warn!(
                            plugin = %id,
                            error = %error,
                            "invalid issue provider caps; treating optional operations as unsupported"
                        );
                        IssueCaps::default()
                    })
                })
                .unwrap_or_default();
            Some((id.clone(), label, bridge, caps))
        })
        .collect();
    crate::plugin_providers::set_issue_providers(rows);
}

/// Send the `activate` callback to a freshly (re)started resident session:
/// the negotiated api version plus the effective grant list, sorted for
/// determinism.
fn send_activate(entry: &PluginEntry) {
    let Some(writer) = &entry.writer else { return };
    let mut granted: Vec<String> = effective_grants_of(entry)
        .iter()
        .map(|c| c.as_str().to_string())
        .collect();
    granted.sort();
    // best-effort: a session that died between spawn and activate surfaces
    // via its Exit event.
    let background = entry.plugin.spec.background
        && entry.plugin.spec.mode == PluginMode::Resident
        && entry
            .plugin
            .spec
            .manifest
            .capabilities
            .iter()
            .any(|c| c.as_str() == "background:sync");
    if let Err(error) = writer.notify_control(
        thegn_core::plugin_api::PluginCallback::Activate,
        serde_json::json!({ "api": API_VERSION, "session": writer.session_token(), "granted": granted, "background": background }),
    ) {
        tracing::debug!(target: "thegn::plugin", %error, "activate not admitted; Exit handles it");
    }
}

/// Keep activation grants identical to the negotiated runtime grant set.
fn effective_grants_of(entry: &PluginEntry) -> std::collections::HashSet<Capability> {
    entry.grants.clone()
}

/// Snapshot the generic row-field store for sidebar composition. The clone is
/// bounded by the per-plugin field/worktree quotas and keeps rendering
/// independent from plugin runtime state.
#[allow(dead_code)] // sidebar rendering consumes this seam in the following lane
pub(crate) fn row_field_values(state: &PluginsState) -> RowFieldSnapshot {
    state.row_fields.clone()
}

/// Host-originated `on_event` kind sent when a worktree's git glyph scan lands
/// with a changed result. Delivered straight to the plugin writer, never via
/// the daemon feed hub.
pub(crate) use thegn_core::plugin_api::WORKTREE_SCANNED_EVENT;

/// One changed worktree: `(path, live branch or None for a detached HEAD)`.
pub(crate) type ScannedWorktree<'a> = (&'a str, Option<&'a str>);

/// Paths of `new` whose glyph value differs from `old` or that `old` lacks, in
/// path order. A path only in `old` (a removed worktree) is not reported.
pub(crate) fn changed_scan_paths<'a>(
    old: &BTreeMap<String, crate::sidebar::GitGlyphs>,
    new: &'a BTreeMap<String, crate::sidebar::GitGlyphs>,
) -> Vec<&'a str> {
    new.iter()
        .filter(|(path, glyphs)| old.get(*path) != Some(*glyphs))
        .map(|(path, _)| path.as_str())
        .collect()
}

/// A plugin receives `thegn.worktree_scanned` only when it owns an accepted
/// `WorktreeField`, subscribed to the event, and has a live resident writer.
/// Computed on demand (no I/O) so it cannot go stale across subscribe, exit
/// or reload.
fn scan_recipient(entry: &PluginEntry) -> Option<&SessionWriter> {
    if entry.disabled {
        return None;
    }
    let writer = entry.writer.as_ref()?;
    let has_field = entry.contributions.iter().any(|contribution| {
        contribution.extension_point == ExtensionPoint::WorktreeField
            && serde_json::from_value::<WorktreeFieldCaps>(contribution.caps.clone()).is_ok()
    });
    if !has_field {
        return None;
    }
    let subscribed =
        entry.runtime.subscriptions().iter().any(
            |(_, kind)| matches!(kind, EventKind::Custom(name) if name == WORKTREE_SCANNED_EVENT),
        );
    subscribed.then_some(writer)
}

/// Whether a changed scan has anything to do: a plugin is eligible for
/// `thegn.worktree_scanned`, or an `until_scan` row value is waiting to be
/// dropped. Lets the model-swap path skip the glyph diff entirely otherwise.
pub(crate) fn has_scan_subscriber(state: &PluginsState) -> bool {
    state.has_until_scan_rows()
        || state
            .plugins
            .values()
            .any(|entry| scan_recipient(entry).is_some())
}

/// Model-swap hook: diff the accepted hydration's glyphs against the
/// on-screen model, drop `until_scan` row values of each changed worktree,
/// then notify eligible plugins. The branch is the scan's live `HEAD`
/// (`SidebarStatus::branches`, absent for a detached HEAD); the incoming
/// model's rows are not rebuilt yet at this point. The swap re-projects the
/// row store afterwards, so a drop needs no separate damage.
pub(crate) fn emit_changed_scans(state: &mut PluginsState, old: &FrameModel, new: &FrameModel) {
    let pairs = changed_scans(old, new);
    drop_then_emit_with(state, &pairs, notify_scanned);
}

/// Drop BEFORE sending, so a plugin's re-push in answer to the event lands
/// after the drop and is never erased by it.
fn drop_then_emit_with(
    state: &mut PluginsState,
    changed: &[ScannedWorktree<'_>],
    send: impl FnMut(
        &PluginsState,
        &SessionWriter,
        &str,
        serde_json::Value,
    ) -> Result<(), SessionFailure>,
) {
    if changed.is_empty() {
        return;
    }
    state.drop_until_scan(changed);
    emit_worktree_scanned_with(state, changed, send);
}

/// The changed worktrees of a model swap with their live branch.
fn changed_scans<'a>(old: &FrameModel, new: &'a FrameModel) -> Vec<ScannedWorktree<'a>> {
    changed_scan_paths(&old.sidebar_status.git, &new.sidebar_status.git)
        .into_iter()
        .map(|path| {
            let branch = new
                .sidebar_status
                .observed_branches
                .get(path)
                .map(String::as_str);
            (path, branch)
        })
        .collect()
}

/// The production sender: one coalesced `on_event` frame. Admission is a
/// mutex push, safe on the loop.
fn notify_scanned(
    _: &PluginsState,
    writer: &SessionWriter,
    key: &str,
    params: serde_json::Value,
) -> Result<(), SessionFailure> {
    writer.notify_coalesced(thegn_core::plugin_api::PluginCallback::OnEvent, key, params)
}

/// Send one coalesced `thegn.worktree_scanned` notification per eligible
/// plugin per changed worktree. The coalescing key is per worktree, so at
/// most one frame per (plugin, worktree) is pending and it carries the latest
/// payload. A full or closed queue drops the event (debug log, no retry): the
/// next changed scan self-heals. `send` also sees the state, so tests can
/// observe what the store held when each frame was queued.
fn emit_worktree_scanned_with(
    state: &PluginsState,
    changed: &[ScannedWorktree<'_>],
    mut send: impl FnMut(
        &PluginsState,
        &SessionWriter,
        &str,
        serde_json::Value,
    ) -> Result<(), SessionFailure>,
) {
    if changed.is_empty() {
        return;
    }
    for (plugin, entry) in &state.plugins {
        let Some(writer) = scan_recipient(entry) else {
            continue;
        };
        for (path, branch) in changed {
            let key = format!("{WORKTREE_SCANNED_EVENT}\0{path}");
            let params = serde_json::json!({
                "kind": EventKind::Custom(WORKTREE_SCANNED_EVENT.into()),
                "payload": { "path": path, "branch": branch },
            });
            if let Err(error) = send(state, writer, &key, params) {
                tracing::debug!(
                    target: "thegn::plugin",
                    plugin = %plugin,
                    path = %path,
                    ?error,
                    "worktree_scanned event dropped"
                );
            }
        }
    }
}

/// The statusbar segments to render: `(label, cached view)` for every
/// accepted `StatusBarSegment` contribution that has produced a view, in
/// stable (plugin id, contribution) order.
pub(crate) fn statusbar_views(state: &PluginsState) -> Vec<(String, View)> {
    let mut out = Vec::new();
    for entry in state.plugins.values() {
        if entry.disabled {
            continue;
        }
        for c in &entry.contributions {
            if c.extension_point != ExtensionPoint::StatusBarSegment {
                continue;
            }
            let Some(surface) = &c.surface else { continue };
            if let Some(view) = entry.runtime.view(surface) {
                out.push((c.label.clone(), view.clone()));
            }
        }
    }
    out
}

/// The same segments as [`statusbar_views`], as plain text keyed by plugin, for
/// the published status snapshot the service's `plugins` topic is built from.
pub(crate) fn statusbar_segments(
    state: &PluginsState,
) -> Vec<thegn_core::plugin_status::PluginStatusSegment> {
    let mut out = Vec::new();
    for (plugin, entry) in &state.plugins {
        if entry.disabled {
            continue;
        }
        for c in &entry.contributions {
            if c.extension_point != ExtensionPoint::StatusBarSegment {
                continue;
            }
            let Some(surface) = &c.surface else { continue };
            if let Some(view) = entry.runtime.view(surface) {
                out.push(thegn_core::plugin_status::PluginStatusSegment {
                    plugin: plugin.clone(),
                    label: c.label.clone(),
                    text: view.text_content(),
                });
            }
        }
    }
    out
}

/// Palette rows contributed by plugins: one per accepted `PaletteAction`
/// contribution, keyed `plugin:<plugin>:<contribution>` — a namespaced,
/// contract-negotiated class the dispatch arm handles before `Action`
/// lookup, so the "every palette key is an Action" invariant keeps holding
/// for everything else.
pub(crate) fn palette_items(state: &PluginsState) -> Vec<crate::palette::PaletteItem> {
    let mut out = Vec::new();
    for (id, entry) in &state.plugins {
        if entry.disabled {
            continue;
        }
        for c in &entry.contributions {
            if c.extension_point != ExtensionPoint::PaletteAction {
                continue;
            }
            out.push(crate::palette::PaletteItem::new(
                format!("plugin:{id}:{}", c.id.as_str()),
                format!("\u{2699} {}  (plugin: {id})", c.label),
            ));
        }
    }
    out
}

/// Invoke a plugin palette action by its `plugin:<plugin>:<contribution>`
/// key. Dispatch follows the configured plugin mode: a live resident gets an
/// `on_event` notification (`kind: Action`, `payload.id` = the contribution),
/// while a one-shot plugin runs once via
/// `crate::plugins::PluginsHost::run_one_shot`. A resident without a live
/// writer reports that it is unavailable and is never run as one-shot.
pub(crate) fn invoke_palette_action(
    state: &PluginsState,
    host: Option<&crate::plugins::PluginsHost>,
    key: &str,
) -> Option<String> {
    let rest = key.strip_prefix("plugin:")?;
    let (plugin, contribution) = rest.split_once(':')?;
    let entry = state.plugins.get(plugin)?;
    if entry.disabled {
        return Some(format!("Plugin {plugin} is disabled until config reload"));
    }
    let owns = entry.contributions.iter().any(|c| {
        c.extension_point == ExtensionPoint::PaletteAction && c.id.as_str() == contribution
    });
    if !owns {
        return Some(format!("Plugin {plugin} has no action {contribution}"));
    }
    let event = thegn_core::plugin_api::Event::new(
        thegn_core::plugin_api::EventKind::Action,
        serde_json::json!({ "id": contribution }),
    );
    match entry.plugin.spec.mode {
        PluginMode::Resident => match &entry.writer {
            Some(writer) => {
                if let Some((surface, app)) = entry.contributions.iter().find_map(|item| {
                    (item.extension_point == ExtensionPoint::AppTab)
                        .then(|| {
                            Some((
                                item.surface.as_ref()?.as_str().to_owned(),
                                entry.apps.get(item.id.as_str())?.clone(),
                            ))
                        })
                        .flatten()
                }) {
                    let Some(session) = entry.session else {
                        return Some(format!("Plugin {plugin} is not running (restarting)"));
                    };
                    let Ok(ticket_id) = writer.next_request_id() else {
                        return Some(format!("Plugin {plugin} is not running (restarting)"));
                    };
                    let token = format!("{session}:{ticket_id}");
                    let mut app = app.lock().unwrap_or_else(|error| error.into_inner());
                    let event = thegn_core::plugin_app::AppEventParams {
                        surface: surface.clone(),
                        session: writer.session_token().to_owned(),
                        state_scope: app
                            .view
                            .as_ref()
                            .map_or_else(String::new, |view| view.state_scope.clone()),
                        revision: app.view.as_ref().map_or(0, |view| view.revision),
                        focus_ticket: Some(token.clone()),
                        event: thegn_core::plugin_app::AppEvent::Invoke {
                            id: contribution.to_owned(),
                        },
                    };
                    if let Err(error) = app.request_event(event) {
                        return Some(format!("Plugin {plugin}: {error}"));
                    }
                    drop(app);
                    let now = std::time::Instant::now();
                    let mut tickets = entry
                        .focus_tickets
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    tickets.retain(|_, ticket| ticket.deadline > now);
                    if tickets.len() < 8 {
                        tickets.insert(
                            token,
                            FocusTicket {
                                surface,
                                session,
                                epoch: state.navigation_epoch,
                                deadline: now + std::time::Duration::from_secs(5),
                            },
                        );
                    }
                    return Some(format!("Plugin {plugin}: {contribution}"));
                }
                if let Err(e) = writer.notify(
                    thegn_core::plugin_api::PluginCallback::OnEvent,
                    serde_json::to_value(&event).unwrap_or_default(),
                ) {
                    return Some(format!("Plugin {plugin}: {e}"));
                }
                Some(format!("Plugin {plugin}: {contribution}"))
            }
            None => Some(format!("Plugin {plugin} is not running (restarting)")),
        },
        PluginMode::OneShot => {
            let start = host?.run_one_shot(entry.plugin.clone());
            Some(one_shot_status(plugin, contribution, start))
        }
    }
}

fn one_shot_status(plugin: &str, contribution: &str, start: OneShotStart) -> String {
    match start {
        OneShotStart::Started => format!("Plugin {plugin}: running {contribution}"),
        OneShotStart::Busy => format!("Plugin {plugin}: {contribution} is already running"),
        OneShotStart::Overloaded => format!(
            "Plugin {plugin}: {contribution} not started: too many plugin runs in flight ({} max)",
            crate::plugins::MAX_INFLIGHT_ONE_SHOTS
        ),
        OneShotStart::Failed => format!("Plugin {plugin}: could not start {contribution}"),
    }
}

/// Record this drain's raised alerts to the notification inbox, off-loop.
/// Call after [`drain`] from the event loop. One job per non-empty drain is
/// sent to the shared DB writer, which counts queue overflow.
pub(crate) fn flush_alerts(state: &mut PluginsState) {
    flush_alerts_with(state, |alerts| {
        crate::db_task::persist(move |db| persist_alert_batch(db, alerts));
    });
}

fn persist_alert_batch(db: &thegn_core::db::Db, alerts: Vec<(String, Alert)>) {
    for (plugin, alert) in alerts {
        if let Err(error) = crate::automation_events::emit(
            db,
            "plugin",
            &plugin,
            &format!("{}: {}", alert.source, alert.message),
            "",
        ) {
            tracing::debug!(target: "thegn::plugin", plugin = %plugin, error = %error, "plugin alert persistence failed");
        }
    }
}

fn flush_alerts_with(state: &mut PluginsState, submit: impl FnOnce(Vec<(String, Alert)>)) {
    let finished = if let Some(dispatcher) = &state.dispatcher {
        dispatcher.take_outcomes()
    } else {
        Vec::new()
    };
    for finished in finished {
        if let Some(entry) = state.plugins.get_mut(finished.plugin.as_str()) {
            entry.runtime.record_host_call_outcome(
                finished.audit.0,
                finished.audit.1,
                finished.outcome,
            );
        }
    }
    if let Some(dispatcher) = &state.dispatcher {
        for (plugin, counts) in dispatcher.take_diagnostics() {
            state.counters.add_dispatch(
                &plugin,
                counts.rejected,
                counts.timed_out,
                counts.unavailable,
                counts.abandoned,
                counts.undelivered,
            );
            if counts.rejected > 0
                || counts.timed_out > 0
                || counts.unavailable > 0
                || counts.abandoned > 0
                || counts.undelivered > 0
            {
                tracing::warn!(target: "thegn::plugin", plugin = %plugin, rejected = counts.rejected, timed_out = counts.timed_out, unavailable = counts.unavailable, abandoned = counts.abandoned, undelivered = counts.undelivered, "plugin host.call dispatcher pressure");
            }
        }
    }
    if let Some(inbox) = &state.inbox {
        for (plugin, counts) in inbox.take_diagnostics() {
            state
                .counters
                .add_inbox(&plugin, counts.coalesced, counts.dropped, counts.rejected);
            if counts.dropped > 0 || counts.rejected > 0 {
                tracing::warn!(target: "thegn::plugin", plugin = %plugin, coalesced = counts.coalesced, dropped = counts.dropped, rejected = counts.rejected, cap = crate::plugins::inbox::MAX_QUEUED_EVENTS_PER_PLUGIN, "plugin event queue saturated");
            } else if counts.coalesced > 0 {
                tracing::debug!(target: "thegn::plugin", plugin = %plugin, coalesced = counts.coalesced, "plugin event queue coalesced updates");
            }
        }
    }
    let live: std::collections::BTreeSet<&str> = state.plugins.keys().map(String::as_str).collect();
    state.counters.retain(|plugin| live.contains(plugin));
    crate::plugin_stats::retain_sched(|plugin| live.contains(plugin));
    let in_flight = state
        .dispatcher
        .as_ref()
        .map_or_else(BTreeMap::new, Dispatcher::in_flight);
    let bridge: BTreeMap<String, thegn_svc::plugin::BridgeStats> = state
        .plugins
        .iter()
        .filter_map(|(id, entry)| {
            entry
                .bridge
                .as_ref()
                .map(|bridge| (id.clone(), bridge.stats()))
        })
        .collect();
    crate::plugin_stats::publish(crate::plugin_stats::merge_sched(
        crate::plugin_stats::merge_bridge(state.counters.rows(&in_flight), &bridge),
    ));
    crate::plugin_stats::publish_segments(statusbar_segments(state));
    let alerts = std::mem::take(&mut state.pending_alerts);
    state.pending_alert_bytes = 0;
    for (plugin, dropped) in std::mem::take(&mut state.pending_alert_byte_drops) {
        tracing::warn!(target: "thegn::plugin", plugin = %plugin, dropped, budget = MAX_PENDING_ALERT_BYTES, "plugin alerts dropped: per-drain outbox byte budget reached");
    }
    for (plugin, dropped) in std::mem::take(&mut state.pending_alert_drops) {
        tracing::warn!(target: "thegn::plugin", plugin = %plugin, dropped, cap = MAX_PENDING_ALERTS_PER_PLUGIN, "plugin alerts dropped: per-drain outbox cap reached");
    }
    if alerts.is_empty() {
        return;
    }
    submit(alerts);
}

/// Apply up to [`MAX_PLUGIN_MESSAGES_PER_DRAIN`] queued message units, preserving
/// FIFO order and leaving any remaining messages queued for the caller to
/// re-poll. A one-shot run is applied whole even if it exceeds the budget.
/// Returns the narrowest aggregate render damage (statusbar content, structural
/// lifecycle/contribution change, or none). The before/after comparison is
/// deliberately made around the whole drain so coalesced updates that return
/// to their original view stay idle.
/// `host` is the respawn/shutdown handle; `None` (tests) records restart
/// decisions without spawning anything.
pub(crate) fn drain(
    rx: &mut PluginRx,
    state: &mut PluginsState,
    model: &mut FrameModel,
    host: Option<&PluginsHost>,
) -> PluginDamage {
    drain_with_responder(rx, state, model, host, &mut respond)
}

fn drain_with_responder(
    rx: &mut PluginRx,
    state: &mut PluginsState,
    model: &mut FrameModel,
    host: Option<&PluginsHost>,
    responder: &mut impl FnMut(&PluginEntry, RpcResponse),
) -> PluginDamage {
    state.inbox = Some(rx.inbox());
    let before_views = statusbar_views(state);
    let mut damage = PluginDamage::None;
    let mut applied = 0;
    while applied < MAX_PLUGIN_MESSAGES_PER_DRAIN {
        if let Some(rejected) = rx.pop_rejected_if_lifecycle_empty() {
            applied = applied.saturating_add(1);
            answer_rejected(state, rejected, responder);
            continue;
        }
        let Ok(msg) = rx.try_recv() else {
            break;
        };
        applied = applied.saturating_add(match &msg {
            PluginMsg::OneShot { run, .. } => match run {
                Ok(run) => run.messages.len().max(1),
                Err(_) => 1,
            },
            PluginMsg::Event { .. }
            | PluginMsg::Loaded(_)
            | PluginMsg::Refused(_)
            | PluginMsg::Respawned { .. }
            | PluginMsg::RespawnWorkerStartFailed { .. }
            | PluginMsg::RetryRespawn { .. } => 1,
        });
        match msg {
            PluginMsg::Loaded(list) => {
                state.loading = false;
                for st in list {
                    let id = st.plugin.spec.manifest.id.as_str().to_string();
                    let (entry, removed_apps) = build_entry(st);
                    send_activate(&entry);
                    let failed_resident_start =
                        entry.plugin.spec.mode == PluginMode::Resident && entry.writer.is_none();
                    if let Some(dispatcher) = &state.dispatcher {
                        dispatcher.discard_outcomes_for_plugin(&id);
                    }
                    state.row_fields.retain(|(owner, _), _| owner != &id);
                    state.plugins.insert(id.clone(), entry);
                    if !removed_apps.is_empty() {
                        model.status = format!("Plugin {id}: unsupported app tabs were removed");
                    }
                    if failed_resident_start {
                        damage.merge(handle_exit(state, model, host, &id, None, false));
                    }
                }
                sync_provider_registry(state);
                damage.merge(PluginDamage::Structural);
            }
            PluginMsg::Refused(problems) => {
                if let Some(first) = problems.first() {
                    let plugin = first
                        .plugin
                        .chars()
                        .filter(|character| !character.is_control() && *character != '`')
                        .take(32)
                        .collect::<String>();
                    let plugin = if plugin.is_empty() {
                        "plugin"
                    } else {
                        plugin.as_str()
                    };
                    model.status = if problems.len() > 1 {
                        format!(
                            "Plugin manifest `{plugin}` failed validation (+{} more); run `thegn plugin check`",
                            problems.len() - 1
                        )
                    } else {
                        format!(
                            "Plugin manifest `{plugin}` failed validation; run `thegn plugin check`"
                        )
                    };
                }
                damage.merge(PluginDamage::Structural);
            }
            PluginMsg::Event {
                plugin,
                session,
                event,
            } => {
                let Some(entry) = state.plugins.get(&plugin) else {
                    tracing::debug!(target: "thegn::plugin", plugin = %plugin, session, "event from a replaced plugin session dropped");
                    continue;
                };
                let is_current = entry.session == Some(session);
                let is_queued_after_exit =
                    entry.session.is_none() && entry.retired == Some(session);
                // A future generation's Exit must survive the inbox-before-
                // Respawned race. Other messages from that generation are
                // pre-activation output and remain dropped until its writer is
                // installed.
                let is_future_exit = entry.session.is_none()
                    && matches!(&event, SessionEvent::Exit { .. })
                    && entry.retired.is_none_or(|retired| session > retired);
                if !(is_current || is_queued_after_exit || is_future_exit) {
                    tracing::debug!(target: "thegn::plugin", plugin = %plugin, session, "event from a replaced plugin session dropped");
                    continue;
                }
                match event {
                    SessionEvent::Message(m) => {
                        damage.merge(apply_message_with(state, &plugin, m, &mut *responder))
                    }
                    SessionEvent::Response(r) => {
                        let accepted = is_current
                            && state.plugins.get(&plugin).is_some_and(|entry| {
                                entry.apps.values().any(|app| {
                                    app.lock()
                                        .unwrap_or_else(|error| error.into_inner())
                                        .push_response(session, r.clone())
                                })
                            });
                        if !accepted {
                            tracing::debug!(target: "thegn::plugin", plugin = %plugin, id = r.id, "unroutable response from originating plugin session");
                        }
                    }
                    SessionEvent::Junk(line) => {
                        tracing::debug!(target: "thegn::plugin", plugin = %plugin, "junk: {line}");
                    }
                    SessionEvent::Exit { code } => {
                        if is_current {
                            damage.merge(handle_exit(state, model, host, &plugin, code, false));
                        } else if is_future_exit && let Some(entry) = state.plugins.get_mut(&plugin)
                        {
                            entry.pending_exit = Some(session);
                        }
                    }
                }
            }
            PluginMsg::OneShot {
                plugin,
                invoked,
                run,
            } => match run {
                Ok(run) => {
                    if let Some(entry) = state.plugins.get_mut(&plugin) {
                        entry.last_one_shot_failure = None;
                    }
                    for line in &run.junk {
                        tracing::debug!(target: "thegn::plugin", plugin = %plugin, "junk: {line}");
                    }
                    if run.truncated {
                        tracing::warn!(target: "thegn::plugin", plugin = %plugin, "one-shot output truncated");
                    }
                    for m in run.messages {
                        damage.merge(apply_message_with(state, &plugin, m, &mut *responder));
                    }
                }
                Err(e) => {
                    tracing::warn!(target: "thegn::plugin", plugin = %plugin, error = %e, "one-shot run failed");
                    let permanently_missing = one_shot_executable_missing(&e);
                    let text = if permanently_missing {
                        format!(
                            "plugin {plugin}: executable missing — disabled until config reload"
                        )
                    } else {
                        one_shot_failure_status(&plugin, &e)
                    };
                    let should_report = state.plugins.get(&plugin).is_some_and(|entry| {
                        entry.last_one_shot_failure.as_deref() != Some(text.as_str())
                            || (invoked && !permanently_missing)
                    });
                    if should_report {
                        model.status = text.clone();
                        damage.merge(PluginDamage::Structural);
                    }
                    if let Some(entry) = state.plugins.get_mut(&plugin) {
                        entry.last_one_shot_failure = Some(text);
                        if permanently_missing {
                            entry.disabled = true;
                        }
                    }
                    if permanently_missing {
                        if let Some(host) = host {
                            host.set_disabled(&plugin);
                        }
                        sync_provider_registry(state);
                    }
                }
            },
            PluginMsg::Respawned {
                plugin,
                session,
                writer,
            } => {
                if !state.plugins.contains_key(&plugin) {
                    continue;
                }
                match writer {
                    Some(w) => {
                        let Some(session) = session else {
                            tracing::debug!(target: "thegn::plugin", plugin = %plugin, "respawned writer has no session generation; dropping it");
                            continue;
                        };
                        if state
                            .plugins
                            .get(&plugin)
                            .is_some_and(|entry| entry.pending_exit == Some(session))
                        {
                            let entry = state.plugins.get_mut(&plugin).expect("checked above");
                            entry.pending_exit = None;
                            entry.session = Some(session);
                            damage.merge(handle_exit(state, model, host, &plugin, None, false));
                            continue;
                        }
                        let entry = state.plugins.get_mut(&plugin).expect("checked above");
                        if let Some(retired) = entry.session.take() {
                            entry.retired = Some(
                                entry
                                    .retired
                                    .map_or(retired, |previous| previous.max(retired)),
                            );
                        }
                        entry.runtime.begin_generation();
                        // Like the feed subscription, `subscribe` is per
                        // process: the new one has not asked for events yet.
                        entry.runtime.clear_subscriptions();
                        entry.feed_sub = None;
                        if entry
                            .contributions
                            .iter()
                            .any(|c| c.extension_point == ExtensionPoint::IssueProvider)
                        {
                            entry.bridge = Some(thegn_svc::plugin::ProviderBridge::new(
                                w.clone(),
                                entry.plugin.spec.run_timeout(),
                            ));
                        }
                        entry.writer = Some(w);
                        entry.session = Some(session);
                        entry.pending_exit = None;
                        entry
                            .focus_tickets
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .clear();
                        for app in entry.apps.values() {
                            let mut app = app.lock().unwrap_or_else(|error| error.into_inner());
                            app.writer = entry.writer.clone();
                            app.session = Some(session);
                            app.ready = false;
                            app.epoch = app.epoch.wrapping_add(1);
                            if let Some(view) = &mut app.view {
                                view.revision = 0;
                                view.status = "Plugin restarting…".into();
                            }
                        }
                        send_activate(entry);
                        sync_provider_registry(state);
                        damage.merge(PluginDamage::Structural);
                    }
                    // The respawn itself failed: treat like another crash so
                    // the backoff keeps climbing toward the cap.
                    None => damage.merge(handle_exit(state, model, host, &plugin, None, false)),
                }
            }
            PluginMsg::RespawnWorkerStartFailed { plugin } => {
                damage.merge(handle_exit(state, model, host, &plugin, None, true));
            }
            PluginMsg::RetryRespawn { plugin } => {
                let id = plugin.spec.manifest.id.as_str().to_string();
                if let Some(host) = host
                    && state.plugins.get(&id).is_some_and(|entry| !entry.disabled)
                {
                    host.respawn(plugin, std::time::Duration::ZERO);
                } else {
                    tracing::debug!(target: "thegn::plugin", plugin = %id, "delayed restart ignored because plugin is absent, disabled, or host is unavailable");
                }
            }
        }
    }
    if damage < PluginDamage::Structural {
        damage.merge(crate::plugin_damage::classify(
            &before_views,
            &statusbar_views(state),
        ));
    }
    damage
}

/// Status-line text for a failed one-shot run. A non-zero exit shows only its
/// code: the plugin's stderr can echo resolved secret env values. Text is
/// terminal-safe and bounded.
fn one_shot_failure_status(plugin: &str, error: &thegn_svc::plugin::PluginError) -> String {
    let status = match error {
        thegn_svc::plugin::PluginError::Exit {
            code: Some(code), ..
        } => format!("plugin {plugin}: one-shot run exited {code}"),
        thegn_svc::plugin::PluginError::Exit { code: None, .. } => {
            format!("plugin {plugin}: one-shot run was killed")
        }
        other => format!("plugin {plugin}: {other}"),
    };
    thegn_core::msg::terminal_safe(&status)
        .chars()
        .take(200)
        .collect()
}

fn one_shot_executable_missing(error: &thegn_svc::plugin::PluginError) -> bool {
    match error {
        thegn_svc::plugin::PluginError::Exit {
            code: Some(127), ..
        } => true,
        thegn_svc::plugin::PluginError::Spawn(message) => {
            message.starts_with(thegn_svc::plugin::proc::MISSING_EXECUTABLE_PREFIX)
        }
        _ => false,
    }
}

fn answer_rejected(
    state: &PluginsState,
    rejected: RejectedRequest,
    responder: &mut impl FnMut(&PluginEntry, RpcResponse),
) {
    if let Some(entry) = state.plugins.get(&rejected.plugin)
        && entry.session == Some(rejected.session)
    {
        responder(
            entry,
            RpcResponse::err(
                rejected.id,
                RpcError::new(RpcErrorCode::RateLimited, "host plugin queue full"),
            ),
        );
    } else {
        tracing::debug!(target: "thegn::plugin", plugin = %rejected.plugin, session = rejected.session, id = rejected.id, "rejected request from a replaced plugin session dropped");
    }
}

/// A resident session died: decide restart (backoff, capped at 3) or mark the
/// plugin disabled-until-reload.
fn handle_exit(
    state: &mut PluginsState,
    model: &mut FrameModel,
    host: Option<&PluginsHost>,
    plugin: &str,
    code: Option<i32>,
    worker_start_failed: bool,
) -> PluginDamage {
    let Some(entry) = state.plugins.get_mut(plugin) else {
        return PluginDamage::None;
    };
    let rows_before = state.row_fields.len();
    state.row_fields.retain(|(owner, _), _| owner != plugin);
    let rows_cleared = state.row_fields.len() != rows_before;
    entry.writer = None;
    entry
        .focus_tickets
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clear();
    if let Some(session) = entry.session.take() {
        entry.retired = Some(
            entry
                .retired
                .map_or(session, |retired| retired.max(session)),
        );
    }
    for app in entry.apps.values() {
        let mut app = app.lock().unwrap_or_else(|error| error.into_inner());
        app.writer = None;
        app.session = None;
        app.ready = false;
        app.focus_requested = false;
        app.epoch = app.epoch.wrapping_add(1);
        if let Some(view) = &mut app.view {
            view.status = "Plugin unavailable; waiting for restart".into();
        }
    }
    entry.feed_sub = None;
    entry.bridge = None;
    sync_provider_registry(state);
    let entry = state.plugins.get_mut(plugin).expect("looked up above");
    if entry.disabled {
        return if rows_cleared {
            PluginDamage::SidebarContent
        } else {
            PluginDamage::None
        };
    }
    match crate::plugins::restart_delay(entry.restarts) {
        Some(delay) => {
            entry.restarts += 1;
            tracing::warn!(
                target: "thegn::plugin",
                plugin = %plugin, code = ?code, restart = entry.restarts, delay_s = delay.as_secs(),
                "plugin exited; restarting"
            );
            if let Some(host) = host {
                if worker_start_failed {
                    host.retry_respawn_after_worker_start_failure(entry.plugin.clone(), delay);
                } else {
                    host.respawn(entry.plugin.clone(), delay);
                }
            }
        }
        None => {
            entry.disabled = true;
            if let Some(host) = host {
                host.set_disabled(plugin);
            }
            model.status = format!("plugin {plugin} keeps crashing — disabled until config reload");
        }
    }
    PluginDamage::Structural
}

/// Map a runtime error onto the wire vocabulary.
fn rpc_error_of(e: PluginApiError) -> RpcError {
    let code = match &e {
        PluginApiError::CapabilityDenied { .. } => RpcErrorCode::Denied,
        PluginApiError::UnsupportedExtensionPoint(_) | PluginApiError::UnknownExtensionPoint(_) => {
            RpcErrorCode::Invalid
        }
        PluginApiError::UndeclaredContribution(_)
        | PluginApiError::ContributionTypeMismatch { .. }
        | PluginApiError::ContributionChanged(_)
        | PluginApiError::QuotaExceeded { .. } => RpcErrorCode::Invalid,
        PluginApiError::UnsupportedIo(_) => RpcErrorCode::Unsupported,
        PluginApiError::IncompatibleApi { .. } => RpcErrorCode::Other,
    };
    RpcError::new(code, e.to_string())
}

/// Answer an id-bearing request through the entry's writer (one-shot plugins
/// have none; their replies are dropped with a debug note).
fn respond(entry: &PluginEntry, resp: RpcResponse) {
    match &entry.writer {
        // best-effort: a session mid-exit errors; the Exit event cleans up.
        Some(w) => {
            let _ = w.respond(&resp); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
        }
        None => tracing::debug!(
            target: "thegn::plugin",
            plugin = %entry.plugin.spec.manifest.id.as_str(), id = resp.id,
            "no session writer; response dropped"
        ),
    }
}

fn param_str(params: &serde_json::Value, key: &str) -> Option<String> {
    params.get(key)?.as_str().map(str::to_string)
}

/// Bound hostile plugin text before measuring it for the terminal. Controls
/// and bidi direction markers are removed, then the result is clipped by
/// display cells so wide characters cannot evade the visual cap.
fn sanitize_row_text(input: &str) -> String {
    let mut end = input.len().min(MAX_ROW_TEXT_BYTES);
    while !input.is_char_boundary(end) {
        end -= 1;
    }
    let filtered: String = input[..end]
        .chars()
        .filter(|c| !c.is_control() && !thegn_core::pipeline_report::is_format_control(*c))
        .collect();
    thegn_core::pipeline_report::display_clip(&filtered, MAX_ROW_TEXT_CELLS)
}

fn apply_row_update(
    state: &mut PluginsState,
    plugin: &str,
    params: &serde_json::Value,
) -> Result<bool, RpcError> {
    if params.get("app").is_some() {
        return Err(RpcError::new(
            RpcErrorCode::Invalid,
            "row updates cannot include an app view",
        ));
    }
    let surface = param_str(params, "surface")
        .ok_or_else(|| RpcError::new(RpcErrorCode::Invalid, "missing row-field surface"))?;
    let rows = params
        .get("rows")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| RpcError::new(RpcErrorCode::Invalid, "rows must be an array"))?;
    if rows.len() > MAX_ROW_UPDATES_PER_MESSAGE {
        return Err(RpcError::new(
            RpcErrorCode::RateLimited,
            format!("row update exceeds {MAX_ROW_UPDATES_PER_MESSAGE} rows"),
        ));
    }
    let updates: Vec<RowUpdate> = serde_json::from_value(serde_json::Value::Array(rows.clone()))
        .map_err(|error| RpcError::new(RpcErrorCode::Invalid, format!("bad rows: {error}")))?;
    let now = std::time::Instant::now();
    let mut values = RowFieldValues::new();
    for update in updates {
        if update.worktree.is_empty() || update.worktree.len() > MAX_ROW_WORKTREE_KEY_BYTES {
            return Err(RpcError::new(
                RpcErrorCode::Invalid,
                format!("row worktree key must be 1..={MAX_ROW_WORKTREE_KEY_BYTES} bytes"),
            ));
        }
        if let Some(ttl) = update.ttl_secs
            && !(1..=thegn_core::plugin_api::MAX_ROW_TTL_SECS).contains(&ttl)
        {
            return Err(RpcError::new(
                RpcErrorCode::Invalid,
                format!(
                    "row ttl_secs must be 1..={}",
                    thegn_core::plugin_api::MAX_ROW_TTL_SECS
                ),
            ));
        }
        let expires_at = update
            .ttl_secs
            .map(|ttl| now + std::time::Duration::from_secs(u64::from(ttl)));
        if values
            .insert(
                update.worktree.clone(),
                RowValue {
                    text: sanitize_row_text(&update.text),
                    role: update.role,
                    expires_at,
                    until_scan: update.until_scan,
                },
            )
            .is_some()
        {
            return Err(RpcError::new(
                RpcErrorCode::Invalid,
                "rows must contain one value per worktree",
            ));
        }
    }
    if values.len() > MAX_ROW_WORKTREES_PER_FIELD {
        return Err(RpcError::new(
            RpcErrorCode::RateLimited,
            format!("row field exceeds {MAX_ROW_WORKTREES_PER_FIELD} worktrees"),
        ));
    }

    let pid = PluginId::new(plugin);
    let entry = state
        .plugins
        .get_mut(plugin)
        .ok_or_else(|| RpcError::new(RpcErrorCode::Invalid, "unknown plugin"))?;
    if entry.plugin.spec.mode != PluginMode::Resident {
        return Err(RpcError::new(
            RpcErrorCode::Invalid,
            "row-field updates require a resident plugin",
        ));
    }
    if entry.session.is_none() {
        return Err(RpcError::new(
            RpcErrorCode::Other,
            "row-field updates require a live resident session",
        ));
    }
    let Some(contribution) = entry.contributions.iter().find(|contribution| {
        contribution.extension_point == ExtensionPoint::WorktreeField
            && contribution
                .surface
                .as_ref()
                .is_some_and(|owned| owned.as_str() == surface)
    }) else {
        return Err(RpcError::new(
            RpcErrorCode::Invalid,
            "row-field surface is not declared by this plugin",
        ));
    };
    let caps = serde_json::from_value::<WorktreeFieldCaps>(contribution.caps.clone()).map_err(
        |error| {
            RpcError::new(
                RpcErrorCode::Invalid,
                format!("invalid row-field caps: {error}"),
            )
        },
    )?;
    entry
        .runtime
        .authorize_row_field_update(pid, &SurfaceId::new(surface))
        .map_err(rpc_error_of)?;

    let key = (plugin.to_string(), caps.field);
    if !state.row_fields.contains_key(&key)
        && state
            .row_fields
            .keys()
            .filter(|(owner, _)| owner == plugin)
            .count()
            >= MAX_ROW_FIELDS_PER_PLUGIN
    {
        return Err(RpcError::new(
            RpcErrorCode::RateLimited,
            format!("plugin exceeds {MAX_ROW_FIELDS_PER_PLUGIN} row fields"),
        ));
    }
    // Damage compares display only: an identical re-push still stores the
    // fresh expiry metadata (a TTL refresh) without repainting.
    let changed = state
        .row_fields
        .get(&key)
        .map_or(!values.is_empty(), |old| !same_display_values(old, &values));
    if values.is_empty() {
        state.row_fields.remove(&key);
    } else {
        state.row_fields.insert(key, values);
    }
    Ok(changed)
}

fn parse_register_contribution(params: serde_json::Value) -> Result<Contribution, RpcError> {
    serde_json::from_value::<Contribution>(params)
        .map_err(|e| RpcError::new(RpcErrorCode::Invalid, format!("bad contribution: {e}")))
}

/// Apply one verb from a plugin. Lifecycle/contribution changes are structural;
/// view updates are classified once the entire drain has been coalesced.
#[cfg(test)]
fn apply_message(state: &mut PluginsState, plugin: &str, msg: RpcMessage) -> PluginDamage {
    apply_message_with(state, plugin, msg, &mut respond)
}

/// Apply one plugin verb with an explicit response sink, so a drain's responder sees
/// every answer (the production sink writes to the plugin's session).
fn apply_message_with(
    state: &mut PluginsState,
    plugin: &str,
    msg: RpcMessage,
    responder: &mut dyn FnMut(&PluginEntry, RpcResponse),
) -> PluginDamage {
    let Some(verb) = HostVerb::ALL
        .iter()
        .copied()
        .find(|v| v.method_name() == msg.method)
    else {
        tracing::debug!(target: "thegn::plugin", plugin = %plugin, method = %msg.method, "unknown method");
        if let (Some(id), Some(entry)) = (msg.id, state.plugins.get(plugin)) {
            responder(
                entry,
                RpcResponse::err(
                    id,
                    RpcError::new(
                        RpcErrorCode::Invalid,
                        format!("unknown method {}", msg.method),
                    ),
                ),
            );
        }
        return PluginDamage::None;
    };
    let Some(entry) = state.plugins.get(plugin) else {
        tracing::debug!(target: "thegn::plugin", plugin = %plugin, "message from unknown plugin");
        return PluginDamage::None;
    };
    if let Err(error) = host_verb_check(&entry.plugin.spec, verb) {
        tracing::debug!(target: "thegn::plugin", plugin = %plugin, verb = verb.method_name(), error = %error.message, "verb rejected by support contract");
        if let Some(id) = msg.id {
            responder(entry, RpcResponse::err(id, error));
        }
        return PluginDamage::None;
    }
    // host.call needs `&mut state` for the lazy dispatcher, so it is handled
    // before the per-entry borrow below.
    if verb == HostVerb::HostCall {
        return apply_host_call_with(state, plugin, msg, responder);
    }
    let pid = PluginId::new(plugin);
    if verb == HostVerb::Update && params_has_rows(&msg.params) {
        let id = msg.id;
        let changed = apply_row_update(state, plugin, &msg.params);
        let damage = match &changed {
            Ok(true) => PluginDamage::SidebarContent,
            Ok(false) | Err(_) => PluginDamage::None,
        };
        if let Some(id) = id {
            let entry = state
                .plugins
                .get(plugin)
                .expect("plugin existence checked before row update");
            let response = match changed {
                Ok(_) => RpcResponse::ok(id, serde_json::Value::Null),
                Err(error) => RpcResponse::err(id, error),
            };
            responder(entry, response);
        }
        return damage;
    }
    if verb == HostVerb::Update && params_has_app(&msg.params) {
        let navigation_epoch = state.navigation_epoch;
        let Some(entry) = state.plugins.get_mut(plugin) else {
            return PluginDamage::None;
        };
        let focus_ticket = msg
            .params
            .get("focus_ticket")
            .and_then(serde_json::Value::as_str)
            .and_then(|token| {
                entry
                    .focus_tickets
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .remove(token)
            });
        let id = msg.id;
        let result = (|| {
            if entry.plugin.spec.mode != PluginMode::Resident {
                return Err(RpcError::new(
                    RpcErrorCode::Invalid,
                    "app updates require a resident plugin",
                ));
            }
            if entry.session.is_none() {
                return Err(RpcError::new(
                    RpcErrorCode::Other,
                    "app updates require a live resident session",
                ));
            }
            let surface = param_str(&msg.params, "surface")
                .ok_or_else(|| RpcError::new(RpcErrorCode::Invalid, "missing app surface"))?;
            let Some(contribution) = entry.contributions.iter().find(|contribution| {
                contribution.extension_point == ExtensionPoint::AppTab
                    && contribution
                        .surface
                        .as_ref()
                        .is_some_and(|owned| owned.as_str() == surface)
            }) else {
                return Err(RpcError::new(
                    RpcErrorCode::Invalid,
                    "app surface is not declared by this plugin",
                ));
            };
            let Some(shared) = entry.apps.get(contribution.id.as_str()).cloned() else {
                return Err(RpcError::new(
                    RpcErrorCode::Invalid,
                    "app surface is unavailable",
                ));
            };
            let view = msg
                .params
                .get("app")
                .cloned()
                .ok_or_else(|| RpcError::new(RpcErrorCode::Invalid, "missing app view"))?;
            let view = serde_json::from_value::<thegn_core::plugin_app::AppView>(view)
                .map_err(|error| RpcError::new(RpcErrorCode::Invalid, error.to_string()))?;
            view.validate()
                .map_err(|error| RpcError::new(RpcErrorCode::Invalid, error))?;
            entry
                .runtime
                .authorize_app_update(pid.clone(), &SurfaceId::new(surface.clone()))
                .map_err(rpc_error_of)?;
            let mut app = shared.lock().unwrap_or_else(|error| error.into_inner());
            app.apply_view(view)
                .map_err(|error| RpcError::new(RpcErrorCode::Invalid, error))?;
            if msg.params.get("focus").and_then(serde_json::Value::as_bool) == Some(true)
                && let Some(ticket) = focus_ticket
                && ticket.surface == surface
                && Some(ticket.session) == entry.session
                && ticket.epoch == navigation_epoch
                && ticket.deadline > std::time::Instant::now()
            {
                app.focus_requested = true;
            }
            Ok(serde_json::Value::Null)
        })();
        if let Some(id) = id {
            let response = match result {
                Ok(value) => RpcResponse::ok(id, value),
                Err(error) => RpcResponse::err(id, error),
            };
            responder(entry, response);
        }
        return PluginDamage::None;
    }
    let entry = state
        .plugins
        .get_mut(plugin)
        .expect("plugin existence checked before verb dispatch");
    let params = msg.params;
    // The verb's effect, plus the value (if any) an id-bearing request gets
    // back. Invalid params short-circuit to an Invalid error response.
    let damage = PluginDamage::None;
    let outcome: Result<serde_json::Value, RpcError> = match verb {
        HostVerb::Register => parse_register_contribution(params).and_then(|c| {
            if let Err(error) = entry.runtime.register(pid.clone(), c.clone()) {
                tracing::debug!(
                    target: "thegn::plugin",
                    plugin = %plugin,
                    contribution = %c.id.as_str(),
                    error = %error,
                    "plugin contribution registration rejected"
                );
                return Err(rpc_error_of(error));
            }
            Ok(serde_json::Value::Null)
        }),
        HostVerb::Update => {
            let surface = param_str(&params, "surface");
            let view = params
                .get("view")
                .cloned()
                .map(serde_json::from_value::<View>);
            match (surface, view) {
                (Some(s), Some(Ok(v))) => entry
                    .runtime
                    .update(pid.clone(), SurfaceId::new(s), v)
                    .map_err(rpc_error_of)
                    .map(|_| serde_json::Value::Null),
                _ => Err(RpcError::new(
                    RpcErrorCode::Invalid,
                    "update params must be {\"surface\": \"…\", \"view\": {…}}",
                )),
            }
        }
        HostVerb::Invalidate => match param_str(&params, "surface") {
            Some(s) => entry
                .runtime
                .invalidate(pid.clone(), SurfaceId::new(s))
                .map_err(rpc_error_of)
                .map(|()| serde_json::Value::Null),
            None => Err(RpcError::new(RpcErrorCode::Invalid, "missing surface")),
        },
        HostVerb::Subscribe => {
            let kinds: Result<Vec<EventKind>, _> = params
                .get("events")
                .cloned()
                .map(serde_json::from_value)
                .unwrap_or_else(|| Ok(Vec::new()));
            match kinds {
                Ok(kinds) => {
                    let can_receive_scan = entry.contributions.iter().any(|contribution| {
                        contribution.extension_point == ExtensionPoint::WorktreeField
                            && serde_json::from_value::<WorktreeFieldCaps>(
                                contribution.caps.clone(),
                            )
                            .is_ok()
                    });
                    subscribe_kinds(&mut entry.runtime, pid, kinds, can_receive_scan)
                        .map(|()| serde_json::Value::Null)
                }
                Err(e) => Err(RpcError::new(
                    RpcErrorCode::Invalid,
                    format!("bad events list: {e}"),
                )),
            }
        }
        HostVerb::Emit => serde_json::from_value::<Event>(params)
            .map_err(|e| RpcError::new(RpcErrorCode::Invalid, format!("bad event: {e}")))
            .and_then(|ev| {
                entry
                    .runtime
                    .emit(pid.clone(), ev)
                    .map_err(rpc_error_of)
                    .map(|()| serde_json::Value::Null)
            }),
        HostVerb::Io => serde_json::from_value::<IoRequest>(params)
            .map_err(|e| RpcError::new(RpcErrorCode::Invalid, format!("bad io request: {e}")))
            .and_then(|req| {
                entry
                    .runtime
                    .io(pid.clone(), req)
                    .map_err(rpc_error_of)
                    .and_then(|res| {
                        serde_json::to_value(res)
                            .map_err(|e| RpcError::new(RpcErrorCode::Other, e.to_string()))
                    })
            }),
        HostVerb::Notify => serde_json::from_value::<Alert>(params)
            .map_err(|e| RpcError::new(RpcErrorCode::Invalid, format!("bad alert: {e}")))
            .and_then(|mut alert| {
                if alert.message.len() > MAX_ALERT_MESSAGE_BYTES {
                    let mut end = MAX_ALERT_MESSAGE_BYTES;
                    while !alert.message.is_char_boundary(end) {
                        end -= 1;
                    }
                    alert.message.truncate(end);
                }
                entry
                    .runtime
                    .notify(pid.clone(), alert.clone())
                    .map_err(rpc_error_of)?;
                // Route through the same inbox other producers use; the DB
                // write happens off-loop in `flush_alerts`.
                let queued = state
                    .pending_alerts
                    .iter()
                    .filter(|(queued_plugin, _)| queued_plugin == plugin)
                    .count();
                let cost = alert.source.len().saturating_add(alert.message.len());
                if queued < MAX_PENDING_ALERTS_PER_PLUGIN {
                    if state.pending_alert_bytes.saturating_add(cost) > MAX_PENDING_ALERT_BYTES {
                        *state
                            .pending_alert_byte_drops
                            .entry(plugin.to_string())
                            .or_default() += 1;
                    } else {
                        state.pending_alerts.push((plugin.to_string(), alert));
                        state.pending_alert_bytes = state.pending_alert_bytes.saturating_add(cost);
                    }
                } else {
                    *state
                        .pending_alert_drops
                        .entry(plugin.to_string())
                        .or_default() += 1;
                }
                Ok(serde_json::Value::Null)
            }),
        HostVerb::StateSet => {
            let key = param_str(&params, "key");
            let val = params
                .get("value")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            match key {
                Some(k) => entry
                    .runtime
                    .state_set(pid.clone(), &k, val)
                    .map_err(rpc_error_of)
                    .map(|()| serde_json::Value::Null),
                None => Err(RpcError::new(RpcErrorCode::Invalid, "missing key")),
            }
        }
        HostVerb::StateGet => match param_str(&params, "key") {
            Some(k) => entry
                .runtime
                .state_get(pid.clone(), &k)
                .map_err(rpc_error_of)
                .map(|v| v.unwrap_or(serde_json::Value::Null)),
            None => Err(RpcError::new(RpcErrorCode::Invalid, "missing key")),
        },
        HostVerb::HostValue => match param_str(&params, "key") {
            Some(k) => entry
                .runtime
                .host_value(pid.clone(), &k)
                .map_err(rpc_error_of)
                .map(|v| v.unwrap_or(serde_json::Value::Null)),
            None => Err(RpcError::new(RpcErrorCode::Invalid, "missing key")),
        },
        HostVerb::HostCall => unreachable!("handled above"),
    };
    if let Some(id) = msg.id {
        let resp = match outcome {
            Ok(v) => RpcResponse::ok(id, v),
            Err(e) => RpcResponse::err(id, e),
        };
        responder(entry, resp);
    } else if let Err(e) = outcome {
        tracing::debug!(target: "thegn::plugin", plugin = %plugin, verb = verb.method_name(), error = %e.message, "verb failed");
    }
    damage
}

fn params_has_app(params: &serde_json::Value) -> bool {
    params.get("app").is_some()
}

fn params_has_rows(params: &serde_json::Value) -> bool {
    params.get("rows").is_some()
}

fn subscribe_kinds(
    runtime: &mut PluginRuntime,
    plugin: PluginId,
    kinds: Vec<EventKind>,
    can_receive_scan: bool,
) -> Result<(), RpcError> {
    if kinds.is_empty() {
        return Err(RpcError::new(
            RpcErrorCode::Invalid,
            "subscribe requires at least one supported event",
        ));
    }
    if kinds.len() > MAX_SUBSCRIPTIONS_PER_PLUGIN {
        return Err(RpcError::new(
            RpcErrorCode::RateLimited,
            format!("subscription list exceeds {MAX_SUBSCRIPTIONS_PER_PLUGIN} events"),
        ));
    }
    for kind in &kinds {
        if kind != &EventKind::Custom(thegn_core::plugin_api::WORKTREE_SCANNED_EVENT.into()) {
            return Err(RpcError::new(
                RpcErrorCode::Unsupported,
                "subscribe only supports host event thegn.worktree_scanned",
            ));
        }
        if !can_receive_scan {
            return Err(RpcError::new(
                RpcErrorCode::Denied,
                "thegn.worktree_scanned requires an accepted WorktreeField contribution",
            ));
        }
    }
    for kind in kinds {
        if !runtime
            .subscriptions()
            .contains(&(plugin.clone(), kind.clone()))
            && runtime.subscriptions().len() >= MAX_SUBSCRIPTIONS_PER_PLUGIN
        {
            return Err(RpcError::new(
                RpcErrorCode::RateLimited,
                format!("plugin subscription limit is {MAX_SUBSCRIPTIONS_PER_PLUGIN}"),
            ));
        }
        runtime
            .subscribe(plugin.clone(), kind)
            .map_err(rpc_error_of)?;
    }
    Ok(())
}

/// `host.call`: scope-check on the loop, dispatch on the dispatcher thread,
/// answer directly through the plugin's writer.
#[cfg(test)]
fn apply_host_call(state: &mut PluginsState, plugin: &str, msg: RpcMessage) -> PluginDamage {
    apply_host_call_with(state, plugin, msg, &mut respond)
}

fn apply_host_call_with(
    state: &mut PluginsState,
    plugin: &str,
    msg: RpcMessage,
    responder: &mut dyn FnMut(&PluginEntry, RpcResponse),
) -> PluginDamage {
    let feed_admission = (param_str(&msg.params, "cap").as_deref() == Some("events.subscribe"))
        .then(|| feed_subscription_admission(state, plugin));
    let Some(entry) = state.plugins.get_mut(plugin) else {
        return PluginDamage::None;
    };
    let Some(id) = msg.id else {
        tracing::debug!(target: "thegn::plugin", plugin = %plugin, "host.call without id ignored");
        return PluginDamage::None;
    };
    let Some(writer) = entry.writer.clone() else {
        // One-shot plugins cannot receive replies — skip dispatch entirely.
        tracing::warn!(target: "thegn::plugin", plugin = %plugin, "host.call from a one-shot plugin skipped (no reply channel)");
        return PluginDamage::None;
    };
    let Some(cap) = param_str(&msg.params, "cap") else {
        responder(
            entry,
            RpcResponse::err(id, RpcError::new(RpcErrorCode::Invalid, "missing cap")),
        );
        return PluginDamage::None;
    };
    let params = msg
        .params
        .get("params")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    if let Err(e) = authorize_host_call(entry, &cap, &params) {
        tracing::debug!(target: "thegn::plugin", plugin = %plugin, cap = %cap, error = %e.message, "host.call denied");
        responder(entry, RpcResponse::err(id, e));
        return PluginDamage::None;
    }
    let audit = (entry.runtime.generation(), entry.runtime.last_audit_seq());
    let params = if cap == "hello" {
        let mut held = serde_json::Map::new();
        held.insert(
            HELLO_HELD_SCOPES_KEY.to_owned(),
            serde_json::Value::String(entry.plugin.spec.scope_set().to_csv()),
        );
        serde_json::Value::Object(held)
    } else {
        params
    };
    // The event feed is a stream, not a request/response: `events.subscribe`
    // registers a sink that forwards feed frames as `on_event`
    // notifications, and the host.call itself is acknowledged immediately.
    if cap == "events.subscribe" {
        match feed_admission.expect("events.subscribe admission was computed") {
            Ok(false) => responder(
                entry,
                RpcResponse::ok(id, serde_json::json!({ "subscribed": true })),
            ),
            Err(error) => responder(entry, RpcResponse::err(id, error)),
            Ok(true) => {
                let subscription = if claim_feed_subscription(entry) {
                    let sink = Box::new(move |payload: &serde_json::Value| {
                        writer
                            .notify(
                                thegn_core::plugin_api::PluginCallback::OnEvent,
                                serde_json::json!({
                                    "kind": EventKind::Custom("control.feed".into()),
                                    "payload": payload,
                                }),
                            )
                            .is_ok()
                    });
                    state.feed_hub.subscribe(sink)
                } else {
                    responder(
                        entry,
                        RpcResponse::ok(id, serde_json::json!({ "subscribed": true })),
                    );
                    return PluginDamage::None;
                };
                match subscription {
                    Ok(subscription) => {
                        entry.feed_sub = Some(subscription);
                        responder(
                            entry,
                            RpcResponse::ok(id, serde_json::json!({ "subscribed": true })),
                        );
                    }
                    Err(crate::plugins::feed_hub::SubscribeError::Full) => responder(
                        entry,
                        RpcResponse::err(
                            id,
                            RpcError::new(
                                RpcErrorCode::RateLimited,
                                format!("feed bridge limit is {MAX_FEED_BRIDGES}"),
                            ),
                        ),
                    ),
                    Err(crate::plugins::feed_hub::SubscribeError::Spawn(error)) => {
                        tracing::warn!(target: "thegn::plugin", plugin = %plugin, %error, "feed hub could not start");
                        responder(
                            entry,
                            RpcResponse::err(
                                id,
                                RpcError::new(
                                    RpcErrorCode::Other,
                                    "feed bridge could not be started",
                                ),
                            ),
                        );
                    }
                }
            }
        }
        return PluginDamage::None;
    }
    let dispatcher = state.dispatcher();
    dispatcher.dispatch_audited(plugin, writer, id, audit, cap, params);
    PluginDamage::None
}

/// Claim the per-session feed subscription slot, reclaiming a completed one.
fn claim_feed_subscription(entry: &mut PluginEntry) -> bool {
    if entry
        .feed_sub
        .as_ref()
        .is_some_and(|subscription| subscription.is_active())
    {
        return false;
    }
    entry.feed_sub = None;
    true
}

/// Count live subscriptions before taking a mutable plugin-entry borrow. A second
/// request for the same live entry is an idempotent acknowledgment.
fn feed_subscription_admission(state: &PluginsState, plugin: &str) -> Result<bool, RpcError> {
    let live = state.feed_hub.subscribers();
    if state.plugins.get(plugin).is_some_and(|entry| {
        entry
            .feed_sub
            .as_ref()
            .is_some_and(crate::plugins::feed_hub::FeedSubscription::is_active)
    }) {
        return Ok(false);
    }
    if live >= MAX_FEED_BRIDGES {
        return Err(RpcError::new(
            RpcErrorCode::RateLimited,
            format!("feed bridge limit is {MAX_FEED_BRIDGES}"),
        ));
    }
    Ok(true)
}

// ---------------------------------------------------------------------------
// host.call dispatcher
// ---------------------------------------------------------------------------

struct DispatchReq {
    plugin: String,
    reply: DispatchReply,
    id: u64,
    cap: String,
    /// Parameters for the capability (path placeholders + body/query), resolved
    /// against the `API_CALLS` route spine.
    params: serde_json::Value,
    audit: Option<AuditRef>,
    _permit: DispatchPermit,
}

/// Audit identity of one granted host.call: (runtime generation, audit sequence number).
type AuditRef = (u64, u64);

/// One finished host.call, journaled by the dispatcher thread and applied to the plugin's audit entry on the loop.
struct DispatchOutcome {
    plugin: String,
    audit: AuditRef,
    outcome: thegn_core::plugin_api::AuditOutcome,
}

/// Outcomes held between loop drains. Over it the NEW outcome is dropped (the entry keeps `outcome: None`): the journal never grows.
const MAX_PENDING_DISPATCH_OUTCOMES: usize = 256;

/// Push one outcome onto the journal when the call was audited and the journal has room.
fn journal_outcome(
    journal: &std::sync::Mutex<Vec<DispatchOutcome>>,
    plugin: &str,
    audit: Option<AuditRef>,
    outcome: thegn_core::plugin_api::AuditOutcome,
) {
    let Some(audit) = audit else { return };
    let mut journal = journal.lock().unwrap_or_else(|error| error.into_inner());
    if journal.len() < MAX_PENDING_DISPATCH_OUTCOMES {
        journal.push(DispatchOutcome {
            plugin: plugin.to_owned(),
            audit,
            outcome,
        });
    }
}

type DispatchRespond = dyn Fn(&RpcResponse) -> Result<(), SessionFailure> + Send;
type DispatchIsClosed = dyn Fn() -> bool + Send;

struct DispatchReply {
    respond: Box<DispatchRespond>,
    is_closed: Box<DispatchIsClosed>,
}

impl DispatchReply {
    fn writer(writer: SessionWriter) -> Self {
        let respond_writer = writer.clone();
        Self {
            respond: Box::new(move |response| respond_writer.respond(response)),
            is_closed: Box::new(move || writer.is_closed()),
        }
    }

    fn respond(&self, response: &RpcResponse) -> Result<(), SessionFailure> {
        (self.respond)(response)
    }

    fn is_closed(&self) -> bool {
        (self.is_closed)()
    }
}

struct DispatchPermit {
    plugin: String,
    load: Arc<std::sync::Mutex<DispatchLoad>>,
}

impl Drop for DispatchPermit {
    fn drop(&mut self) {
        let mut load = self.load.lock().unwrap_or_else(|error| error.into_inner());
        load.total = load.total.saturating_sub(1);
        if let Some(count) = load.per_plugin.get_mut(&self.plugin) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                load.per_plugin.remove(&self.plugin);
            }
        }
    }
}

fn acquire_dispatch_permit(
    load: &Arc<std::sync::Mutex<DispatchLoad>>,
    plugin: &str,
) -> Option<DispatchPermit> {
    let mut load_guard = load.lock().unwrap_or_else(|error| error.into_inner());
    let plugin_count = load_guard
        .per_plugin
        .get(plugin)
        .copied()
        .unwrap_or_default();
    if load_guard.total >= DISPATCH_QUEUE_CAPACITY
        || plugin_count >= MAX_DISPATCH_IN_FLIGHT_PER_PLUGIN
    {
        return None;
    }
    load_guard.total += 1;
    *load_guard.per_plugin.entry(plugin.to_owned()).or_default() += 1;
    Some(DispatchPermit {
        plugin: plugin.to_owned(),
        load: Arc::clone(load),
    })
}

#[derive(Default)]
struct DispatchLoad {
    total: usize,
    per_plugin: BTreeMap<String, usize>,
}

#[derive(Default)]
struct DispatchDiagnostics {
    rejected: usize,
    timed_out: usize,
    unavailable: usize,
    abandoned: usize,
    undelivered: usize,
}

#[derive(Default)]
struct DispatchDiagnosticsByPlugin(BTreeMap<String, DispatchDiagnostics>);

impl DispatchDiagnosticsByPlugin {
    fn record(&mut self, plugin: &str, update: impl FnOnce(&mut DispatchDiagnostics)) {
        update(self.0.entry(plugin.to_owned()).or_default());
    }

    fn take(&mut self) -> BTreeMap<String, DispatchDiagnostics> {
        std::mem::take(&mut self.0)
    }
}

/// One background thread owning a current-thread tokio runtime + the control
/// client, answering plugins directly through their [`SessionWriter`]s (never
/// re-entering the event loop). A worker panic can still drop already-queued
/// requests; subsequent requests observe a disconnected channel and get `Other`.
pub(crate) struct Dispatcher {
    tx: std::sync::mpsc::SyncSender<DispatchReq>,
    load: Arc<std::sync::Mutex<DispatchLoad>>,
    diagnostics: Arc<std::sync::Mutex<DispatchDiagnosticsByPlugin>>,
    outcomes: Arc<std::sync::Mutex<Vec<DispatchOutcome>>>,
}

impl Dispatcher {
    fn spawn(cfg: Arc<thegn_core::config::Config>) -> Self {
        Self::spawn_with(DISPATCH_DEADLINE, move |cap, params| {
            let cfg = Arc::clone(&cfg);
            Box::pin(async move { dispatch_one(&cfg, &cap, params).await })
        })
    }

    fn spawn_with(
        deadline: std::time::Duration,
        dispatch: impl Fn(String, serde_json::Value) -> DispatchFuture + Send + 'static,
    ) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<DispatchReq>(DISPATCH_QUEUE_CAPACITY);
        let load = Arc::new(std::sync::Mutex::new(DispatchLoad::default()));
        let diagnostics = Arc::new(std::sync::Mutex::new(DispatchDiagnosticsByPlugin::default()));
        let worker_diagnostics = Arc::clone(&diagnostics);
        let outcomes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let worker_outcomes = Arc::clone(&outcomes);
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(error) => {
                tracing::warn!(target: "thegn::plugin", error = %error, "dispatcher runtime failed");
                return Self {
                    tx,
                    load,
                    diagnostics,
                    outcomes,
                };
            }
        };
        let _thread = thegn_core::thread_name::spawn_named("thegn-plugdisp", move || {
            // Utility: plugin host.call round-trips back visible plugin content.
            crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
            while let Ok(req) = rx.recv() {
                let DispatchReq {
                    plugin,
                    reply,
                    id,
                    cap,
                    params,
                    audit,
                    _permit,
                } = req;
                if reply.is_closed() {
                    worker_diagnostics
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .record(&plugin, |counts| counts.abandoned += 1);
                    journal_outcome(
                        &worker_outcomes,
                        &plugin,
                        audit,
                        thegn_core::plugin_api::AuditOutcome::Abandoned,
                    );
                    drop(_permit);
                    continue;
                }
                // Timeout cancels this local future. Synchronous setup before its first
                // await may already have run, and a daemon mutation may have completed.
                let response = match rt
                    .block_on(async { tokio::time::timeout(deadline, dispatch(cap, params)).await })
                {
                    Ok(Ok(value)) => RpcResponse::ok(id, value),
                    Ok(Err(error)) => RpcResponse::err(id, error),
                    Err(_) => {
                        worker_diagnostics
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .record(&plugin, |counts| counts.timed_out += 1);
                        RpcResponse::err(
                            id,
                            RpcError::new(RpcErrorCode::Timeout, "host.call timed out"),
                        )
                    }
                };
                let outcome = match &response.error {
                    None => thegn_core::plugin_api::AuditOutcome::Succeeded,
                    Some(error) => thegn_core::plugin_api::AuditOutcome::Failed(error.code),
                };
                journal_outcome(&worker_outcomes, &plugin, audit, outcome);
                drop(_permit);
                // best-effort: the session may have died mid-dispatch.
                if let Err(error) = reply.respond(&response) {
                    let mut diagnostics = worker_diagnostics
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    match error {
                        SessionFailure::Full | SessionFailure::TooLarge => {
                            diagnostics.record(&plugin, |counts| counts.undelivered += 1);
                        }
                        SessionFailure::Closed => {
                            diagnostics.record(&plugin, |counts| counts.abandoned += 1);
                        }
                    }
                    tracing::debug!(target: "thegn::plugin", error = %error, "host.call response writer is gone");
                }
            }
        });
        Self {
            tx,
            load,
            diagnostics,
            outcomes,
        }
    }

    fn dispatch_audited(
        &self,
        plugin: &str,
        writer: SessionWriter,
        id: u64,
        audit: AuditRef,
        cap: String,
        params: serde_json::Value,
    ) {
        self.dispatch_inner(
            plugin,
            DispatchReply::writer(writer),
            id,
            Some(audit),
            cap,
            params,
        );
    }

    fn dispatch_inner(
        &self,
        plugin: &str,
        reply: DispatchReply,
        id: u64,
        audit: Option<AuditRef>,
        cap: String,
        params: serde_json::Value,
    ) {
        let Some(permit) = acquire_dispatch_permit(&self.load, plugin) else {
            self.record(plugin, |counts| counts.rejected += 1);
            self.journal(
                plugin,
                audit,
                thegn_core::plugin_api::AuditOutcome::Failed(RpcErrorCode::RateLimited),
            );
            self.answer_error(
                plugin,
                &reply,
                id,
                RpcErrorCode::RateLimited,
                "host.call dispatcher is full",
            );
            return;
        };
        let req = DispatchReq {
            plugin: plugin.to_owned(),
            reply,
            id,
            cap,
            params,
            audit,
            _permit: permit,
        };
        match self.tx.try_send(req) {
            Ok(()) => {}
            Err(std::sync::mpsc::TrySendError::Full(req)) => {
                self.record(&req.plugin, |counts| counts.rejected += 1);
                self.journal(
                    &req.plugin,
                    req.audit,
                    thegn_core::plugin_api::AuditOutcome::Failed(RpcErrorCode::RateLimited),
                );
                self.answer_error(
                    &req.plugin,
                    &req.reply,
                    req.id,
                    RpcErrorCode::RateLimited,
                    "host.call dispatcher is full",
                );
                drop(req);
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(req)) => {
                self.record(&req.plugin, |counts| counts.unavailable += 1);
                self.journal(
                    &req.plugin,
                    req.audit,
                    thegn_core::plugin_api::AuditOutcome::Failed(RpcErrorCode::Other),
                );
                self.answer_error(
                    &req.plugin,
                    &req.reply,
                    req.id,
                    RpcErrorCode::Other,
                    "host.call dispatcher stopped",
                );
                drop(req);
            }
        }
    }

    #[cfg(test)]
    fn dispatch_with_reply(
        &self,
        plugin: &str,
        reply: DispatchReply,
        id: u64,
        cap: String,
        params: serde_json::Value,
    ) {
        self.dispatch_inner(plugin, reply, id, None, cap, params);
    }

    fn journal(
        &self,
        plugin: &str,
        audit: Option<AuditRef>,
        outcome: thegn_core::plugin_api::AuditOutcome,
    ) {
        journal_outcome(&self.outcomes, plugin, audit, outcome);
    }

    fn record(&self, plugin: &str, update: impl FnOnce(&mut DispatchDiagnostics)) {
        self.diagnostics
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .record(plugin, update);
    }

    fn answer_error(
        &self,
        plugin: &str,
        reply: &DispatchReply,
        id: u64,
        code: RpcErrorCode,
        message: &str,
    ) {
        if let Err(error) = reply.respond(&RpcResponse::err(id, RpcError::new(code, message))) {
            match error {
                SessionFailure::Full | SessionFailure::TooLarge => {
                    self.record(plugin, |counts| counts.undelivered += 1);
                }
                SessionFailure::Closed => {
                    self.record(plugin, |counts| counts.abandoned += 1);
                }
            }
            tracing::debug!(target: "thegn::plugin", error = %error, "host.call rejection response writer is gone");
        }
    }

    fn in_flight(&self) -> BTreeMap<String, usize> {
        self.load
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .per_plugin
            .clone()
    }

    fn take_diagnostics(&self) -> BTreeMap<String, DispatchDiagnostics> {
        self.diagnostics
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
    }

    fn take_outcomes(&self) -> Vec<DispatchOutcome> {
        std::mem::take(
            &mut *self
                .outcomes
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }

    fn discard_outcomes_for_plugin(&self, plugin: &str) {
        self.outcomes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|outcome| outcome.plugin != plugin);
    }

    #[cfg(test)]
    fn disconnected() -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<DispatchReq>(DISPATCH_QUEUE_CAPACITY);
        drop(rx);
        Self {
            tx,
            load: Arc::new(std::sync::Mutex::new(DispatchLoad::default())),
            diagnostics: Arc::new(std::sync::Mutex::new(DispatchDiagnosticsByPlugin::default())),
            outcomes: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }
}

type DispatchFuture = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<serde_json::Value, RpcError>> + Send>,
>;

/// Run one dispatched capability against the pane daemon's control API,
/// generically: resolve `(method, path, body)` from the catalog + `API_CALLS`
/// route spine (the same one `thegn api call` uses) and perform it over the
/// control socket, reusing the CLI's discovery + client
/// (`cmd::session::connect`). No per-verb code — a newly routed catalog verb
/// is plugin-callable (scope-gated) the moment its route lands, unless the
/// catalog names a plugin exclusion for it.
async fn dispatch_one(
    cfg: &thegn_core::config::Config,
    cap: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, RpcError> {
    // `hello` answers the caller's grant, not the local-admin socket's.
    let (params, hello_held) = if cap == "hello" {
        let held = params
            .get(HELLO_HELD_SCOPES_KEY)
            .and_then(serde_json::Value::as_str)
            .map_or_else(
                thegn_core::control::ScopeSet::empty,
                thegn_core::control::ScopeSet::parse,
            );
        (serde_json::json!({}), Some(held))
    } else {
        (params, None)
    };
    let (method, path, body) = crate::cmd::api::resolve_call(cap, params)
        .map_err(|e| RpcError::new(RpcErrorCode::Invalid, e.to_string()))?;
    let client = crate::cmd::session::connect(cfg)
        .await
        .map_err(|e| RpcError::new(RpcErrorCode::Other, e.to_string()))?;
    let reply = client.call_raw(method, &path, body).await;
    let reply = reply.map(|reply| match hello_held {
        Some(held) => thegn_core::action_authz::clamp_hello_scopes(reply, held),
        None => reply,
    });
    reply.map_err(|e| {
        let code = e
            .downcast_ref::<thegn_svc::control::client::ControlRequestError>()
            .and_then(|request| request.code())
            .map_or(RpcErrorCode::Other, |code| match code {
                thegn_svc::control::ControlErrorCode::BadRequest => RpcErrorCode::Invalid,
                _ => RpcErrorCode::Other,
            });
        RpcError::new(code, e.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::app_tests::{stop_test_session, test_session};
    use super::*;
    use thegn_core::control::Scope;
    use thegn_core::plugin_api::{
        ApiVersion, CadenceHint, ContributionId, PluginManifest, Span, StyleRole,
    };

    #[test]
    fn alert_flush_submits_one_batch_per_drain_without_a_runtime() {
        let mut state = state_with(Vec::new());
        state.pending_alerts.extend([
            ("p".into(), Alert::new("source-a", "one")),
            ("q".into(), Alert::new("source-b", "two")),
            ("p".into(), Alert::new("source-c", "three")),
        ]);
        let mut captured = Vec::new();

        flush_alerts_with(&mut state, |batch| captured.push(batch));

        assert_eq!(captured.len(), 1, "one non-empty drain submits one job");
        let messages: Vec<_> = captured[0]
            .iter()
            .map(|(plugin, alert)| (plugin.as_str(), alert.message.as_str()))
            .collect();
        assert_eq!(messages, [("p", "one"), ("q", "two"), ("p", "three")]);
        assert!(state.pending_alerts.is_empty());
    }

    #[test]
    fn alert_flush_submits_nothing_without_alerts() {
        let mut state = state_with(Vec::new());
        let mut submitted = false;

        flush_alerts_with(&mut state, |_| submitted = true);

        assert!(!submitted, "an empty drain submits no writer job");
    }

    #[test]
    fn alert_flush_batch_writes_one_notification_per_alert() {
        use thegn_core::store::NotificationStore;

        let db = thegn_core::db::Db::open_memory().unwrap();
        persist_alert_batch(
            &db,
            vec![
                ("p".into(), Alert::new("p", "one")),
                ("q".into(), Alert::new("q", "two")),
            ],
        );

        let notifications = db.get_all_notifications(10).unwrap();
        let messages: Vec<_> = notifications
            .iter()
            .map(|notification| notification.message.as_str())
            .collect();
        assert_eq!(messages.len(), 2, "each alert writes one notification");
        assert!(messages.contains(&"p: one"));
        assert!(messages.contains(&"q: two"));
    }

    fn test_reply() -> (DispatchReply, std::sync::mpsc::Receiver<RpcResponse>) {
        let (tx, rx) = std::sync::mpsc::channel();
        (
            DispatchReply {
                respond: Box::new(move |response| {
                    tx.send(response.clone())
                        .map_err(|_| SessionFailure::Closed)
                }),
                is_closed: Box::new(|| false),
            },
            rx,
        )
    }

    fn never_dispatch(_: String, _: serde_json::Value) -> DispatchFuture {
        Box::pin(std::future::pending())
    }

    #[test]
    fn dispatcher_reuses_shared_config_after_first_host_call() {
        let mut state = PluginsState::new(thegn_core::config::Config::default());

        assert_eq!(Arc::strong_count(&state.cfg), 1);
        state.dispatcher();
        assert_eq!(Arc::strong_count(&state.cfg), 2);
        state.dispatcher();
        assert_eq!(Arc::strong_count(&state.cfg), 2);
    }

    #[test]
    fn apply_host_call_reuses_shared_config_for_multiple_calls() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let supervisor = thegn_svc::plugin::ResidentSupervisor::new(runtime.handle().clone());
        let executable = std::env::current_exe().expect("test executable");
        let args = vec![
            "--exact".to_owned(),
            "handlers::plugins::tests::resident_fixture_child".to_owned(),
        ];
        let mut env = BTreeMap::new();
        env.insert("THEGN_PLUGIN_TEST_HOLD".to_owned(), "1".to_owned());
        let session = thegn_svc::plugin::ResidentSession::spawn(
            &supervisor,
            "apply-host-call-config-test",
            &std::iter::once(executable.to_string_lossy().into_owned())
                .chain(args)
                .collect::<Vec<_>>(),
            &env,
            None,
            |_| {},
        )
        .expect("resident fixture starts");

        let mut state = state_with(vec![spec("p", Vec::new(), vec![Scope::Read, Scope::Git])]);
        state.plugins.get_mut("p").expect("plugin entry").writer = Some(session.writer());

        assert!(matches!(
            apply_host_call(
                &mut state,
                "p",
                RpcMessage {
                    id: Some(0),
                    method: "host.call".into(),
                    params: serde_json::json!({
                        "cap": "merge.add",
                        "params": { "worktree": "wt-a", "branch": "feature" }
                    }),
                },
            ),
            PluginDamage::None
        ));
        assert!(
            state.dispatcher.is_none(),
            "denied merge.add must not start the generic control dispatcher"
        );
        let audit = state.plugins["p"].runtime.audit_log().last().unwrap();
        assert_eq!(audit.decision, AuditDecision::Denied);
        assert_eq!(audit.target.as_deref(), Some("wt-a"));
        assert_eq!(audit.session, Some(1));

        for id in [1, 2] {
            assert!(matches!(
                apply_host_call(
                    &mut state,
                    "p",
                    RpcMessage {
                        id: Some(id),
                        method: "host.call".into(),
                        // The missing route placeholder makes dispatch fail before
                        // connecting to a daemon, while still exercising admission.
                        params: serde_json::json!({ "cap": "sessions.snapshot", "params": null }),
                    },
                ),
                PluginDamage::None
            ));
        }
        assert!(state.dispatcher.is_some());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let total = state
                .dispatcher
                .as_ref()
                .expect("host.call starts dispatcher")
                .load
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .total;
            if total == 0 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "dispatcher requests did not finish before shared-config assertion"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(Arc::strong_count(&state.cfg), 2);

        session.kill();
        let mut completion = session.completion();
        runtime.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while completion.borrow().is_none() {
                    completion.changed().await.expect("session completion");
                }
            })
            .await
            .expect("resident fixture terminates");
        });
    }

    #[test]
    fn resident_fixture_child() {
        if std::env::var_os("THEGN_PLUGIN_TEST_ECHO").is_some() {
            use std::io::{BufRead, Write};

            let stdin = std::io::stdin();
            let stdout = std::io::stdout();
            let mut stdout = stdout.lock();
            for line in stdin.lock().lines() {
                let Ok(line) = line else {
                    break;
                };
                if stdout.write_all(line.as_bytes()).is_err()
                    || stdout.write_all(b"\n").is_err()
                    || stdout.flush().is_err()
                {
                    break;
                }
            }
            return;
        }
        if std::env::var_os("THEGN_PLUGIN_TEST_HOLD").is_some() {
            loop {
                std::thread::park_timeout(std::time::Duration::from_secs(60));
            }
        }
    }

    #[test]
    fn dispatcher_thread_has_a_bounded_attribution_name() {
        let (name_tx, name_rx) = std::sync::mpsc::channel();
        let dispatcher = Dispatcher::spawn_with(std::time::Duration::from_secs(2), move |_, _| {
            let name = std::thread::current()
                .name()
                .map(str::to_owned)
                .expect("dispatcher thread has a name");
            name_tx.send(name).expect("test is listening");
            Box::pin(async { Ok(serde_json::Value::Null) })
        });

        let response = dispatch_request(&dispatcher, "plugin-a", 1)
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("dispatch response");
        assert!(response.error.is_none());
        assert_eq!(
            name_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("thread name"),
            "thegn-plugdisp"
        );
    }

    fn dispatch_request(
        dispatcher: &Dispatcher,
        plugin: &str,
        id: u64,
    ) -> std::sync::mpsc::Receiver<RpcResponse> {
        let (reply, response) = test_reply();
        dispatcher.dispatch_with_reply(
            plugin,
            reply,
            id,
            "test.cap".into(),
            serde_json::Value::Null,
        );
        response
    }

    #[test]
    fn dispatcher_admission_is_bounded_and_plugin_fair() {
        let load = Arc::new(std::sync::Mutex::new(DispatchLoad::default()));
        let mut plugin_a = (0..MAX_DISPATCH_IN_FLIGHT_PER_PLUGIN)
            .map(|_| acquire_dispatch_permit(&load, "plugin-a").expect("within per-plugin cap"))
            .collect::<Vec<_>>();

        assert!(acquire_dispatch_permit(&load, "plugin-a").is_none());
        let plugin_b = acquire_dispatch_permit(&load, "plugin-b");
        assert!(
            plugin_b.is_some(),
            "plugin A cannot consume plugin B's limit"
        );

        drop(plugin_a.pop());
        assert!(acquire_dispatch_permit(&load, "plugin-a").is_some());
        drop(plugin_a);
        drop(plugin_b);
        let load = load.lock().unwrap_or_else(|error| error.into_inner());
        assert_eq!(load.total, 0);
        assert!(load.per_plugin.is_empty());
    }

    #[test]
    fn dispatcher_global_admission_is_bounded() {
        let load = Arc::new(std::sync::Mutex::new(DispatchLoad::default()));
        let permits = (0..DISPATCH_QUEUE_CAPACITY)
            .map(|index| acquire_dispatch_permit(&load, &format!("plugin-{index}")))
            .collect::<Option<Vec<_>>>()
            .expect("global capacity is available");

        assert!(acquire_dispatch_permit(&load, "another-plugin").is_none());
        drop(permits);
        assert!(acquire_dispatch_permit(&load, "another-plugin").is_some());
    }

    #[test]
    fn dispatcher_diagnostics_are_taken_once_per_drain() {
        let mut diagnostics = DispatchDiagnosticsByPlugin::default();
        diagnostics.record("plugin-a", |counts| counts.rejected += 2);
        diagnostics.record("plugin-a", |counts| counts.timed_out += 1);

        let drained = diagnostics.take();
        let counts = drained.get("plugin-a").expect("recorded plugin");
        assert_eq!(counts.rejected, 2);
        assert_eq!(counts.timed_out, 1);
        assert!(diagnostics.take().is_empty());
    }

    #[test]
    fn dispatcher_replies_rate_limited_and_admits_other_plugins() {
        let (release, waiting) = tokio::sync::watch::channel(false);
        let dispatcher = Dispatcher::spawn_with(std::time::Duration::from_secs(10), move |_, _| {
            let mut waiting = waiting.clone();
            Box::pin(async move {
                waiting
                    .changed()
                    .await
                    .map_err(|error| RpcError::new(RpcErrorCode::Other, error.to_string()))?;
                Ok(serde_json::Value::Null)
            })
        });
        let in_flight = (0..MAX_DISPATCH_IN_FLIGHT_PER_PLUGIN)
            .map(|id| dispatch_request(&dispatcher, "plugin-a", id as u64))
            .collect::<Vec<_>>();

        let rejected = dispatch_request(&dispatcher, "plugin-a", 99);
        let response = rejected
            .recv_timeout(std::time::Duration::from_millis(500))
            .expect("rate limit response is immediate");
        assert_eq!(
            response.error.expect("error response").code,
            RpcErrorCode::RateLimited
        );
        let admitted_b = dispatch_request(&dispatcher, "plugin-b", 100);
        assert!(
            dispatcher
                .load
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .per_plugin
                .contains_key("plugin-b")
        );

        // Exercise the actual dispatch rejection path twice, then prove diagnostics flush once.
        let rejected_again = dispatch_request(&dispatcher, "plugin-a", 101);
        assert_eq!(
            rejected_again
                .recv_timeout(std::time::Duration::from_millis(500))
                .expect("second rejection")
                .error
                .expect("error response")
                .code,
            RpcErrorCode::RateLimited
        );
        let counts = dispatcher.take_diagnostics();
        assert_eq!(
            counts.get("plugin-a").expect("plugin diagnostics").rejected,
            2
        );
        assert!(dispatcher.take_diagnostics().is_empty());

        release.send(true).expect("workers are waiting");
        for response in in_flight.iter().chain(std::iter::once(&admitted_b)) {
            response
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("released dispatch completes");
        }
        assert_eq!(
            dispatcher
                .load
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .total,
            0
        );
    }

    #[test]
    fn dispatcher_timeout_replies_and_releases_permit() {
        let dispatcher =
            Dispatcher::spawn_with(std::time::Duration::from_millis(50), never_dispatch);
        let response = dispatch_request(&dispatcher, "plugin-a", 1)
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("timeout response");
        assert_eq!(
            response.error.expect("error response").code,
            RpcErrorCode::Timeout
        );
        assert_eq!(
            dispatcher
                .load
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .total,
            0
        );
    }

    #[test]
    fn disconnected_dispatcher_answers_other() {
        let dispatcher = Dispatcher::disconnected();
        let response = dispatch_request(&dispatcher, "plugin-a", 1)
            .recv_timeout(std::time::Duration::from_millis(500))
            .expect("disconnected response");
        assert_eq!(
            response.error.expect("error response").code,
            RpcErrorCode::Other
        );
    }

    #[test]
    fn plugin_counters_flush_publishes_cumulative_dispatch_totals() {
        let _guard = crate::plugin_stats::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut state = state_with(vec![seg_spec("cnt-a")]);
        state.dispatcher = Some(Dispatcher::disconnected());

        for (id, expected) in [(1_u64, 1_u64), (2, 2), (3, 3)] {
            dispatch_request(state.dispatcher.as_ref().unwrap(), "cnt-a", id)
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("disconnected dispatcher response");
            flush_alerts_with(&mut state, |_| {});
            let rows = crate::plugin_stats::snapshot();
            assert_eq!(
                rows.iter()
                    .find(|row| row.plugin == "cnt-a")
                    .map(|row| row.lost),
                Some(expected)
            );
        }

        crate::plugin_stats::publish(Vec::new());
    }

    #[test]
    fn plugin_counters_flush_publishes_inbox_pressure() {
        let _guard = crate::plugin_stats::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut state = state_with(vec![seg_spec("cnt-b")]);
        let inbox = Arc::new(PluginInbox::default());
        state.inbox = Some(Arc::clone(&inbox));
        for _ in 0..crate::plugins::inbox::MAX_QUEUED_EVENTS_PER_PLUGIN {
            inbox.push(
                "cnt-b".into(),
                1,
                SessionEvent::Message(msg("emit", serde_json::json!({}))),
            );
        }
        assert_eq!(
            inbox.push(
                "cnt-b".into(),
                1,
                SessionEvent::Message(RpcMessage {
                    id: Some(1),
                    method: "io".into(),
                    params: serde_json::json!({}),
                }),
            ),
            crate::plugins::inbox::PushOutcome::Rejected
        );

        flush_alerts_with(&mut state, |_| {});
        let rows = crate::plugin_stats::snapshot();
        assert!(
            rows.iter()
                .find(|row| row.plugin == "cnt-b")
                .is_some_and(|row| row.queue_drops >= 1)
        );
        crate::plugin_stats::publish(Vec::new());
    }

    #[test]
    fn plugin_counters_drop_a_plugin_that_left_the_set() {
        let _guard = crate::plugin_stats::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut state = state_with(vec![seg_spec("cnt-c")]);
        state.dispatcher = Some(Dispatcher::disconnected());
        dispatch_request(state.dispatcher.as_ref().unwrap(), "cnt-c", 1)
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("disconnected dispatcher response");
        flush_alerts_with(&mut state, |_| {});
        assert!(
            crate::plugin_stats::snapshot()
                .iter()
                .any(|row| row.plugin == "cnt-c")
        );

        state.plugins.remove("cnt-c");
        flush_alerts_with(&mut state, |_| {});
        assert!(
            !crate::plugin_stats::snapshot()
                .iter()
                .any(|row| row.plugin == "cnt-c")
        );
        crate::plugin_stats::publish(Vec::new());
    }

    #[test]
    fn plugin_counters_flush_publishes_and_prunes_scheduler_counts() {
        let _guard = crate::plugin_stats::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut state = state_with(vec![seg_spec("cnt-sched")]);
        crate::plugin_stats::record_sched("cnt-sched", 3, 2);

        flush_alerts_with(&mut state, |_| {});
        assert!(
            crate::plugin_stats::snapshot()
                .iter()
                .any(|row| row.plugin == "cnt-sched"
                    && row.sched_skipped == 3
                    && row.sched_overloaded == 2)
        );

        state.plugins.remove("cnt-sched");
        flush_alerts_with(&mut state, |_| {});
        assert_eq!(crate::plugin_stats::sched_counts("cnt-sched"), None);
        assert!(
            !crate::plugin_stats::snapshot()
                .iter()
                .any(|row| row.plugin == "cnt-sched")
        );
        crate::plugin_stats::publish(Vec::new());
    }

    #[test]
    fn plugin_counters_flush_publishes_bridge_stats() {
        let _guard = crate::plugin_stats::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut state = state_with(vec![seg_spec("cnt-d")]);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let supervisor = thegn_svc::plugin::ResidentSupervisor::new(runtime.handle().clone());
        let session = thegn_svc::plugin::ResidentSession::spawn(
            &supervisor,
            "fixture",
            &["sh".into(), "-c".into(), "cat >/dev/null".into()],
            &Default::default(),
            None,
            |_| {},
        )
        .unwrap();
        let writer = session.writer();
        session.kill();
        assert!(
            runtime
                .block_on(supervisor.shutdown_until(
                    tokio::time::Instant::now() + std::time::Duration::from_secs(3)
                ))
                .is_settled()
        );
        let bridge =
            thegn_svc::plugin::ProviderBridge::new(writer, std::time::Duration::from_millis(50));
        assert!(
            bridge
                .resolve(RpcResponse::ok(424242, serde_json::Value::Null))
                .is_some()
        );
        state.plugins.get_mut("cnt-d").unwrap().bridge = Some(bridge);

        flush_alerts_with(&mut state, |_| {});
        assert!(
            crate::plugin_stats::snapshot()
                .iter()
                .any(|row| row.plugin == "cnt-d" && row.bridge.late_replies == 1)
        );
        crate::plugin_stats::publish(Vec::new());
    }

    #[test]
    fn dispatcher_skips_closed_sessions_and_counts_undelivered_replies() {
        let called = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dispatch_called = Arc::clone(&called);
        let (completed, completion) = std::sync::mpsc::channel();
        let dispatcher = Dispatcher::spawn_with(std::time::Duration::from_secs(2), move |_, _| {
            dispatch_called.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let completed = completed.clone();
            Box::pin(async move {
                completed.send(()).expect("test is listening");
                Ok(serde_json::Value::Null)
            })
        });
        let closed = DispatchReply {
            respond: Box::new(|_| Err(SessionFailure::Closed)),
            is_closed: Box::new(|| true),
        };
        dispatcher.dispatch_with_reply(
            "plugin-a",
            closed,
            1,
            "test.cap".into(),
            serde_json::Value::Null,
        );
        let (replied, response) = std::sync::mpsc::channel();
        let reply = DispatchReply {
            respond: Box::new(move |_| {
                replied.send(()).expect("test is listening");
                Err(SessionFailure::Full)
            }),
            is_closed: Box::new(|| false),
        };
        dispatcher.dispatch_with_reply(
            "plugin-b",
            reply,
            2,
            "test.cap".into(),
            serde_json::Value::Null,
        );
        completion
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("later request passes the abandoned one");
        response
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("later dispatch reaches reply sink");
        dispatch_request(&dispatcher, "plugin-c", 3)
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("FIFO barrier completes after diagnostics update");
        assert_eq!(called.load(std::sync::atomic::Ordering::SeqCst), 2);
        let diagnostics = dispatcher.take_diagnostics();
        assert_eq!(
            diagnostics
                .get("plugin-a")
                .expect("abandoned count")
                .abandoned,
            1
        );
        assert_eq!(
            diagnostics
                .get("plugin-b")
                .expect("undelivered count")
                .undelivered,
            1
        );
        assert_eq!(
            dispatcher
                .load
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .total,
            0
        );
    }

    #[test]
    fn host_call_outcome_journal_records_success_error_timeout_and_unavailable() {
        let success = Dispatcher::spawn_with(std::time::Duration::from_secs(2), |_, _| {
            Box::pin(async { Ok::<_, RpcError>(serde_json::Value::Null) })
        });
        let (reply, response) = test_reply();
        success.dispatch_inner(
            "plugin-a",
            reply,
            1,
            Some((0, 7)),
            "test.cap".into(),
            serde_json::Value::Null,
        );
        response
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("success reply");
        let outcomes = success.take_outcomes();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].plugin, "plugin-a");
        assert_eq!(outcomes[0].audit, (0, 7));
        assert_eq!(
            outcomes[0].outcome,
            thegn_core::plugin_api::AuditOutcome::Succeeded
        );

        let failure = Dispatcher::spawn_with(std::time::Duration::from_secs(2), |_, _| {
            Box::pin(async {
                Err::<serde_json::Value, RpcError>(RpcError::new(RpcErrorCode::NotFound, "x"))
            })
        });
        let (reply, response) = test_reply();
        failure.dispatch_inner(
            "plugin-a",
            reply,
            1,
            Some((0, 7)),
            "test.cap".into(),
            serde_json::Value::Null,
        );
        response
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("error reply");
        assert_eq!(
            failure.take_outcomes()[0].outcome,
            thegn_core::plugin_api::AuditOutcome::Failed(RpcErrorCode::NotFound)
        );

        let timeout = Dispatcher::spawn_with(std::time::Duration::from_millis(50), never_dispatch);
        let (reply, response) = test_reply();
        timeout.dispatch_inner(
            "plugin-a",
            reply,
            1,
            Some((0, 7)),
            "test.cap".into(),
            serde_json::Value::Null,
        );
        response
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("timeout reply");
        assert_eq!(
            timeout.take_outcomes()[0].outcome,
            thegn_core::plugin_api::AuditOutcome::Failed(RpcErrorCode::Timeout)
        );

        let unavailable = Dispatcher::disconnected();
        let (reply, response) = test_reply();
        unavailable.dispatch_inner(
            "plugin-a",
            reply,
            1,
            Some((0, 7)),
            "test.cap".into(),
            serde_json::Value::Null,
        );
        response
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("unavailable reply");
        assert_eq!(
            unavailable.take_outcomes()[0].outcome,
            thegn_core::plugin_api::AuditOutcome::Failed(RpcErrorCode::Other)
        );
    }

    #[test]
    fn host_call_outcome_journal_records_abandoned_and_skips_unaudited_calls() {
        let dispatcher = Dispatcher::spawn_with(std::time::Duration::from_secs(2), |_, _| {
            Box::pin(async { Ok::<_, RpcError>(serde_json::Value::Null) })
        });
        let closed = DispatchReply {
            respond: Box::new(|_| Err(SessionFailure::Closed)),
            is_closed: Box::new(|| true),
        };
        dispatcher.dispatch_inner(
            "plugin-a",
            closed,
            1,
            Some((0, 8)),
            "test.cap".into(),
            serde_json::Value::Null,
        );
        dispatch_request(&dispatcher, "plugin-c", 3)
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("FIFO barrier completes after abandoned request");
        let outcomes = dispatcher.take_outcomes();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].plugin, "plugin-a");
        assert_eq!(outcomes[0].audit, (0, 8));
        assert_eq!(
            outcomes[0].outcome,
            thegn_core::plugin_api::AuditOutcome::Abandoned
        );
    }

    #[test]
    fn host_call_outcome_journal_is_bounded() {
        let outcomes = std::sync::Mutex::new(Vec::new());
        for seq in 0..(MAX_PENDING_DISPATCH_OUTCOMES + 44) as u64 {
            journal_outcome(
                &outcomes,
                "p",
                Some((0, seq)),
                thegn_core::plugin_api::AuditOutcome::Succeeded,
            );
        }
        {
            let outcomes = outcomes.lock().unwrap_or_else(|error| error.into_inner());
            assert_eq!(outcomes.len(), MAX_PENDING_DISPATCH_OUTCOMES);
            assert_eq!(outcomes[0].audit, (0, 0));
        }
        journal_outcome(
            &outcomes,
            "p",
            None,
            thegn_core::plugin_api::AuditOutcome::Succeeded,
        );
        assert_eq!(
            outcomes
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .len(),
            MAX_PENDING_DISPATCH_OUTCOMES
        );
    }

    #[test]
    fn host_call_outcome_is_applied_to_the_audit_entry_on_flush() {
        let mut state = state_with(vec![seg_spec("p")]);
        state.dispatcher = Some(Dispatcher::disconnected());
        let (audit, seq) = {
            let runtime = &mut state.plugins.get_mut("p").unwrap().runtime;
            runtime.record_host_call_decision(
                PluginId::new("p"),
                "sessions.list",
                AuditDecision::Granted,
                None,
            );
            (runtime.generation(), runtime.last_audit_seq())
        };
        state
            .dispatcher
            .as_ref()
            .unwrap()
            .outcomes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(DispatchOutcome {
                plugin: "p".into(),
                audit: (audit, seq),
                outcome: thegn_core::plugin_api::AuditOutcome::Failed(RpcErrorCode::Timeout),
            });
        flush_alerts_with(&mut state, |_| {});
        assert_eq!(
            state.plugins.get("p").unwrap().runtime.audit_log()[0].outcome,
            Some(thegn_core::plugin_api::AuditOutcome::Failed(
                RpcErrorCode::Timeout
            ))
        );
        assert!(
            state
                .dispatcher
                .as_ref()
                .unwrap()
                .take_outcomes()
                .is_empty()
        );

        state
            .dispatcher
            .as_ref()
            .unwrap()
            .outcomes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(DispatchOutcome {
                plugin: "ghost".into(),
                audit: (audit, seq),
                outcome: thegn_core::plugin_api::AuditOutcome::Succeeded,
            });
        flush_alerts_with(&mut state, |_| {});
        assert!(
            state
                .dispatcher
                .as_ref()
                .unwrap()
                .take_outcomes()
                .is_empty()
        );
    }

    #[test]
    fn host_call_outcome_from_replaced_entry_does_not_touch_new_runtime() {
        let mut state = state_with(vec![seg_spec("p")]);
        state.dispatcher = Some(Dispatcher::disconnected());
        let (generation, seq) = {
            let runtime = &mut state.plugins.get_mut("p").unwrap().runtime;
            runtime.record_host_call_decision(
                PluginId::new("p"),
                "sessions.list",
                AuditDecision::Granted,
                None,
            );
            (runtime.generation(), runtime.last_audit_seq())
        };
        state
            .dispatcher
            .as_ref()
            .unwrap()
            .outcomes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(DispatchOutcome {
                plugin: "p".into(),
                audit: (generation, seq),
                outcome: thegn_core::plugin_api::AuditOutcome::Succeeded,
            });

        let mut model = FrameModel::default();
        drain_one(
            &mut state,
            &mut model,
            PluginMsg::Loaded(vec![loaded_state(seg_spec("p"))]),
        );
        let replacement = &mut state.plugins.get_mut("p").unwrap().runtime;
        replacement.record_host_call_decision(
            PluginId::new("p"),
            "sessions.list",
            AuditDecision::Granted,
            None,
        );
        assert_eq!(replacement.audit_log()[0].outcome, None);

        flush_alerts_with(&mut state, |_| {});

        assert_eq!(
            state.plugins.get("p").unwrap().runtime.audit_log()[0].outcome,
            None,
            "a pending outcome from the replaced runtime must not annotate a reused sequence"
        );
    }

    pub(super) fn contribution(
        id: &str,
        ep: ExtensionPoint,
        surface: &str,
        label: &str,
    ) -> Contribution {
        Contribution {
            id: ContributionId::new(id),
            extension_point: ep,
            label: label.into(),
            surface: Some(SurfaceId::new(surface)),
            cadence: CadenceHint::OnDemand,
            metadata: Default::default(),
            caps: serde_json::Value::Null,
            chord: None,
        }
    }

    pub(super) fn spec(
        id: &str,
        contributions: Vec<Contribution>,
        scopes: Vec<Scope>,
    ) -> PluginSpec {
        let mut capabilities = contributions
            .iter()
            .filter_map(|contribution| {
                thegn_svc::plugin::loader::host_contract()
                    .support_for(&contribution.extension_point)
                    .and_then(|row| row.required_capability)
                    .and_then(Capability::parse)
            })
            .collect::<Vec<_>>();
        // Declare the plugin-reachable control rows the scopes allow, within
        // the manifest quota a real plugin is held to: `merge.add` first (a
        // plugin exclusion, declared to exercise its dedicated denial), then
        // rows whose scope is granted exactly, then rows a wider scope implies.
        let mut control: Vec<_> = thegn_core::capability::CATALOG
            .iter()
            .filter(|row| {
                row.surfaces()
                    .contains(thegn_core::capability::Surface::Plugin)
                    || row.verb == thegn_core::control::Verb::MergeAdd
            })
            .filter(|row| {
                thegn_core::control::ScopeSet::of(&scopes)
                    .allows(thegn_core::control::required_scope(row.verb))
            })
            .collect();
        control.sort_by_key(|row| {
            (
                row.verb != thegn_core::control::Verb::MergeAdd,
                !scopes.contains(&thegn_core::control::required_scope(row.verb)),
                row.id.as_str(),
            )
        });
        control.truncate(
            thegn_core::plugin_api::MAX_MANIFEST_CAPABILITIES.saturating_sub(capabilities.len()),
        );
        capabilities.extend(
            control
                .into_iter()
                .filter_map(|row| Capability::parse(&format!("control:{}", row.id))),
        );
        capabilities.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        capabilities.dedup();
        PluginSpec {
            manifest: PluginManifest {
                id: PluginId::new(id),
                name: id.into(),
                version: "1".into(),
                api: ApiVersion::new(0, 2, 0),
                capabilities,
                contributions,
            },
            command: vec!["true".into()],
            cwd: String::new(),
            env: Default::default(),
            timeout_secs: 5,
            scopes,
            mode: PluginMode::Resident,
            enabled: true,
            background: false,
            trusted_native: false,
        }
    }

    pub(super) fn loaded_state(spec: PluginSpec) -> LoadedState {
        let negotiated = thegn_svc::plugin::loader::negotiate(&spec).expect("negotiates");
        LoadedState {
            plugin: LoadedPlugin {
                spec,
                dir: None,
                trusted_native_ignored: false,
            },
            negotiated,
            writer: None,
            session: None,
        }
    }

    pub(super) fn state_with(specs: Vec<PluginSpec>) -> PluginsState {
        let mut state = PluginsState::new(thegn_core::config::Config::default());
        state.loading = false;
        for s in specs {
            let id = s.manifest.id.as_str().to_string();
            let (mut entry, _) = build_entry(loaded_state(s));
            // Test fixtures model an already-live resident without spawning a process.
            entry.session = (entry.plugin.spec.mode == PluginMode::Resident).then_some(1);
            for app in entry.apps.values() {
                app.lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .session = entry.session;
            }
            state.plugins.insert(id, entry);
        }
        state
    }

    fn seg_spec(id: &str) -> PluginSpec {
        spec(
            id,
            vec![contribution(
                "seg",
                ExtensionPoint::StatusBarSegment,
                &format!("{id}/seg"),
                &format!("{id} label"),
            )],
            Vec::new(),
        )
    }

    fn row_spec(id: &str, field: &str) -> PluginSpec {
        let mut plugin = spec(
            id,
            vec![contribution(
                "row",
                ExtensionPoint::WorktreeField,
                &format!("{id}/row"),
                "Row",
            )],
            Vec::new(),
        );
        plugin.manifest.api = API_VERSION;
        plugin.manifest.contributions[0].caps = serde_json::json!({
            "field": field,
            "slot": "detail"
        });
        plugin
    }

    type TestFeedSenders =
        Arc<Mutex<Vec<tokio::sync::mpsc::Sender<thegn_core::control_wire::EventFrame>>>>;

    fn feed_test_source() -> (crate::plugins::feed_hub::FeedSource, TestFeedSenders) {
        let senders = Arc::new(Mutex::new(Vec::new()));
        let source_senders = Arc::clone(&senders);
        let source: crate::plugins::feed_hub::FeedSource = Arc::new(move || {
            let (tx, frames) = tokio::sync::mpsc::channel(16);
            source_senders
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(tx);
            Box::pin(async move { Some(crate::plugins::feed_hub::Feed::new(frames, ())) })
        });
        (source, senders)
    }

    fn wait_for_feed_unsubscribe(state: &PluginsState) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while state.feed_hub.subscribers() != 0 && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(
            state.feed_hub.subscribers(),
            0,
            "feed sink removed within five seconds"
        );
    }

    #[test]
    fn feed_sub_claim_is_limited_to_one_per_entry() {
        let (mut entry, _) = build_entry(loaded_state(seg_spec("p")));
        let (source, _senders) = feed_test_source();
        let mut hub = crate::plugins::feed_hub::FeedHub::new(source);
        entry.feed_sub = Some(hub.subscribe(Box::new(|_| true)).unwrap());
        assert!(!claim_feed_subscription(&mut entry));
        drop(entry.feed_sub.take());
        assert!(claim_feed_subscription(&mut entry));
    }

    #[test]
    fn feed_sub_drop_deactivates_and_unsubscribes() {
        let mut state = state_with(vec![seg_spec("p")]);
        let (source, _senders) = feed_test_source();
        state.feed_hub = crate::plugins::feed_hub::FeedHub::new(source);
        let subscription = state.feed_hub.subscribe(Box::new(|_| true)).unwrap();
        assert!(subscription.is_active());
        let active = subscription.active_handle();
        state.plugins.get_mut("p").unwrap().feed_sub = Some(subscription);
        let subscription = state.plugins.get_mut("p").unwrap().feed_sub.take().unwrap();
        drop(subscription);
        assert!(!active.load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(
            state.feed_hub.subscribers(),
            0,
            "drop removes admission immediately"
        );
        wait_for_feed_unsubscribe(&state);
    }

    fn subscription_active_from_state(state: &PluginsState) -> bool {
        state.plugins["p"]
            .feed_sub
            .as_ref()
            .is_some_and(crate::plugins::feed_hub::FeedSubscription::is_active)
    }

    #[test]
    fn feed_sub_admission_enforces_global_cap_and_same_plugin_idempotence() {
        let mut state = state_with(
            (0..=MAX_FEED_BRIDGES)
                .map(|i| seg_spec(&format!("p{i}")))
                .collect(),
        );
        let (source, _senders) = feed_test_source();
        state.feed_hub = crate::plugins::feed_hub::FeedHub::new(source);
        for i in 0..MAX_FEED_BRIDGES {
            let subscription = state.feed_hub.subscribe(Box::new(|_| true)).unwrap();
            state.plugins.get_mut(&format!("p{i}")).unwrap().feed_sub = Some(subscription);
        }
        assert!(!feed_subscription_admission(&state, "p0").unwrap());
        assert_eq!(
            feed_subscription_admission(&state, &format!("p{MAX_FEED_BRIDGES}"))
                .unwrap_err()
                .code,
            RpcErrorCode::RateLimited
        );
    }

    #[test]
    fn feed_sub_cycles_never_leave_an_active_subscription() {
        // Each cycle owns one subscription and one source sender; feed-close
        // drops that sender, while crash/reload drop the RAII subscription.
        let mut state = state_with(vec![seg_spec("p")]);
        let (source, senders) = feed_test_source();
        state.feed_hub = crate::plugins::feed_hub::FeedHub::new(source);
        let mut model = FrameModel::default();

        for cycle in 0..48u64 {
            let session = cycle + 1;
            let path = cycle % 3;
            let path_name = match path {
                0 => "crash",
                1 => "reload",
                2 => "feed close",
                _ => unreachable!("cycle path is modulo three"),
            };
            let entry = state.plugins.get_mut("p").unwrap();
            entry.session = Some(session);
            entry.restarts = 0;
            entry.disabled = false;

            assert!(
                matches!(feed_subscription_admission(&state, "p"), Ok(true)),
                "cycle {cycle} path {path_name}: fresh subscription was not admitted"
            );
            assert!(claim_feed_subscription(state.plugins.get_mut("p").unwrap()));
            let subscription = state.feed_hub.subscribe(Box::new(|_| true)).unwrap();
            state.plugins.get_mut("p").unwrap().feed_sub = Some(subscription);
            assert!(
                matches!(feed_subscription_admission(&state, "p"), Ok(false)),
                "cycle {cycle} path {path_name}: duplicate subscription was not idempotently acknowledged"
            );

            match path {
                0 => {
                    drain_one(
                        &mut state,
                        &mut model,
                        event("p", session, SessionEvent::Exit { code: Some(1) }),
                    );
                    assert!(
                        state.plugins["p"].feed_sub.is_none(),
                        "cycle {cycle}: crash retained subscription"
                    );
                }
                1 => {
                    let (entry, _) = build_entry(loaded_state(seg_spec("p")));
                    let old = state.plugins.insert("p".into(), entry);
                    drop(old);
                }
                2 => {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    let sender = loop {
                        let mut senders = senders.lock().unwrap_or_else(|error| error.into_inner());
                        let open = senders.iter().filter(|sender| !sender.is_closed()).count();
                        if open == 1 {
                            let index = senders
                                .iter()
                                .position(|sender| !sender.is_closed())
                                .expect("one open sender was counted");
                            break senders.remove(index);
                        }
                        drop(senders);
                        assert!(
                            std::time::Instant::now() < deadline,
                            "one active feed sender appears"
                        );
                        std::thread::yield_now();
                    };
                    drop(sender);
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    while subscription_active_from_state(&state)
                        && std::time::Instant::now() < deadline
                    {
                        std::thread::yield_now();
                    }
                    assert!(
                        !subscription_active_from_state(&state),
                        "cycle {cycle}: feed close deactivates sink"
                    );
                    assert!(claim_feed_subscription(state.plugins.get_mut("p").unwrap()));
                }
                _ => unreachable!("cycle path is modulo three"),
            }

            wait_for_feed_unsubscribe(&state);
            assert!(
                state.plugins["p"].feed_sub.is_none(),
                "cycle {cycle} path {path_name}: teardown retained a subscription"
            );
            assert!(
                matches!(feed_subscription_admission(&state, "p"), Ok(true)),
                "cycle {cycle} path {path_name}: fresh subscription was not admitted after teardown"
            );
        }
        assert_eq!(
            state.feed_hub.subscribers(),
            0,
            "all 48 crash/reload/feed-close cycles leave no active hub subscriber"
        );
    }

    #[test]
    fn subscribe_only_accepts_supported_host_scan_event_for_eligible_plugins() {
        let spec = row_spec("p", "branch");
        let negotiated = thegn_svc::plugin::loader::negotiate(&spec).unwrap();
        let mut runtime = PluginRuntime::new(negotiated);
        let plugin = PluginId::new("p");
        let scan = EventKind::Custom(thegn_core::plugin_api::WORKTREE_SCANNED_EVENT.into());

        subscribe_kinds(&mut runtime, plugin.clone(), vec![scan.clone()], true)
            .expect("eligible row plugin can subscribe to host scan events");
        subscribe_kinds(&mut runtime, plugin.clone(), vec![scan.clone()], true)
            .expect("duplicate subscription is idempotent");
        assert_eq!(runtime.subscriptions().len(), 1);
        assert_eq!(
            subscribe_kinds(&mut runtime, plugin.clone(), vec![EventKind::Timer], true)
                .unwrap_err()
                .code,
            RpcErrorCode::Unsupported
        );
        assert_eq!(
            subscribe_kinds(&mut runtime, plugin.clone(), vec![scan.clone()], false)
                .unwrap_err()
                .code,
            RpcErrorCode::Denied
        );
        assert_eq!(
            subscribe_kinds(&mut runtime, plugin, Vec::new(), true)
                .unwrap_err()
                .code,
            RpcErrorCode::Invalid
        );
    }

    fn subscribe_scanned(state: &mut PluginsState, plugin: &str) {
        let mut model = FrameModel::default();
        drain_one(
            state,
            &mut model,
            PluginMsg::Event {
                session: 1,
                plugin: plugin.into(),
                event: SessionEvent::Message(msg(
                    "subscribe",
                    serde_json::json!({ "events": [WORKTREE_SCANNED_EVENT] }),
                )),
            },
        );
        assert!(
            state.plugins[plugin].runtime.subscriptions().contains(&(
                PluginId::new(plugin),
                EventKind::Custom(WORKTREE_SCANNED_EVENT.into())
            )),
            "a plain string event name subscribes the custom kind"
        );
    }

    #[test]
    fn subscribe_wire_request_accepts_only_an_eligible_host_event() {
        let mut state = state_with(vec![row_spec("row", "branch"), seg_spec("plain")]);
        let mut model = FrameModel::default();
        let (tx, mut rx) = crate::plugins::plugin_channel();
        for (plugin, line) in [
            (
                "row",
                r#"{"id":51,"method":"subscribe","params":{"events":["thegn.worktree_scanned"]}}"#,
            ),
            (
                "row",
                r#"{"id":53,"method":"subscribe","params":{"events":["Timer"]}}"#,
            ),
            (
                "plain",
                r#"{"id":52,"method":"subscribe","params":{"events":["thegn.worktree_scanned"]}}"#,
            ),
        ] {
            tx.send(PluginMsg::Event {
                session: 1,
                plugin: plugin.into(),
                event: SessionEvent::Message(
                    serde_json::from_str(line).expect("public subscribe wire request"),
                ),
            })
            .unwrap();
        }
        drop(tx);

        let mut responses = Vec::new();
        drain_with_responder(&mut rx, &mut state, &mut model, None, &mut |_, response| {
            responses.push(response)
        });

        assert_eq!(responses.len(), 3);
        assert_eq!(responses[0].id, 51);
        assert!(responses[0].error.is_none());
        assert!(state.plugins["row"].runtime.subscriptions().contains(&(
            PluginId::new("row"),
            EventKind::Custom(WORKTREE_SCANNED_EVENT.into())
        )));
        assert_eq!(responses[1].id, 53);
        let error = responses[1]
            .error
            .as_ref()
            .expect("typed unsupported event");
        assert_eq!(error.code, RpcErrorCode::Unsupported);
        assert!(error.message.contains(WORKTREE_SCANNED_EVENT));
        assert_eq!(responses[2].id, 52);
        let error = responses[2].error.as_ref().expect("typed denial");
        assert_eq!(error.code, RpcErrorCode::Denied);
        assert!(error.message.contains("WorktreeField"));
        assert_eq!(state.plugins["row"].runtime.subscriptions().len(), 1);
        assert!(state.plugins["plain"].runtime.subscriptions().is_empty());
    }

    #[test]
    fn public_subscribe_drives_production_scan_to_writer_on_event() {
        let mut state = state_with(vec![row_spec("row", "branch")]);
        let (runtime, supervisor, session, events) =
            super::app_tests::test_session_observing_events();
        state.plugins.get_mut("row").unwrap().writer = Some(session.writer());
        let mut model = FrameModel::default();
        drain_one(
            &mut state,
            &mut model,
            event(
                "row",
                1,
                SessionEvent::Message(
                    serde_json::from_str(
                        r#"{"id":54,"method":"subscribe","params":{"events":["thegn.worktree_scanned"]}}"#,
                    )
                    .expect("public subscribe wire request"),
                ),
            ),
        );
        assert!(state.plugins["row"].runtime.subscriptions().contains(&(
            PluginId::new("row"),
            EventKind::Custom(WORKTREE_SCANNED_EVENT.into())
        )));

        let old = FrameModel::default();
        let mut new = FrameModel::default();
        new.sidebar_status.git.insert(
            "/wt/changed".into(),
            crate::sidebar::GitGlyphs {
                dirty: true,
                ..Default::default()
            },
        );
        new.sidebar_status
            .observed_branches
            .insert("/wt/changed".into(), "feature".into());
        emit_changed_scans(&mut state, &old, &new);

        let received = runtime.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if let Ok(event) = events.try_recv()
                        && matches!(
                            &event,
                            SessionEvent::Message(frame) if frame.method == "on_event"
                        )
                    {
                        break event;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("production scan sender delivers a writer frame")
        });
        let SessionEvent::Message(frame) = received else {
            panic!("expected echoed on_event message, got {received:?}");
        };
        assert_eq!(frame.method, "on_event");
        assert_eq!(frame.id, None);
        assert_eq!(
            frame.params,
            serde_json::json!({
                "kind": "thegn.worktree_scanned",
                "payload": { "path": "/wt/changed", "branch": "feature" },
            })
        );
        stop_test_session(&runtime, &supervisor, session);
    }

    /// Models the svc writer's keyed replacement (owned and tested by
    /// `notify_coalesced` in thegn-svc) so the host's key choice is observable:
    /// a frame with a still-queued key replaces it in place; past `cap` new
    /// keys are refused with `Full`.
    struct KeyedQueue {
        cap: usize,
        frames: Vec<(String, serde_json::Value)>,
        attempts: usize,
    }

    impl KeyedQueue {
        fn new(cap: usize) -> Self {
            Self {
                cap,
                frames: Vec::new(),
                attempts: 0,
            }
        }

        fn send(&mut self, key: &str, params: serde_json::Value) -> Result<(), SessionFailure> {
            self.attempts += 1;
            if let Some(slot) = self.frames.iter_mut().find(|(queued, _)| queued == key) {
                slot.1 = params;
                return Ok(());
            }
            if self.frames.len() >= self.cap {
                return Err(SessionFailure::Full);
            }
            self.frames.push((key.to_owned(), params));
            Ok(())
        }
    }

    fn emit_into(state: &PluginsState, queue: &mut KeyedQueue, changed: &[ScannedWorktree<'_>]) {
        emit_worktree_scanned_with(state, changed, |_, _, key, params| queue.send(key, params));
    }

    #[test]
    fn changed_scan_paths_reports_new_and_changed_only() {
        let clean = crate::sidebar::GitGlyphs::default();
        let dirty = crate::sidebar::GitGlyphs {
            dirty: true,
            ..Default::default()
        };
        let old = BTreeMap::from([
            ("/wt/same".to_owned(), clean),
            ("/wt/changed".to_owned(), clean),
            ("/wt/removed".to_owned(), clean),
        ]);
        let new = BTreeMap::from([
            ("/wt/same".to_owned(), clean),
            ("/wt/changed".to_owned(), dirty),
            ("/wt/added".to_owned(), clean),
        ]);

        assert_eq!(
            changed_scan_paths(&old, &new),
            ["/wt/added", "/wt/changed"],
            "changed and new paths in path order; equal and removed are silent"
        );
        assert!(changed_scan_paths(&new, &new).is_empty());
    }

    #[test]
    fn worktree_scanned_coalesces_per_plugin_and_path() {
        let mut state = state_with(vec![row_spec("p", "review")]);
        let (runtime, supervisor, session) = test_session();
        state.plugins.get_mut("p").unwrap().writer = Some(session.writer());
        subscribe_scanned(&mut state, "p");
        let mut queue = KeyedQueue::new(8);

        emit_into(&state, &mut queue, &[("/wt/a", Some("old"))]);
        emit_into(&state, &mut queue, &[("/wt/a", Some("new"))]);
        assert_eq!(
            queue.frames.len(),
            1,
            "same worktree coalesces to one frame"
        );
        assert_eq!(queue.frames[0].1["payload"]["branch"], "new");

        emit_into(&state, &mut queue, &[("/wt/b", None)]);
        assert_eq!(
            queue.frames.len(),
            2,
            "a second worktree queues its own frame"
        );
        assert_eq!(queue.frames[0].1["payload"]["path"], "/wt/a");
        assert_eq!(queue.frames[1].1["payload"]["path"], "/wt/b");
        assert_ne!(queue.frames[0].0, queue.frames[1].0);
        stop_test_session(&runtime, &supervisor, session);
    }

    #[test]
    fn worktree_scanned_without_subscriber_is_a_no_op() {
        // (a) row field, not subscribed; (b) subscribed, no row field.
        let mut state = state_with(vec![row_spec("a", "review"), seg_spec("b")]);
        let (runtime, supervisor, session) = test_session();
        for id in ["a", "b"] {
            state.plugins.get_mut(id).unwrap().writer = Some(session.writer());
        }
        // The wire refuses a subscription without a WorktreeField contribution,
        // so install it on the runtime directly to exercise the host's own
        // eligibility filter.
        state
            .plugins
            .get_mut("b")
            .unwrap()
            .runtime
            .subscribe(
                PluginId::new("b"),
                EventKind::Custom(WORKTREE_SCANNED_EVENT.into()),
            )
            .unwrap();
        let mut queue = KeyedQueue::new(8);

        assert!(!has_scan_subscriber(&state));
        emit_into(&state, &mut queue, &[("/wt/a", Some("main"))]);
        assert_eq!(queue.attempts, 0, "no eligible plugin receives the event");

        // (c) row field and subscription, but no live writer.
        subscribe_scanned(&mut state, "a");
        state.plugins.get_mut("a").unwrap().writer = None;
        assert!(!has_scan_subscriber(&state));
        // (d) all three, but disabled at the restart cap.
        state.plugins.get_mut("a").unwrap().writer = Some(session.writer());
        state.plugins.get_mut("a").unwrap().disabled = true;
        assert!(!has_scan_subscriber(&state));

        state.plugins.get_mut("a").unwrap().disabled = false;
        assert!(has_scan_subscriber(&state), "all three conditions hold");
        emit_into(&state, &mut queue, &[("/wt/a", Some("main"))]);
        assert_eq!(queue.attempts, 1, "only the eligible plugin is sent to");
        stop_test_session(&runtime, &supervisor, session);
    }

    #[test]
    fn worktree_scanned_subscription_does_not_survive_a_respawn() {
        let mut state = state_with(vec![row_spec("a", "review")]);
        let (runtime, supervisor, session) = test_session();
        state.plugins.get_mut("a").unwrap().writer = Some(session.writer());
        subscribe_scanned(&mut state, "a");
        assert!(has_scan_subscriber(&state));

        let mut model = FrameModel::default();
        drain_one(
            &mut state,
            &mut model,
            PluginMsg::Respawned {
                plugin: "a".into(),
                session: Some(2),
                writer: Some(session.writer()),
            },
        );
        assert!(
            state.plugins["a"].runtime.subscriptions().is_empty(),
            "the respawned process has not subscribed"
        );
        assert!(!has_scan_subscriber(&state));
        let mut queue = KeyedQueue::new(8);
        emit_into(&state, &mut queue, &[("/wt/a", Some("main"))]);
        assert_eq!(queue.attempts, 0, "no event for an unsubscribed process");

        drain_one(
            &mut state,
            &mut model,
            event(
                "a",
                2,
                SessionEvent::Message(msg(
                    "subscribe",
                    serde_json::json!({ "events": [WORKTREE_SCANNED_EVENT] }),
                )),
            ),
        );
        assert!(has_scan_subscriber(&state), "the new process can subscribe");
        stop_test_session(&runtime, &supervisor, session);
    }

    #[test]
    fn worktree_scanned_payload_carries_path_and_branch() {
        let mut old = FrameModel::default();
        let mut new = FrameModel::default();
        let dirty = crate::sidebar::GitGlyphs {
            dirty: true,
            ..Default::default()
        };
        old.sidebar_status
            .git
            .insert("/wt/same".into(), crate::sidebar::GitGlyphs::default());
        new.sidebar_status
            .git
            .insert("/wt/same".into(), crate::sidebar::GitGlyphs::default());
        new.sidebar_status.git.insert("/wt/branch".into(), dirty);
        new.sidebar_status.git.insert("/wt/detached".into(), dirty);
        new.sidebar_status
            .git
            .insert("/wt/unavailable".into(), dirty);
        new.sidebar_status
            .observed_branches
            .insert("/wt/branch".into(), "feat/x".into());
        new.sidebar_status
            .branches
            .insert("/wt/detached".into(), "HEAD".into());
        new.sidebar_status
            .branches
            .insert("/wt/unavailable".into(), "feat/old".into());
        let pairs = changed_scans(&old, &new);
        assert_eq!(
            pairs,
            [
                ("/wt/branch", Some("feat/x")),
                ("/wt/detached", None),
                ("/wt/unavailable", None),
            ]
        );

        let mut state = state_with(vec![row_spec("p", "review")]);
        let (runtime, supervisor, session) = test_session();
        state.plugins.get_mut("p").unwrap().writer = Some(session.writer());
        subscribe_scanned(&mut state, "p");
        let mut queue = KeyedQueue::new(8);
        emit_into(&state, &mut queue, &pairs);

        assert_eq!(queue.frames.len(), 3);
        assert_eq!(
            queue.frames[0].0,
            format!("{WORKTREE_SCANNED_EVENT}\0/wt/branch")
        );
        assert_eq!(
            queue.frames[0].1,
            serde_json::json!({
                "kind": "thegn.worktree_scanned",
                "payload": { "path": "/wt/branch", "branch": "feat/x" },
            })
        );
        assert_eq!(
            queue.frames[1].1["payload"],
            serde_json::json!({ "path": "/wt/detached", "branch": null }),
            "a detached HEAD sends a null branch"
        );
        stop_test_session(&runtime, &supervisor, session);
    }

    #[test]
    fn worktree_scanned_full_queue_drops_without_blocking() {
        let mut state = state_with(vec![row_spec("p", "review")]);
        let (runtime, supervisor, session) = test_session();
        state.plugins.get_mut("p").unwrap().writer = Some(session.writer());
        subscribe_scanned(&mut state, "p");
        let paths = (0..5).map(|i| format!("/wt/{i}")).collect::<Vec<_>>();
        let changed = paths
            .iter()
            .map(|path| (path.as_str(), None))
            .collect::<Vec<ScannedWorktree<'_>>>();
        let mut queue = KeyedQueue::new(3);

        emit_into(&state, &mut queue, &changed);

        assert_eq!(queue.attempts, 5, "a refused frame does not stop the sweep");
        let queued = queue
            .frames
            .iter()
            .map(|(_, params)| params["payload"]["path"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            queued,
            ["/wt/0", "/wt/1", "/wt/2"],
            "earlier frames stay intact"
        );

        // The production path against a real writer: well past the per-plugin
        // cap, admission refuses or accepts but never panics or blocks.
        let many = (0..thegn_svc::plugin::session::MAX_QUEUED_FRAMES * 2)
            .map(|i| format!("/wt/many-{i}"))
            .collect::<Vec<_>>();
        let many_changed = many
            .iter()
            .map(|path| (path.as_str(), Some("main")))
            .collect::<Vec<ScannedWorktree<'_>>>();
        emit_worktree_scanned_with(&state, &many_changed, notify_scanned);
        stop_test_session(&runtime, &supervisor, session);
    }

    fn msg(method: &str, params: serde_json::Value) -> RpcMessage {
        RpcMessage {
            id: None,
            method: method.into(),
            params,
        }
    }

    #[test]
    fn host_generation_stale_loaded_after_reload_is_dropped() {
        let mut state = state_with(Vec::new());
        let mut model = FrameModel::default();
        let (tx, mut rx) = crate::plugins::plugin_channel();
        let old = tx.for_host(101);
        let new = tx.for_host(102);
        rx.bind_host(102);
        old.send(PluginMsg::Loaded(vec![loaded_state(seg_spec("gone"))]))
            .unwrap();
        new.send(PluginMsg::Loaded(vec![loaded_state(seg_spec("p"))]))
            .unwrap();
        drop(tx);
        drop(old);
        drop(new);

        drain(&mut rx, &mut state, &mut model, None);

        assert!(state.plugins.contains_key("p"));
        assert!(!state.plugins.contains_key("gone"));
    }

    #[test]
    fn host_generation_stale_one_shot_does_not_update_the_new_entry() {
        let mut state = state_with(vec![seg_spec("p")]);
        let mut model = FrameModel::default();
        let (tx, mut rx) = crate::plugins::plugin_channel();
        let old = tx.for_host(101);
        let new = tx.for_host(102);
        rx.bind_host(102);
        old.send(PluginMsg::OneShot {
            plugin: "p".into(),
            invoked: false,
            run: Ok(thegn_svc::plugin::PluginRun {
                messages: vec![msg(
                    "update",
                    serde_json::json!({
                        "surface": "p/seg",
                        "view": {"spans": [{"text": "stale", "role": "Accent"}]}
                    }),
                )],
                ..Default::default()
            }),
        })
        .unwrap();
        drop(tx);
        drop(old);
        drop(new);

        assert_eq!(
            drain(&mut rx, &mut state, &mut model, None),
            PluginDamage::None
        );

        assert!(
            statusbar_views(&state)
                .iter()
                .all(|(_, view)| !view.text_content().contains("stale"))
        );
    }

    #[test]
    fn host_generation_stale_failed_respawn_is_not_a_crash() {
        let mut state = state_with(vec![seg_spec("p")]);
        let mut model = FrameModel::default();
        let (tx, mut rx) = crate::plugins::plugin_channel();
        let old = tx.for_host(101);
        let new = tx.for_host(102);
        rx.bind_host(102);
        old.send(PluginMsg::Respawned {
            plugin: "p".into(),
            session: None,
            writer: None,
        })
        .unwrap();
        drop(tx);
        drop(old);

        drain(&mut rx, &mut state, &mut model, None);

        assert_eq!(state.plugins["p"].restarts, 0);
        assert!(!state.plugins["p"].disabled);
        new.send(PluginMsg::Respawned {
            plugin: "p".into(),
            session: None,
            writer: None,
        })
        .unwrap();
        drop(new);
        drain(&mut rx, &mut state, &mut model, None);

        assert_eq!(state.plugins["p"].restarts, 1);
        assert!(!state.plugins["p"].disabled);
    }

    #[test]
    fn host_generation_stale_refusal_keeps_the_status() {
        let mut state = state_with(Vec::new());
        let mut model = FrameModel {
            status: "before".into(),
            ..Default::default()
        };
        let (tx, mut rx) = crate::plugins::plugin_channel();
        let old = tx.for_host(101);
        let new = tx.for_host(102);
        rx.bind_host(102);
        old.send(PluginMsg::Refused(vec![
            thegn_svc::plugin::loader::SpecProblem {
                plugin: "p".into(),
                problem: "old".into(),
                rejection_kind: None,
            },
        ]))
        .unwrap();
        drop(tx);
        drop(old);
        drop(new);

        drain(&mut rx, &mut state, &mut model, None);

        assert_eq!(model.status, "before");
    }

    pub(super) fn drain_one(
        state: &mut PluginsState,
        model: &mut FrameModel,
        m: PluginMsg,
    ) -> PluginDamage {
        drain_messages(state, model, [m])
    }

    pub(super) fn event(plugin: &str, session: u64, event: SessionEvent) -> PluginMsg {
        PluginMsg::Event {
            plugin: plugin.into(),
            session,
            event,
        }
    }

    fn drain_messages(
        state: &mut PluginsState,
        model: &mut FrameModel,
        messages: impl IntoIterator<Item = PluginMsg>,
    ) -> PluginDamage {
        let (tx, mut rx) = crate::plugins::plugin_channel();
        for message in messages {
            tx.send(message).unwrap();
        }
        drop(tx);
        drain(&mut rx, state, model, None)
    }

    #[test]
    fn stale_session_exit_after_reload_keeps_the_live_session() {
        let mut state = state_with(vec![seg_spec("p")]);
        state.plugins.get_mut("p").unwrap().session = Some(2);
        let mut model = FrameModel::default();

        drain_one(
            &mut state,
            &mut model,
            event("p", 1, SessionEvent::Exit { code: None }),
        );

        let entry = &state.plugins["p"];
        assert_eq!(entry.restarts, 0);
        assert!(!entry.disabled);
        assert_eq!(entry.session, Some(2));
    }

    #[test]
    fn stale_session_message_does_not_change_the_live_session() {
        let mut state = state_with(vec![seg_spec("p")]);
        state.plugins.get_mut("p").unwrap().session = Some(2);
        let before = statusbar_views(&state);
        let mut model = FrameModel::default();

        let damage = drain_one(
            &mut state,
            &mut model,
            event(
                "p",
                1,
                SessionEvent::Message(msg(
                    "update",
                    serde_json::json!({
                        "surface": "p/seg",
                        "view": {"spans": [{"text": "stale", "role": "Default"}]}
                    }),
                )),
            ),
        );

        assert_eq!(statusbar_views(&state), before);
        assert_eq!(damage, PluginDamage::None);
    }

    #[test]
    fn stale_session_rejected_request_is_not_answered() {
        let mut state = state_with(vec![seg_spec("p")]);
        state.plugins.get_mut("p").unwrap().session = Some(2);
        let (tx, mut rx) = crate::plugins::plugin_channel();
        for _ in 0..crate::plugins::inbox::MAX_QUEUED_EVENTS_PER_PLUGIN {
            rx.inbox().push(
                "p".into(),
                1,
                SessionEvent::Message(msg("emit", serde_json::json!({}))),
            );
        }
        assert_eq!(
            rx.inbox().push(
                "p".into(),
                1,
                SessionEvent::Message(RpcMessage {
                    id: Some(88),
                    method: "io".into(),
                    params: serde_json::json!({}),
                }),
            ),
            crate::plugins::inbox::PushOutcome::Rejected
        );
        drop(tx);
        let mut model = FrameModel::default();
        let mut answered: usize = 0;

        drain_with_responder(&mut rx, &mut state, &mut model, None, &mut |_, _| {
            answered += 1;
        });

        assert_eq!(
            answered, 0,
            "a rejected request from session 1 is never answered to session 2"
        );
    }

    #[test]
    fn stale_session_current_exit_still_restarts() {
        let mut state = state_with(vec![seg_spec("p")]);
        state.plugins.get_mut("p").unwrap().session = Some(2);
        let mut model = FrameModel::default();

        drain_one(
            &mut state,
            &mut model,
            event("p", 2, SessionEvent::Exit { code: None }),
        );

        assert_eq!(state.plugins["p"].restarts, 1);
        assert_eq!(state.plugins["p"].session, None);
    }

    fn update_message(text: String) -> PluginMsg {
        PluginMsg::Event {
            session: 1,
            plugin: "p".into(),
            event: SessionEvent::Message(msg(
                "update",
                serde_json::json!({
                    "surface": "p/seg",
                    "view": {"spans": [{"text": text, "role": "Default"}]}
                }),
            )),
        }
    }

    #[test]
    fn plugin_drain_budget_preserves_fifo_backlog_for_the_next_call() {
        let mut state = state_with(vec![seg_spec("p")]);
        let mut model = FrameModel::default();
        let (tx, mut rx) = crate::plugins::plugin_channel();
        for index in 0..MAX_PLUGIN_MESSAGES_PER_DRAIN + 4 {
            tx.send(PluginMsg::Event {
                session: 1,
                plugin: "p".into(),
                event: SessionEvent::Message(msg(
                    "emit",
                    serde_json::json!({"topic":"test","data":{"index":index}}),
                )),
            })
            .unwrap();
        }
        tx.send(update_message(format!(
            "update-{}",
            MAX_PLUGIN_MESSAGES_PER_DRAIN + 4
        )))
        .unwrap();

        drain(&mut rx, &mut state, &mut model, None);
        assert_eq!(rx.len(), 5, "the first drain stops at its message budget");

        drain(&mut rx, &mut state, &mut model, None);
        assert!(rx.is_empty());
        assert_eq!(
            statusbar_views(&state)[0].1.text_content(),
            format!("update-{}", MAX_PLUGIN_MESSAGES_PER_DRAIN + 4)
        );
    }

    #[test]
    fn flooded_request_gets_rate_limited_response() {
        let mut state = state_with(vec![seg_spec("p")]);
        let original = statusbar_views(&state);
        let mut model = FrameModel::default();
        let (tx, mut rx) = crate::plugins::plugin_channel();
        for index in 0..crate::plugins::inbox::MAX_QUEUED_EVENTS_PER_PLUGIN {
            tx.send(PluginMsg::Event {
                session: 1,
                plugin: "p".into(),
                event: SessionEvent::Message(msg(
                    "emit",
                    serde_json::json!({"topic":"flood","data":index}),
                )),
            })
            .unwrap();
        }
        tx.send(PluginMsg::Event {
            session: 1,
            plugin: "p".into(),
            event: SessionEvent::Message(RpcMessage {
                id: Some(77),
                method: "io".into(),
                params: serde_json::json!({}),
            }),
        })
        .unwrap();

        let mut responses = Vec::new();
        while !rx.is_empty() {
            drain_with_responder(&mut rx, &mut state, &mut model, None, &mut |_, response| {
                responses.push(response)
            });
        }

        let diagnostics = state.inbox.as_ref().unwrap().take_diagnostics();
        assert_eq!(diagnostics["p"].rejected, 1);
        assert!(
            rx.is_empty(),
            "the rejected request is consumed by the drain"
        );
        assert_eq!(
            responses,
            [RpcResponse::err(
                77,
                RpcError::new(RpcErrorCode::RateLimited, "host plugin queue full")
            )]
        );
        assert_eq!(statusbar_views(&state), original);
        assert!(state.plugins.contains_key("p"));
    }

    #[test]
    fn respawn_lifecycle_is_processed_before_rejected_request() {
        let (tx, mut rx) = crate::plugins::plugin_channel();
        for _ in 0..crate::plugins::inbox::MAX_QUEUED_EVENTS_PER_PLUGIN {
            rx.inbox().push(
                "p".into(),
                1,
                SessionEvent::Message(msg("emit", serde_json::json!({}))),
            );
        }
        assert_eq!(
            rx.inbox().push(
                "p".into(),
                1,
                SessionEvent::Message(RpcMessage {
                    id: Some(77),
                    method: "io".into(),
                    params: serde_json::json!({}),
                }),
            ),
            crate::plugins::inbox::PushOutcome::Rejected
        );
        tx.send(PluginMsg::Event {
            session: 1,
            plugin: "p".into(),
            event: SessionEvent::Exit { code: None },
        })
        .unwrap();
        tx.send(PluginMsg::Respawned {
            plugin: "p".into(),
            session: None,
            writer: None,
        })
        .unwrap();

        assert!(matches!(
            rx.try_recv(),
            Ok(PluginMsg::Event {
                event: SessionEvent::Exit { .. },
                ..
            })
        ));
        assert!(matches!(rx.try_recv(), Ok(PluginMsg::Respawned { .. })));
        assert_eq!(rx.pop_rejected_if_lifecycle_empty().unwrap().id, 77);
    }

    #[test]
    fn update_flood_from_session_keeps_memory_bounded() {
        let mut state = state_with(vec![seg_spec("p")]);
        let mut model = FrameModel::default();
        let (tx, mut rx) = crate::plugins::plugin_channel();
        for index in 0..100_000 {
            tx.send(update_message(format!("flood-{index}"))).unwrap();
        }
        assert_eq!(rx.len(), 1);

        drain(&mut rx, &mut state, &mut model, None);

        assert_eq!(statusbar_views(&state)[0].1.text_content(), "flood-99999");
    }

    #[test]
    fn sanitize_row_text_strips_controls_and_caps_display_cells() {
        for (input, expected) in [
            ("a\x1b[31mb", "a[31mb"),
            ("a\r\nb", "ab"),
            ("a\u{202e}b", "ab"),
            ("a\u{2028}b", "ab"),
            ("a\u{2066}b", "ab"),
            ("a\u{200b}b", "ab"),
            ("a\0b", "ab"),
            ("", ""),
        ] {
            assert_eq!(sanitize_row_text(input), expected, "input {input:?}");
        }
        let huge = sanitize_row_text(&"x".repeat(10_000));
        assert!(huge.ends_with('…'));
        assert!(huge.len() <= MAX_ROW_TEXT_CELLS * 4);
        let wide = sanitize_row_text(&"界".repeat(40));
        assert!(wide.ends_with('…'));
        assert!(wide.chars().count() <= 25);
    }

    #[test]
    fn row_field_updates_replace_clear_and_skip_identical_damage() {
        let mut state = state_with(vec![row_spec("p", "ci")]);
        let mut model = FrameModel::default();
        let update = |rows| {
            msg(
                "update",
                serde_json::json!({
                    "surface": "p/row",
                    "rows": rows,
                }),
            )
        };

        assert_eq!(
            drain_one(
                &mut state,
                &mut model,
                event(
                    "p",
                    1,
                    SessionEvent::Message(update(serde_json::json!([
                        {"worktree": "/tmp/a", "text": "ready", "role": "Good"},
                        {"worktree": "main", "text": "warn", "role": "Warn"}
                    ])))
                ),
            ),
            PluginDamage::SidebarContent
        );
        let snapshot = row_field_values(&state);
        assert_eq!(snapshot[&(String::from("p"), String::from("ci"))].len(), 2);
        assert_eq!(
            snapshot[&(String::from("p"), String::from("ci"))]["/tmp/a"].text,
            "ready"
        );

        assert_eq!(
            drain_one(
                &mut state,
                &mut model,
                event(
                    "p",
                    1,
                    SessionEvent::Message(update(serde_json::json!([
                        {"worktree": "/tmp/a", "text": "ready", "role": "Good"},
                        {"worktree": "main", "text": "warn", "role": "Warn"}
                    ])))
                ),
            ),
            PluginDamage::None
        );
        assert_eq!(
            drain_one(
                &mut state,
                &mut model,
                event(
                    "p",
                    1,
                    SessionEvent::Message(update(serde_json::json!([
                        {"worktree": "main", "text": "new", "role": "Accent"}
                    ])))
                ),
            ),
            PluginDamage::SidebarContent
        );
        assert_eq!(
            row_field_values(&state)[&(String::from("p"), String::from("ci"))].len(),
            1
        );
        assert_eq!(
            drain_one(
                &mut state,
                &mut model,
                event("p", 1, SessionEvent::Message(update(serde_json::json!([])))),
            ),
            PluginDamage::SidebarContent
        );
        assert!(row_field_values(&state).is_empty());
    }

    fn row_params(rows: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"surface": "p/row", "rows": rows})
    }

    fn row_value<'s>(state: &'s PluginsState, key: &str) -> Option<&'s RowValue> {
        state
            .row_fields
            .get(&(String::from("p"), String::from("ci")))
            .and_then(|values| values.get(key))
    }

    #[test]
    fn row_ttl_zero_and_out_of_range_are_rejected() {
        let mut state = state_with(vec![row_spec("p", "ci")]);
        let seed = row_params(serde_json::json!([
            {"worktree": "main", "text": "kept", "role": "Good"}
        ]));
        assert_eq!(apply_row_update(&mut state, "p", &seed), Ok(true));
        for ttl in [0, u64::from(thegn_core::plugin_api::MAX_ROW_TTL_SECS) + 1] {
            let bad = row_params(serde_json::json!([
                {"worktree": "main", "text": "new", "role": "Warn", "ttl_secs": ttl}
            ]));
            let error = apply_row_update(&mut state, "p", &bad).unwrap_err();
            assert_eq!(error.code, RpcErrorCode::Invalid, "ttl_secs={ttl}");
            assert!(error.message.contains("ttl_secs"), "{}", error.message);
            assert_eq!(row_value(&state, "main").unwrap().text, "kept");
        }
        // The bounds themselves are accepted.
        for ttl in [1, thegn_core::plugin_api::MAX_ROW_TTL_SECS] {
            let ok = row_params(serde_json::json!([
                {"worktree": "main", "text": format!("t{ttl}"), "role": "Warn", "ttl_secs": ttl}
            ]));
            assert_eq!(apply_row_update(&mut state, "p", &ok), Ok(true));
        }
    }

    #[test]
    fn api_06_plugin_localized_row_text_survives_runtime_update() {
        let mut state = state_with(vec![row_spec("p", "ci")]);
        let supplied_text = "作業完了: 100%";
        let update = row_params(serde_json::json!([
            {"worktree": "main", "text": supplied_text, "role": "Good"}
        ]));

        assert_eq!(apply_row_update(&mut state, "p", &update), Ok(true));
        assert_eq!(row_value(&state, "main").unwrap().text, supplied_text);
    }

    #[test]
    fn row_ttl_expires_at_deadline_and_damages_sidebar() {
        let mut state = state_with(vec![row_spec("p", "ci")]);
        let before = std::time::Instant::now();
        let rows = row_params(serde_json::json!([
            {"worktree": "/wt/a", "text": "rebasing", "role": "Accent", "ttl_secs": 30},
            {"worktree": "main", "text": "steady", "role": "Good"}
        ]));
        assert_eq!(apply_row_update(&mut state, "p", &rows), Ok(true));
        let deadline = state
            .next_row_expiry()
            .expect("a TTL row arms one deadline");
        assert!(deadline >= before + std::time::Duration::from_secs(30));
        assert_eq!(
            state.next_loop_deadline(),
            Some(deadline),
            "the row expiry folds into the single loop deadline"
        );

        assert!(
            !state.expire_rows(deadline - std::time::Duration::from_millis(1)),
            "nothing is due before the deadline"
        );
        assert!(row_value(&state, "/wt/a").is_some());

        assert!(state.expire_rows(deadline), "due values are removed");
        assert!(row_value(&state, "/wt/a").is_none());
        assert_eq!(row_value(&state, "main").unwrap().text, "steady");
        assert_eq!(state.next_row_expiry(), None, "no re-arm after expiry");
        assert!(!state.expire_rows(deadline), "a second sweep is a no-op");

        // A field whose last value expires is removed like an empty push.
        let only = row_params(serde_json::json!([
            {"worktree": "main", "text": "brief", "role": "Dim", "ttl_secs": 1}
        ]));
        assert_eq!(apply_row_update(&mut state, "p", &only), Ok(true));
        let due = state.next_row_expiry().unwrap();
        assert!(state.expire_rows(due));
        assert!(row_field_values(&state).is_empty());
    }

    #[test]
    fn row_ttl_refresh_with_identical_text_is_not_damage() {
        let mut state = state_with(vec![row_spec("p", "ci")]);
        let mut model = FrameModel::default();
        let push = |ttl: u32| {
            event(
                "p",
                1,
                SessionEvent::Message(msg(
                    "update",
                    row_params(serde_json::json!([
                        {"worktree": "/wt/a", "text": "syncing", "role": "Accent", "ttl_secs": ttl}
                    ])),
                )),
            )
        };
        assert_eq!(
            drain_one(&mut state, &mut model, push(5)),
            PluginDamage::SidebarContent
        );
        let first = row_value(&state, "/wt/a").unwrap().expires_at.unwrap();
        assert_eq!(
            drain_one(&mut state, &mut model, push(600)),
            PluginDamage::None,
            "identical text and role: no repaint"
        );
        let refreshed = row_value(&state, "/wt/a").unwrap().expires_at.unwrap();
        assert!(refreshed > first, "the fresh TTL is stored");
        assert_eq!(state.next_row_expiry(), Some(refreshed));
    }

    #[test]
    fn until_scan_row_dropped_on_changed_scan_keyed_by_path_or_branch() {
        let mut state = state_with(vec![row_spec("p", "ci")]);
        let rows = row_params(serde_json::json!([
            {"worktree": "/wt/a", "text": "by-path", "role": "Warn", "until_scan": true},
            {"worktree": "feat/b", "text": "by-branch", "role": "Warn", "until_scan": true},
            {"worktree": "/wt/c", "text": "other", "role": "Warn", "until_scan": true},
            {"worktree": "feat/d", "text": "persistent", "role": "Good"}
        ]));
        assert_eq!(apply_row_update(&mut state, "p", &rows), Ok(true));
        assert!(
            has_scan_subscriber(&state),
            "a stored until_scan value makes a changed scan eligible without a subscriber"
        );

        // Plugin subscribed: the drop must precede the queued event.
        let (runtime, supervisor, session) = test_session();
        state.plugins.get_mut("p").unwrap().writer = Some(session.writer());
        subscribe_scanned(&mut state, "p");
        let mut sent = Vec::new();
        drop_then_emit_with(
            &mut state,
            &[
                ("/wt/a", Some("feat/a")),
                ("/wt/b", Some("feat/b")),
                ("/wt/d", Some("feat/d")),
            ],
            |seen, _, key, _| {
                assert!(
                    row_value(seen, "/wt/a").is_none() && row_value(seen, "feat/b").is_none(),
                    "until_scan values are dropped before any event is queued"
                );
                sent.push(key.to_owned());
                Ok(())
            },
        );
        assert_eq!(sent.len(), 3, "every changed worktree is still announced");
        assert!(row_value(&state, "/wt/a").is_none(), "dropped by path");
        assert!(row_value(&state, "feat/b").is_none(), "dropped by branch");
        assert_eq!(
            row_value(&state, "/wt/c").unwrap().text,
            "other",
            "an unchanged worktree keeps its value"
        );
        assert_eq!(
            row_value(&state, "feat/d").unwrap().text,
            "persistent",
            "a value without until_scan survives its scan"
        );

        // Not subscribed: the model-swap hook still drops the value.
        state.plugins.get_mut("p").unwrap().writer = None;
        let mut old = FrameModel::default();
        let mut new = FrameModel::default();
        old.sidebar_status
            .git
            .insert("/wt/c".into(), crate::sidebar::GitGlyphs::default());
        new.sidebar_status.git.insert(
            "/wt/c".into(),
            crate::sidebar::GitGlyphs {
                dirty: true,
                ..Default::default()
            },
        );
        assert!(has_scan_subscriber(&state));
        emit_changed_scans(&mut state, &old, &new);
        assert!(row_value(&state, "/wt/c").is_none());
        assert!(
            !has_scan_subscriber(&state),
            "no until_scan value and no live subscriber left"
        );
        // An unchanged scan drops nothing.
        let rows = row_params(serde_json::json!([
            {"worktree": "/wt/c", "text": "again", "role": "Warn", "until_scan": true}
        ]));
        assert_eq!(apply_row_update(&mut state, "p", &rows), Ok(true));
        emit_changed_scans(&mut state, &new, &new);
        assert!(row_value(&state, "/wt/c").is_some());
        stop_test_session(&runtime, &supervisor, session);
    }

    #[test]
    fn next_row_expiry_is_none_without_ttl_rows() {
        let mut state = state_with(vec![row_spec("p", "ci")]);
        assert_eq!(state.next_row_expiry(), None);
        let rows = row_params(serde_json::json!([
            {"worktree": "main", "text": "ok", "role": "Good"},
            {"worktree": "/wt/a", "text": "x", "role": "Warn", "until_scan": true}
        ]));
        assert_eq!(apply_row_update(&mut state, "p", &rows), Ok(true));
        assert_eq!(
            state.next_row_expiry(),
            None,
            "persistent and until_scan values arm no deadline"
        );
        assert!(!state.expire_rows(std::time::Instant::now()));
    }

    #[test]
    fn next_loop_deadline_is_app_deadline_without_ttl_rows() {
        let mut state = state_with(vec![row_spec("p", "ci")]);
        assert_eq!(state.next_app_deadline(), None);
        assert_eq!(
            state.next_loop_deadline(),
            None,
            "idle stays a true block with no TTL rows"
        );
        assert_eq!(
            crate::idle_poll::fold_deadline(
                None,
                state.next_loop_deadline(),
                std::time::Instant::now()
            ),
            None
        );
        let rows = row_params(serde_json::json!([
            {"worktree": "main", "text": "ok", "role": "Good"}
        ]));
        assert_eq!(apply_row_update(&mut state, "p", &rows), Ok(true));
        assert_eq!(state.next_loop_deadline(), state.next_app_deadline());
    }

    #[test]
    fn row_field_limits_and_authorization_keep_previous_values() {
        let mut state = state_with(vec![row_spec("p", "ci"), row_spec("q", "other")]);
        let mut model = FrameModel::default();
        let one = |plugin: &str, surface: &str, rows| {
            event(
                plugin,
                1,
                SessionEvent::Message(msg(
                    "update",
                    serde_json::json!({"surface": surface, "rows": rows}),
                )),
            )
        };
        let seed = serde_json::json!([
            {"worktree": "main", "text": "old", "role": "Good"}
        ]);
        assert_eq!(
            drain_one(&mut state, &mut model, one("p", "p/row", seed)),
            PluginDamage::SidebarContent
        );
        let too_many: Vec<_> = (0..=MAX_ROW_UPDATES_PER_MESSAGE)
            .map(|index| {
                serde_json::json!({
                    "worktree": format!("wt-{index}"),
                    "text": "new",
                    "role": "Accent"
                })
            })
            .collect();
        assert_eq!(
            drain_one(
                &mut state,
                &mut model,
                one("p", "p/row", serde_json::Value::Array(too_many)),
            ),
            PluginDamage::None
        );
        assert_eq!(
            row_field_values(&state)[&(String::from("p"), String::from("ci"))]["main"].text,
            "old"
        );
        for worktree in [String::new(), "x".repeat(MAX_ROW_WORKTREE_KEY_BYTES + 1)] {
            assert_eq!(
                drain_one(
                    &mut state,
                    &mut model,
                    one(
                        "p",
                        "p/row",
                        serde_json::json!([{
                            "worktree": worktree,
                            "text": "new",
                            "role": "Accent"
                        }]),
                    ),
                ),
                PluginDamage::None
            );
        }
        assert_eq!(
            drain_one(
                &mut state,
                &mut model,
                one("q", "p/row", serde_json::json!([])),
            ),
            PluginDamage::None
        );
        assert!(row_field_values(&state).contains_key(&(String::from("p"), String::from("ci"))));
        assert_eq!(
            drain_one(
                &mut state,
                &mut model,
                one("p", "p/missing", serde_json::json!([])),
            ),
            PluginDamage::None
        );

        state.plugins.get_mut("p").unwrap().disabled = true;
        assert_eq!(
            drain_one(
                &mut state,
                &mut model,
                event("p", 1, SessionEvent::Exit { code: Some(1) }),
            ),
            PluginDamage::SidebarContent
        );
        assert!(row_field_values(&state).is_empty());
    }

    #[test]
    fn reloading_plugin_clears_stale_row_fields() {
        let mut state = state_with(vec![row_spec("p", "ci")]);
        let mut model = FrameModel::default();
        drain_one(
            &mut state,
            &mut model,
            event(
                "p",
                1,
                SessionEvent::Message(msg(
                    "update",
                    serde_json::json!({
                        "surface": "p/row",
                        "rows": [{"worktree": "main", "text": "old", "role": "Good"}]
                    }),
                )),
            ),
        );
        assert!(!row_field_values(&state).is_empty());

        assert_eq!(
            drain_one(
                &mut state,
                &mut model,
                PluginMsg::Loaded(vec![loaded_state(row_spec("p", "ci"))]),
            ),
            PluginDamage::Structural
        );
        assert!(row_field_values(&state).is_empty());
    }

    #[test]
    fn one_shot_larger_than_budget_is_applied_whole() {
        let mut state = state_with(vec![seg_spec("p")]);
        let mut model = FrameModel::default();
        let run = thegn_svc::plugin::PluginRun {
            messages: (0..MAX_PLUGIN_MESSAGES_PER_DRAIN + 5)
                .map(|index| {
                    msg(
                        "update",
                        serde_json::json!({
                            "surface": "p/seg",
                            "view": {"spans": [{"text": format!("shot-{index}"), "role": "Default"}]}
                        }),
                    )
                })
                .collect(),
            ..Default::default()
        };
        let (tx, mut rx) = crate::plugins::plugin_channel();
        tx.send(PluginMsg::OneShot {
            plugin: "p".into(),
            invoked: false,
            run: Ok(run),
        })
        .unwrap();
        tx.send(update_message("after-shot".into())).unwrap();
        drop(tx);

        drain(&mut rx, &mut state, &mut model, None);

        assert_eq!(rx.len(), 1, "the oversized one-shot is one atomic unit");
        assert_eq!(
            statusbar_views(&state)[0].1.text_content(),
            format!("shot-{}", MAX_PLUGIN_MESSAGES_PER_DRAIN + 4)
        );

        drain(&mut rx, &mut state, &mut model, None);
        assert!(rx.is_empty());
        assert_eq!(statusbar_views(&state)[0].1.text_content(), "after-shot");
    }

    fn failed(invoked: bool, code: i32, stderr: &str) -> PluginMsg {
        PluginMsg::OneShot {
            plugin: "p".into(),
            invoked,
            run: Err(thegn_svc::plugin::PluginError::Exit {
                code: Some(code),
                stderr: stderr.into(),
            }),
        }
    }

    #[test]
    fn scheduled_one_shot_failure_reaches_the_status_line_once() {
        let mut state = state_with(vec![seg_spec("p")]);
        let mut model = FrameModel::default();

        drain_one(&mut state, &mut model, failed(false, 2, ""));
        assert!(model.status.contains("plugin p"));
        assert!(model.status.contains("exited 2"));

        model.status = "other".into();
        drain_one(&mut state, &mut model, failed(false, 2, ""));
        assert_eq!(model.status, "other");
    }

    #[test]
    fn missing_one_shot_executable_disables_plugin_and_reports_once() {
        let mut state = state_with(vec![seg_spec("p")]);
        let mut model = FrameModel::default();
        let missing = || PluginMsg::OneShot {
            plugin: "p".into(),
            invoked: false,
            run: Err(thegn_svc::plugin::PluginError::Exit {
                code: Some(127),
                stderr: String::new(),
            }),
        };

        drain_one(&mut state, &mut model, missing());
        assert!(state.plugins["p"].disabled);
        assert!(model.status.contains("executable missing"));
        assert!(model.status.contains("disabled until config reload"));

        model.status = "other".into();
        drain_one(&mut state, &mut model, missing());
        assert_eq!(model.status, "other");
    }

    #[test]
    fn spawn_enoent_is_classified_as_a_permanent_missing_executable() {
        assert!(one_shot_executable_missing(
            &thegn_svc::plugin::PluginError::Spawn(format!(
                "{}missing",
                thegn_svc::plugin::proc::MISSING_EXECUTABLE_PREFIX
            ))
        ));
        assert!(!one_shot_executable_missing(
            &thegn_svc::plugin::PluginError::Spawn("permission denied".into())
        ));
    }

    #[test]
    fn invoked_one_shot_failure_is_reported_every_time() {
        let mut state = state_with(vec![seg_spec("p")]);
        let mut model = FrameModel::default();

        drain_one(&mut state, &mut model, failed(true, 2, ""));
        model.status = "other".into();
        drain_one(&mut state, &mut model, failed(true, 2, ""));
        assert!(model.status.contains("plugin p"));
        assert!(model.status.contains("exited 2"));
    }

    #[test]
    fn one_shot_success_clears_the_remembered_failure() {
        let mut state = state_with(vec![seg_spec("p")]);
        let mut model = FrameModel::default();

        drain_one(&mut state, &mut model, failed(false, 2, ""));
        model.status = "other".into();
        drain_one(
            &mut state,
            &mut model,
            PluginMsg::OneShot {
                plugin: "p".into(),
                invoked: false,
                run: Ok(thegn_svc::plugin::PluginRun::default()),
            },
        );
        drain_one(&mut state, &mut model, failed(false, 2, ""));
        assert!(model.status.contains("plugin p"));
        assert!(model.status.contains("exited 2"));
    }

    #[test]
    fn one_shot_exit_status_never_shows_plugin_stderr() {
        let mut state = state_with(vec![seg_spec("p")]);
        let mut model = FrameModel::default();

        drain_one(&mut state, &mut model, failed(true, 1, "TOKEN=sekrit"));
        assert!(model.status.contains("exited 1"));
        assert!(!model.status.contains("sekrit"));
    }

    #[test]
    fn one_shot_failure_text_is_terminal_safe() {
        let mut state = state_with(vec![seg_spec("p")]);
        let mut model = FrameModel::default();
        drain_one(
            &mut state,
            &mut model,
            PluginMsg::OneShot {
                plugin: "p".into(),
                invoked: true,
                run: Err(thegn_svc::plugin::PluginError::Spawn(
                    "bad\u{1b}[2Jname".into(),
                )),
            },
        );
        assert!(model.status.contains("plugin p"));
        assert!(model.status.contains('\u{fffd}'));
        assert!(!model.status.contains('\u{1b}'));
    }

    #[test]
    fn update_verb_caches_a_view_and_requests_repaint() {
        let mut state = state_with(vec![seg_spec("p")]);
        let mut model = FrameModel::default();
        let repaint = drain_one(
            &mut state,
            &mut model,
            PluginMsg::Event {
                session: 1,
                plugin: "p".into(),
                event: SessionEvent::Message(msg(
                    "update",
                    serde_json::json!({
                        "surface": "p/seg",
                        "view": {"spans": [{"text": "3 mails", "role": "Default"}]}
                    }),
                )),
            },
        );
        assert_ne!(repaint, PluginDamage::None, "changed view repaints");
        let views = statusbar_views(&state);
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].0, "p label");
        assert_eq!(views[0].1.text_content(), "3 mails");
        // Equal-width content update stays on the bounded statusbar path.
        let repaint = drain_one(
            &mut state,
            &mut model,
            PluginMsg::Event {
                session: 1,
                plugin: "p".into(),
                event: SessionEvent::Message(msg(
                    "update",
                    serde_json::json!({
                        "surface": "p/seg",
                        "view": {"spans": [{"text": "4 mails", "role": "Default"}]}
                    }),
                )),
            },
        );
        assert_eq!(repaint, PluginDamage::StatusbarContent);

        // Identical update → no repaint (SurfaceCache reports unchanged).
        let repaint = drain_one(
            &mut state,
            &mut model,
            PluginMsg::Event {
                session: 1,
                plugin: "p".into(),
                event: SessionEvent::Message(msg(
                    "update",
                    serde_json::json!({
                        "surface": "p/seg",
                        "view": {"spans": [{"text": "4 mails", "role": "Default"}]}
                    }),
                )),
            },
        );
        assert_eq!(
            repaint,
            PluginDamage::None,
            "unchanged view is not a repaint"
        );

        // Coalesced updates that return to the visible view before the frame
        // boundary also emit no frame.
        let repaint = drain_messages(
            &mut state,
            &mut model,
            [
                PluginMsg::Event {
                    session: 1,
                    plugin: "p".into(),
                    event: SessionEvent::Message(msg(
                        "update",
                        serde_json::json!({
                            "surface": "p/seg",
                            "view": {"spans": [{"text": "3 mails", "role": "Default"}]}
                        }),
                    )),
                },
                PluginMsg::Event {
                    session: 1,
                    plugin: "p".into(),
                    event: SessionEvent::Message(msg(
                        "update",
                        serde_json::json!({
                            "surface": "p/seg",
                            "view": {"spans": [{"text": "4 mails", "role": "Default"}]}
                        }),
                    )),
                },
            ],
        );
        assert_eq!(repaint, PluginDamage::None);
    }

    #[test]
    fn one_shot_messages_apply_like_session_messages() {
        let mut state = state_with(vec![seg_spec("p")]);
        let mut model = FrameModel::default();
        let run = thegn_svc::plugin::PluginRun {
            messages: vec![msg(
                "update",
                serde_json::json!({
                    "surface": "p/seg",
                    "view": {"spans": [{"text": "ok", "role": "Accent"}]}
                }),
            )],
            ..Default::default()
        };
        assert_ne!(
            drain_one(
                &mut state,
                &mut model,
                PluginMsg::OneShot {
                    plugin: "p".into(),
                    invoked: false,
                    run: Ok(run)
                }
            ),
            PluginDamage::None
        );
        assert_eq!(statusbar_views(&state)[0].1.text_content(), "ok");
    }

    #[test]
    fn notify_from_a_notification_source_lands_in_the_alert_outbox() {
        let mut state = state_with(vec![spec(
            "n",
            vec![contribution(
                "src",
                ExtensionPoint::NotificationSource,
                "n/alerts",
                "N",
            )],
            Vec::new(),
        )]);
        let mut model = FrameModel::default();
        drain_one(
            &mut state,
            &mut model,
            PluginMsg::Event {
                session: 1,
                plugin: "n".into(),
                event: SessionEvent::Message(msg(
                    "notify",
                    serde_json::json!({"source": "n", "message": "build red"}),
                )),
            },
        );
        assert_eq!(state.pending_alerts.len(), 1);
        assert_eq!(state.pending_alerts[0].1.message, "build red");
        // Audit shows the grant.
        let entry = &state.plugins["n"];
        assert!(matches!(
            entry.runtime.audit_log().last().map(|e| e.decision),
            Some(thegn_core::plugin_api::AuditDecision::Granted)
        ));
    }

    #[test]
    fn alert_outbox_caps_each_plugin_without_starving_other_plugins() {
        let source = |id: &str| {
            spec(
                id,
                vec![contribution(
                    "src",
                    ExtensionPoint::NotificationSource,
                    &format!("{id}/alerts"),
                    id,
                )],
                Vec::new(),
            )
        };
        let mut state = state_with(vec![source("n"), source("m")]);
        let mut model = FrameModel::default();
        let notify = |plugin: &str| PluginMsg::Event {
            session: 1,
            plugin: plugin.into(),
            event: SessionEvent::Message(msg(
                "notify",
                serde_json::json!({"source": plugin, "message": "界".repeat(500)}),
            )),
        };

        drain_messages(
            &mut state,
            &mut model,
            (0..100).map(|_| notify("n")).chain([notify("m")]),
        );

        let n_alerts = state
            .pending_alerts
            .iter()
            .filter(|(plugin, _)| plugin == "n")
            .count();
        assert_eq!(n_alerts, MAX_PENDING_ALERTS_PER_PLUGIN);
        assert!(state.pending_alerts.iter().any(|(plugin, alert)| {
            plugin == "m" && alert.message.len() == MAX_ALERT_MESSAGE_BYTES - 1
        }));
        assert!(
            state
                .pending_alerts
                .iter()
                .all(|(_, alert)| alert.message.len() <= MAX_ALERT_MESSAGE_BYTES)
        );
    }

    fn byte_budget_state(n: usize) -> (PluginsState, Vec<String>) {
        let ids: Vec<String> = (0..n).map(|i| format!("p{i}")).collect();
        let specs = ids
            .iter()
            .map(|id| {
                spec(
                    id,
                    vec![contribution(
                        "src",
                        ExtensionPoint::NotificationSource,
                        &format!("{id}/alerts"),
                        id,
                    )],
                    Vec::new(),
                )
            })
            .collect();
        (state_with(specs), ids)
    }

    fn notify_msg(plugin: &str, message: String) -> PluginMsg {
        PluginMsg::Event {
            session: 1,
            plugin: plugin.into(),
            event: SessionEvent::Message(msg(
                "notify",
                serde_json::json!({"source": plugin, "message": message}),
            )),
        }
    }

    #[test]
    fn alert_outbox_enforces_global_byte_budget_across_plugins() {
        let (mut state, ids) = byte_budget_state(8);
        let mut model = FrameModel::default();
        let mut msgs = Vec::new();
        for id in &ids {
            for _ in 0..MAX_PENDING_ALERTS_PER_PLUGIN {
                msgs.push(notify_msg(id, "a".repeat(MAX_ALERT_MESSAGE_BYTES)));
            }
        }
        let sent = msgs.len();
        let sent_bytes: usize = ids.iter().map(|id| id.len()).sum::<usize>()
            * MAX_PENDING_ALERTS_PER_PLUGIN
            + sent * MAX_ALERT_MESSAGE_BYTES;
        assert!(
            sent_bytes > MAX_PENDING_ALERT_BYTES,
            "input must exceed the budget"
        );

        drain_messages(&mut state, &mut model, msgs);

        let admitted = state.pending_alerts.len();
        let recomputed: usize = state
            .pending_alerts
            .iter()
            .map(|(_, a)| a.source.len() + a.message.len())
            .sum::<usize>();
        assert_eq!(state.pending_alert_bytes, recomputed);
        assert!(state.pending_alert_bytes <= MAX_PENDING_ALERT_BYTES);
        assert!(admitted > 0 && admitted < sent);
        let byte_drops: usize = state.pending_alert_byte_drops.values().sum::<usize>();
        assert!(byte_drops > 0);
        assert_eq!(admitted + byte_drops, sent);
        assert!(state.pending_alert_drops.is_empty());
        // Nothing more fits: the next maximal alert would overflow the budget.
        assert!(
            state.pending_alert_bytes + MAX_ALERT_MESSAGE_BYTES + 2 > MAX_PENDING_ALERT_BYTES
                || admitted == sent
        );
    }

    #[test]
    fn alert_outbox_byte_budget_resets_after_flush() {
        let (mut state, ids) = byte_budget_state(8);
        let mut model = FrameModel::default();
        let fill: Vec<PluginMsg> = ids
            .iter()
            .flat_map(|id| {
                (0..MAX_PENDING_ALERTS_PER_PLUGIN)
                    .map(|_| notify_msg(id, "a".repeat(MAX_ALERT_MESSAGE_BYTES)))
            })
            .collect();
        drain_messages(&mut state, &mut model, fill);
        assert!(state.pending_alert_bytes > 0);

        flush_alerts_with(&mut state, |_| {});
        assert_eq!(state.pending_alert_bytes, 0);
        assert!(state.pending_alert_byte_drops.is_empty());

        drain_messages(&mut state, &mut model, [notify_msg("p0", "again".into())]);
        assert_eq!(state.pending_alerts.len(), 1);
        assert_eq!(state.pending_alert_bytes, "p0".len() + "again".len());
    }

    #[test]
    fn one_maximal_alert_always_fits_an_empty_outbox() {
        let (mut state, _) = byte_budget_state(1);
        let mut model = FrameModel::default();
        drain_messages(
            &mut state,
            &mut model,
            [notify_msg("p0", "x".repeat(MAX_ALERT_MESSAGE_BYTES * 2))],
        );
        assert_eq!(state.pending_alerts.len(), 1);
        assert!(state.pending_alert_byte_drops.is_empty());
        assert!(state.pending_alert_bytes <= MAX_PENDING_ALERT_BYTES);
    }

    #[test]
    fn initial_resident_spawn_failure_enters_restart_backoff() {
        let mut state = PluginsState::new(thegn_core::config::Config::default());
        let mut model = FrameModel::default();

        drain_one(
            &mut state,
            &mut model,
            PluginMsg::Loaded(vec![loaded_state(seg_spec("p"))]),
        );

        assert_eq!(state.plugins["p"].restarts, 1);
        assert!(state.plugins["p"].writer.is_none());
    }

    #[test]
    fn notify_without_a_notification_source_is_denied_and_audited() {
        let mut state = state_with(vec![seg_spec("p")]);
        let mut model = FrameModel::default();
        drain_one(
            &mut state,
            &mut model,
            PluginMsg::Event {
                session: 1,
                plugin: "p".into(),
                event: SessionEvent::Message(msg(
                    "notify",
                    serde_json::json!({"source": "p", "message": "sneaky"}),
                )),
            },
        );
        assert!(
            state.pending_alerts.is_empty(),
            "denied alert is not queued"
        );
        let entry = &state.plugins["p"];
        assert!(matches!(
            entry.runtime.audit_log().last().map(|e| e.decision),
            Some(thegn_core::plugin_api::AuditDecision::Denied)
        ));
    }

    #[test]
    fn state_set_then_get_round_trips_through_the_runtime() {
        let mut state = state_with(vec![seg_spec("p")]);
        let mut model = FrameModel::default();
        drain_one(
            &mut state,
            &mut model,
            PluginMsg::Event {
                session: 1,
                plugin: "p".into(),
                event: SessionEvent::Message(msg(
                    "state.set",
                    serde_json::json!({"key": "cursor", "value": 7}),
                )),
            },
        );
        let entry = state.plugins.get_mut("p").unwrap();
        let got = entry
            .runtime
            .state_get(PluginId::new("p"), "cursor")
            .unwrap();
        assert_eq!(got, Some(serde_json::json!(7)));
    }

    #[test]
    fn register_accepts_the_negotiated_contribution_idempotently() {
        let mut state = state_with(vec![seg_spec("p")]);
        let mut model = FrameModel::default();
        let c = state.plugins["p"].contributions[0].clone();
        for _ in 0..2 {
            drain_one(
                &mut state,
                &mut model,
                PluginMsg::Event {
                    session: 1,
                    plugin: "p".into(),
                    event: SessionEvent::Message(msg(
                        "register",
                        serde_json::to_value(&c).unwrap(),
                    )),
                },
            );
        }
        assert_eq!(state.plugins["p"].contributions.len(), 1);
        let audit = state.plugins["p"].runtime.audit_log();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].decision, AuditDecision::Granted);
    }

    #[test]
    fn unsupported_io_uses_the_wire_unsupported_error_code() {
        let error = rpc_error_of(PluginApiError::UnsupportedIo("network".into()));
        assert_eq!(error.code, RpcErrorCode::Unsupported);
        assert!(error.message.contains("network"));
    }

    #[test]
    fn quota_exceeded_uses_the_wire_invalid_error_code() {
        let error = rpc_error_of(PluginApiError::QuotaExceeded {
            what: "state value",
            size: 70_000,
            limit: 65_536,
        });
        assert_eq!(error.code, RpcErrorCode::Invalid);
        assert!(error.message.contains("state value"));
    }

    #[test]
    fn register_rejects_nested_params_with_typed_invalid_diagnostic() {
        let err = parse_register_contribution(serde_json::json!({
            "plugin": "hello",
            "contribution": {
                "id": "hello.seg",
                "extension_point": "StatusBarSegment",
                "label": "Hello",
                "surface": "hello.segment"
            }
        }))
        .expect_err("register params must be the flat Contribution object");

        assert_eq!(err.code, RpcErrorCode::Invalid);
        assert!(err.message.starts_with("bad contribution:"), "{err:?}");
    }

    #[test]
    fn folder_assignment_needs_the_git_scope_for_plugins() {
        let bare = seg_spec("p");
        let err = host_call_check(&bare, "folders.assign").unwrap_err();
        assert_eq!(err.code, RpcErrorCode::Denied);
        assert!(err.message.contains("Git"), "{err:?}");
        let git = spec("p", Vec::new(), vec![Scope::Git]);
        let read = spec("p", Vec::new(), vec![Scope::Read, Scope::Write]);
        assert_eq!(
            host_call_check(&read, "folders.assign").unwrap_err().code,
            RpcErrorCode::Denied
        );
        assert!(host_call_check(&git, "folders.assign").is_ok());
    }

    #[test]
    fn host_call_authorization_checks_scopes_capabilities_and_surfaces() {
        // No scopes → Denied.
        let bare = seg_spec("p");
        let err = host_call_check(&bare, "sessions.list").unwrap_err();
        assert_eq!(err.code, RpcErrorCode::Denied);
        let (mut entry, _) = build_entry(loaded_state(bare.clone()));
        let err =
            authorize_host_call(&mut entry, "sessions.list", &serde_json::Value::Null).unwrap_err();
        assert_eq!(err.code, RpcErrorCode::Denied);
        let audit = entry.runtime.audit_log().last().unwrap();
        assert_eq!(audit.decision, AuditDecision::Denied);
        assert_eq!(audit.operation, "host.call");
        assert_eq!(audit.capability.as_str(), "host:sessions.list");
        assert_eq!(audit.target, None);
        // Read scope → every read-verb plugin cap passes the scope check.
        let read = spec("p", Vec::new(), vec![Scope::Read]);
        for cap in thegn_core::plugin_api::plugin_host_call_caps() {
            let need = thegn_core::control::required_scope(
                thegn_core::capability::lookup(cap).unwrap().verb,
            );
            if need == Scope::Read {
                assert!(host_call_check(&read, cap).is_ok(), "{cap}");
            }
        }
        // A write cap needs the write scope: denied for a read-only plugin.
        let err = host_call_check(&read, "sessions.kill").unwrap_err();
        assert_eq!(err.code, RpcErrorCode::Denied);
        let mut undeclared = read.clone();
        undeclared
            .manifest
            .capabilities
            .retain(|cap| cap.as_str() != "control:sessions.list");
        assert!(undeclared.scope_set().allows(Scope::Read));
        let err = host_call_check(&undeclared, "sessions.list").unwrap_err();
        assert_eq!(err.code, RpcErrorCode::Denied);
        assert!(err.message.contains("was not declared"), "{err:?}");
        let (mut entry, _) = build_entry(loaded_state(undeclared));
        let err =
            authorize_host_call(&mut entry, "sessions.list", &serde_json::Value::Null).unwrap_err();
        assert_eq!(err.code, RpcErrorCode::Denied);
        assert_eq!(
            entry.runtime.audit_log().last().unwrap().decision,
            AuditDecision::Denied
        );
        // Exec is independent from both write and surface capabilities.
        for scopes in [vec![Scope::Read], vec![Scope::Write], vec![Scope::Git]] {
            let without_exec = spec("p", Vec::new(), scopes);
            let err = host_call_check(&without_exec, "tools.run").unwrap_err();
            assert_eq!(err.code, RpcErrorCode::Denied);
        }
        let exec = spec("p", Vec::new(), vec![Scope::Exec]);
        assert!(host_call_check(&exec, "tools.run").is_ok());
        // launch.preset has no generic control route yet and is deliberately
        // absent from the plugin surface even for an exec-scoped plugin.
        let err = host_call_check(&exec, "launch.preset").unwrap_err();
        assert_eq!(err.code, RpcErrorCode::Unsupported);
        // A read cap the generic dispatcher now serves passes.
        assert!(host_call_check(&read, "sessions.snapshot").is_ok());
        // Unknown cap → Invalid.
        let err = host_call_check(&read, "wibble.frobnicate").unwrap_err();
        assert_eq!(err.code, RpcErrorCode::Invalid);
        // Admin rows are unreachable by construction: they never list the
        // plugin surface, so even an admin-scoped plugin gets Unsupported.
        let admin = spec("p", Vec::new(), vec![Scope::Admin]);
        for cap in ["pairings.issue", "daemon.shutdown"] {
            let err = host_call_check(&admin, cap).unwrap_err();
            assert_eq!(err.code, RpcErrorCode::Unsupported, "{cap}");
        }
    }

    #[test]
    fn actions_invoke_enforces_the_mapped_scope_and_exclusions_for_the_plugin() {
        let invoke = |id: &str| serde_json::json!({ "id": id, "args": {} });
        let check = |spec: &PluginSpec, id: &str| {
            host_call_check(spec, "actions.invoke")
                .and_then(|()| host_call_args_check(spec, "actions.invoke", &invoke(id)))
        };
        // Write alone is admitted by `actions.invoke` itself but not by the
        // Git- or Admin-mapped actions behind it.
        let write = spec("p", Vec::new(), vec![Scope::Write]);
        assert!(check(&write, "mark-all-read").is_ok());
        for id in ["git-fetch", "sandbox-profile"] {
            let err = check(&write, id).unwrap_err();
            assert_eq!(err.code, RpcErrorCode::Denied, "{id}");
        }
        // The mapped capability's plugin exclusion holds for every scope, and the
        // refusal is audited like any other denied host.call.
        let all = spec(
            "p",
            Vec::new(),
            vec![Scope::Write, Scope::Git, Scope::Admin],
        );
        let err = check(&all, "sandbox-profile").unwrap_err();
        assert_eq!(err.code, RpcErrorCode::Denied);
        assert!(check(&all, "git-fetch").is_ok());
        let (mut entry, _) = build_entry(loaded_state(write));
        assert!(authorize_host_call(&mut entry, "actions.invoke", &invoke("git-fetch")).is_err());
        assert_eq!(
            entry.runtime.audit_log().last().unwrap().decision,
            AuditDecision::Denied
        );
        let permitted = invoke("mark-all-read");
        assert!(authorize_host_call(&mut entry, "actions.invoke", &permitted).is_ok());
        assert_eq!(
            entry.runtime.audit_log().last().unwrap().decision,
            AuditDecision::Granted
        );
    }

    #[test]
    fn views_get_refuses_user_level_topics_and_the_unsafe_rows_stay_excluded() {
        let read = spec("p", Vec::new(), vec![Scope::Read]);
        let topic = |topic: &str| serde_json::json!({ "topic": topic });
        for ok in ["sessions", "worktrees", "status"] {
            let checked = host_call_args_check(&read, "views.get", &topic(ok));
            assert!(checked.is_ok(), "{ok}");
        }
        for denied in ["shares", "config", "plugins"] {
            let err = host_call_args_check(&read, "views.get", &topic(denied)).unwrap_err();
            assert_eq!(err.code, RpcErrorCode::Denied, "{denied}");
        }
        let admin = spec("p", Vec::new(), vec![Scope::Admin]);
        for cap in ["info.get", "sessions.layout", "sessions.layout_update"] {
            let err = host_call_check(&admin, cap).unwrap_err();
            assert_eq!(err.code, RpcErrorCode::Unsupported, "{cap}");
        }
    }

    #[test]
    fn merge_add_audit_records_only_its_worktree_target_when_denied() {
        let target = serde_json::json!({ "worktree": "wt-a" });
        let git = spec("p", Vec::new(), vec![Scope::Git]);
        let (mut denied, _) = build_entry(loaded_state(git));
        assert!(authorize_host_call(&mut denied, "merge.add", &target).is_err());
        let audit = denied.runtime.audit_log().last().unwrap();
        assert_eq!(audit.decision, AuditDecision::Denied);
        assert_eq!(audit.target.as_deref(), Some("wt-a"));

        let bare = seg_spec("p");
        let (mut under_scoped, _) = build_entry(loaded_state(bare));
        assert!(authorize_host_call(&mut under_scoped, "merge.add", &target).is_err());
        let audit = under_scoped.runtime.audit_log().last().unwrap();
        assert_eq!(audit.decision, AuditDecision::Denied);
        assert_eq!(audit.target.as_deref(), Some("wt-a"));

        let read = spec("p", Vec::new(), vec![Scope::Read]);
        let (mut unrelated, _) = build_entry(loaded_state(read));
        authorize_host_call(
            &mut unrelated,
            "sessions.list",
            &serde_json::json!({ "secret": "must-not-be-copied" }),
        )
        .unwrap();
        assert_eq!(unrelated.runtime.audit_log().last().unwrap().target, None);
    }

    #[test]
    fn plugin_merge_add_is_denied_even_with_git_or_merge_scope() {
        let merge = spec("p", Vec::new(), vec![Scope::MergeAdd]);
        assert_eq!(
            host_call_check(&merge, "merge.add").unwrap_err().code,
            RpcErrorCode::Denied
        );
        let git = spec("p", Vec::new(), vec![Scope::Git]);
        let error = host_call_check(&git, "merge.add").unwrap_err();
        assert_eq!(error.code, RpcErrorCode::Denied);
        assert!(error.message.contains("canonical worktree and branch"));
    }

    #[test]
    fn merge_add_ambient_state_never_becomes_the_audited_target() {
        let git = spec("p", Vec::new(), vec![Scope::Git]);
        let (mut entry, _) = build_entry(loaded_state(git));

        for params in [
            serde_json::json!({ "cwd": "/ambient", "active": "wt-x", "branch": "main" }),
            serde_json::json!({ "worktree": 7 }),
            serde_json::json!({ "worktree": null }),
            serde_json::json!({ "Worktree": "wt-a" }),
            serde_json::json!(null),
        ] {
            assert!(authorize_host_call(&mut entry, "merge.add", &params).is_err());
            let audit = entry.runtime.audit_log().last().unwrap();
            assert_eq!(audit.decision, AuditDecision::Denied);
            assert_eq!(
                audit.target.as_deref(),
                params.get("worktree").and_then(serde_json::Value::as_str)
            );
        }
    }

    #[test]
    fn plugin_merge_add_denial_audits_explicit_targets_without_dispatching() {
        let git = spec("p", Vec::new(), vec![Scope::Git]);
        let (mut entry, _) = build_entry(loaded_state(git));
        entry.session = Some(7);

        for (worktree, ambient_focus) in [("wt-a", "wt-b"), ("wt-b", "wt-a")] {
            let error = authorize_host_call(
                &mut entry,
                "merge.add",
                &serde_json::json!({ "worktree": worktree, "active": ambient_focus }),
            )
            .unwrap_err();
            assert_eq!(error.code, RpcErrorCode::Denied);
        }

        let log = entry.runtime.audit_log();
        let n = log.len();
        assert_eq!(log[n - 2].decision, AuditDecision::Denied);
        assert_eq!(log[n - 1].decision, AuditDecision::Denied);
        assert_eq!(log[n - 2].target.as_deref(), Some("wt-a"));
        assert_eq!(log[n - 1].target.as_deref(), Some("wt-b"));
        assert_eq!(log[n - 2].plugin.as_str(), "p");
        assert_eq!(log[n - 1].plugin.as_str(), "p");
        assert_eq!(log[n - 2].session, Some(7));
        assert_eq!(log[n - 1].session, Some(7));
        assert!(log[n - 2].seq < log[n - 1].seq);
    }

    #[test]
    fn audit_session_records_the_resident_generation_for_granted_and_denied_calls() {
        let git = spec("p", Vec::new(), vec![Scope::Git]);
        let (mut entry, _) = build_entry(loaded_state(git));
        entry.session = Some(7);

        assert!(
            authorize_host_call(
                &mut entry,
                "merge.add",
                &serde_json::json!({ "worktree": "wt-a" }),
            )
            .is_err()
        );
        assert_eq!(entry.runtime.audit_log().last().unwrap().session, Some(7));

        entry.session = Some(8);
        assert!(
            authorize_host_call(&mut entry, "sessions.kill", &serde_json::Value::Null).is_err()
        );
        let denied = entry.runtime.audit_log().last().unwrap();
        assert_eq!(denied.session, Some(8));
        assert_eq!(denied.decision, AuditDecision::Denied);
    }

    #[test]
    fn audit_session_is_none_without_a_live_resident_session() {
        let git = spec("p", Vec::new(), vec![Scope::Git]);
        let (mut entry, _) = build_entry(loaded_state(git));

        assert!(
            authorize_host_call(
                &mut entry,
                "merge.add",
                &serde_json::json!({ "worktree": "wt-a" }),
            )
            .is_err()
        );

        assert_eq!(entry.runtime.audit_log().last().unwrap().session, None);
    }

    #[test]
    fn plugin_merge_add_targets_are_denied_including_stale_or_missing_targets() {
        let git = spec("p", Vec::new(), vec![Scope::Git]);
        let (mut entry, _) = build_entry(loaded_state(git));

        for params in [
            serde_json::json!({ "worktree": "/deleted/worktree", "branch": "feature" }),
            serde_json::json!({ "worktree": "/registered/worktree", "branch": "feature" }),
            serde_json::json!({}),
        ] {
            assert_eq!(
                authorize_host_call(&mut entry, "merge.add", &params)
                    .unwrap_err()
                    .code,
                RpcErrorCode::Denied
            );
            assert_eq!(
                entry.runtime.audit_log().last().unwrap().decision,
                AuditDecision::Denied
            );
        }
    }

    #[test]
    fn host_verb_modes_follow_the_canonical_support_matrix() {
        let resident = seg_spec("resident");
        let mut one_shot = seg_spec("one-shot");
        one_shot.mode = PluginMode::OneShot;
        for row in HOST_VERB_SUPPORT {
            assert_eq!(
                host_verb_check(&resident, row.verb).is_ok(),
                row.state == SupportState::Wired && row.modes.contains(&PluginMode::Resident),
                "resident mode drift for {}",
                row.verb.method_name()
            );
            assert_eq!(
                host_verb_check(&one_shot, row.verb).is_ok(),
                row.state == SupportState::Wired && row.modes.contains(&PluginMode::OneShot),
                "one-shot mode drift for {}",
                row.verb.method_name()
            );
        }
    }

    #[test]
    fn host_verb_since_follows_the_canonical_support_matrix() {
        for declared in [
            ApiVersion::new(0, 1, 0),
            ApiVersion::new(0, 2, 0),
            API_VERSION,
        ] {
            for mode in [PluginMode::Resident, PluginMode::OneShot] {
                let mut plugin = seg_spec("resident");
                plugin.manifest.api = declared;
                plugin.mode = mode;
                for row in HOST_VERB_SUPPORT {
                    assert_eq!(
                        host_verb_check(&plugin, row.verb).is_ok(),
                        row.state == SupportState::Wired
                            && row.modes.contains(&plugin.mode)
                            && row.since <= declared,
                        "verb {}, mode {}, declared API {}",
                        row.verb.method_name(),
                        plugin.mode.wire_name(),
                        declared
                    );
                }
            }
        }
    }

    #[test]
    fn host_verb_since_refusal_is_typed_and_names_the_versions() {
        let mut plugin = seg_spec("resident");
        plugin.manifest.api = ApiVersion::new(0, 1, 0);
        let refusal = host_verb_check(&plugin, HostVerb::StateGet)
            .expect_err("state.get was introduced after plugin API 0.1.0");
        assert_eq!(refusal.code, RpcErrorCode::Unsupported);
        assert!(refusal.message.contains("state.get"));
        assert!(refusal.message.contains("requires plugin API 0.2.0"));
        assert!(refusal.message.contains("declares 0.1.0"));

        plugin.manifest.api = ApiVersion::new(0, 2, 0);
        assert!(host_verb_check(&plugin, HostVerb::StateGet).is_ok());
    }

    #[test]
    fn reserved_io_verb_is_refused_with_a_reserved_reason() {
        let resident = seg_spec("p");
        let mut one_shot = resident.clone();
        one_shot.mode = PluginMode::OneShot;

        for spec in [&resident, &one_shot] {
            let refusal = host_verb_check(spec, HostVerb::Io)
                .expect_err("reserved io must be refused before dispatch");
            assert_eq!(refusal.code, RpcErrorCode::Unsupported);
            assert!(refusal.message.contains("io"));
            assert!(refusal.message.contains("reserved"));
        }
    }

    #[test]
    fn reserved_host_value_verb_is_refused_with_a_reserved_reason() {
        // Nothing seeds host values, so the verb must not answer `null` as if
        // it had looked something up.
        let refusal = host_verb_check(&seg_spec("p"), HostVerb::HostValue)
            .expect_err("reserved host.value must be refused before dispatch");
        assert_eq!(refusal.code, RpcErrorCode::Unsupported);
        assert!(refusal.message.contains("host.value"));
        assert!(refusal.message.contains("reserved"));
    }

    #[test]
    fn emit_wire_request_is_refused_without_a_success_shaped_noop() {
        let mut state = state_with(vec![seg_spec("p")]);
        let mut model = FrameModel::default();
        let (tx, mut rx) = crate::plugins::plugin_channel();
        let line = r#"{"id":41,"method":"emit","params":{"kind":"Timer","payload":{"tick":1}}}"#;
        let request: RpcMessage = serde_json::from_str(line).expect("public wire request");
        tx.send(PluginMsg::Event {
            session: 1,
            plugin: "p".into(),
            event: SessionEvent::Message(request),
        })
        .unwrap();
        drop(tx);

        let mut responses = Vec::new();
        drain_with_responder(&mut rx, &mut state, &mut model, None, &mut |_, response| {
            responses.push(response)
        });

        assert_eq!(responses.len(), 1);
        let error = responses[0].error.as_ref().expect("typed refusal");
        assert_eq!(error.code, RpcErrorCode::Unsupported);
        assert!(error.message.contains("emit"));
        assert!(error.message.contains("reserved"));
        assert!(state.plugins["p"].runtime.events().is_empty());
    }

    #[test]
    fn reserved_io_and_host_value_wire_requests_return_typed_unsupported() {
        let mut state = state_with(vec![seg_spec("p")]);
        let mut model = FrameModel::default();
        let (tx, mut rx) = crate::plugins::plugin_channel();
        for line in [
            r#"{"id":31,"method":"io","params":{"scheme":"network","target":"https://example.com","payload":null}}"#,
            r#"{"id":32,"method":"io","params":{"scheme":"run","target":"example-command","payload":{"args":[]}}}"#,
            r#"{"id":33,"method":"host.value","params":{"key":"worktree.path"}}"#,
        ] {
            tx.send(PluginMsg::Event {
                session: 1,
                plugin: "p".into(),
                event: SessionEvent::Message(
                    serde_json::from_str(line).expect("public reserved-verb wire request"),
                ),
            })
            .unwrap();
        }
        drop(tx);

        let mut responses = Vec::new();
        drain_with_responder(&mut rx, &mut state, &mut model, None, &mut |_, response| {
            responses.push(response)
        });

        assert_eq!(responses.len(), 3);
        for (response, (id, verb)) in
            responses
                .iter()
                .zip([(31, "io"), (32, "io"), (33, "host.value")])
        {
            assert_eq!(response.id, id);
            let error = response.error.as_ref().expect("typed unsupported error");
            assert_eq!(error.code, RpcErrorCode::Unsupported);
            assert!(error.message.contains(verb));
            assert!(error.message.contains("reserved"));
        }
        assert!(state.plugins["p"].runtime.audit_log().is_empty());
    }

    #[test]
    fn host_verb_since_blocks_a_v0_1_state_set_at_dispatch() {
        let mut plugin = seg_spec("p");
        plugin.manifest.api = ApiVersion::new(0, 1, 0);
        let mut state = state_with(vec![plugin]);
        let pid = PluginId::new("p");
        state
            .plugins
            .get_mut("p")
            .expect("plugin entry")
            .runtime
            .state_set(pid.clone(), "cursor", serde_json::json!(3))
            .expect("seed state through the runtime API");

        let mut model = FrameModel::default();
        let (tx, mut rx) = crate::plugins::plugin_channel();
        tx.send(PluginMsg::Event {
            session: 1,
            plugin: "p".into(),
            event: SessionEvent::Message(RpcMessage {
                id: Some(22),
                method: "state.set".into(),
                params: serde_json::json!({"key": "cursor", "value": 7}),
            }),
        })
        .unwrap();
        drop(tx);

        drain(&mut rx, &mut state, &mut model, None);
        assert_eq!(
            state
                .plugins
                .get_mut("p")
                .expect("plugin entry")
                .runtime
                .state_get(pid, "cursor")
                .expect("read seeded state"),
            Some(serde_json::json!(3)),
            "dispatch must refuse v0.1 state.set without mutating prior state"
        );
    }

    #[test]
    fn palette_actions_list_and_route_to_their_owner() {
        assert_eq!(
            one_shot_status("one-shot", "one-shot.hello", OneShotStart::Busy),
            "Plugin one-shot: one-shot.hello is already running"
        );
        assert_eq!(
            one_shot_status("one-shot", "one-shot.hello", OneShotStart::Failed),
            "Plugin one-shot: could not start one-shot.hello"
        );
        assert_eq!(
            one_shot_status("one-shot", "one-shot.hello", OneShotStart::Overloaded),
            format!(
                "Plugin one-shot: one-shot.hello not started: too many plugin runs in flight ({} max)",
                crate::plugins::MAX_INFLIGHT_ONE_SHOTS
            )
        );
        let mut state = state_with(vec![spec(
            "acts",
            vec![contribution(
                "acts.hello",
                ExtensionPoint::PaletteAction,
                "acts/palette",
                "Say hello",
            )],
            Vec::new(),
        )]);
        let items = palette_items(&state);
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].key, "plugin:acts:acts.hello");
        assert!(items[0].label.contains("Say hello"), "{items:?}");

        // A resident with no session reports health; writer absence must not
        // route it through one-shot execution.
        assert!(
            invoke_palette_action(&state, None, "plugin:acts:acts.hello")
                .is_some_and(|status| status.contains("not running"))
        );

        // The same missing-writer state for a configured one-shot keeps the
        // prior behavior when no host handle is available.
        let mut one_shot = spec(
            "one-shot",
            vec![contribution(
                "one-shot.hello",
                ExtensionPoint::PaletteAction,
                "one-shot/palette",
                "Say hello",
            )],
            Vec::new(),
        );
        one_shot.mode = PluginMode::OneShot;
        let one_shot_state = state_with(vec![one_shot]);
        assert_eq!(
            invoke_palette_action(&one_shot_state, None, "plugin:one-shot:one-shot.hello"),
            None
        );
        // Unknown contribution / unknown plugin answer with a status.
        assert!(
            invoke_palette_action(&state, None, "plugin:acts:nope")
                .is_some_and(|s| s.contains("no action")),
        );
        assert_eq!(invoke_palette_action(&state, None, "plugin:ghost:x"), None);
        // Disabled plugins vanish from the palette and refuse invocation.
        state.plugins.get_mut("acts").unwrap().disabled = true;
        assert!(palette_items(&state).is_empty());
        assert!(
            invoke_palette_action(&state, None, "plugin:acts:acts.hello")
                .is_some_and(|s| s.contains("disabled")),
        );
    }

    #[test]
    fn statusbar_views_are_stable_by_plugin_id_then_contribution_order() {
        let mut b = seg_spec("b-plug");
        b.manifest.contributions.push(contribution(
            "second",
            ExtensionPoint::StatusBarSegment,
            "b-plug/second",
            "b second",
        ));
        let mut state = state_with(vec![b, seg_spec("a-plug")]);
        let mut model = FrameModel::default();
        for (plugin, surface) in [
            ("b-plug", "b-plug/second"),
            ("b-plug", "b-plug/seg"),
            ("a-plug", "a-plug/seg"),
        ] {
            drain_one(
                &mut state,
                &mut model,
                PluginMsg::Event {
                    session: 1,
                    plugin: plugin.into(),
                    event: SessionEvent::Message(msg(
                        "update",
                        serde_json::json!({
                            "surface": surface,
                            "view": {"spans": [{"text": surface, "role": "Default"}]}
                        }),
                    )),
                },
            );
        }
        let views = statusbar_views(&state);
        let labels: Vec<String> = views.iter().map(|(l, _)| l.clone()).collect();
        assert_eq!(labels, ["a-plug label", "b-plug label", "b second"]);
        // The published form names each segment's plugin and carries its text,
        // in the same order the status bar draws them.
        let published: Vec<(String, String, String)> = statusbar_segments(&state)
            .into_iter()
            .map(|segment| (segment.plugin, segment.label, segment.text))
            .collect();
        assert_eq!(
            published,
            [
                ("a-plug".into(), "a-plug label".into(), "a-plug/seg".into()),
                ("b-plug".into(), "b-plug label".into(), "b-plug/seg".into()),
                ("b-plug".into(), "b second".into(), "b-plug/second".into()),
            ]
        );
        state.plugins.get_mut("b-plug").unwrap().disabled = true;
        assert_eq!(
            statusbar_segments(&state).len(),
            1,
            "a disabled plugin publishes no segment"
        );
    }

    #[test]
    fn exit_backs_off_then_disables_with_a_status_line() {
        let mut state = state_with(vec![seg_spec("p")]);
        let mut model = FrameModel::default();
        for i in 1..=3u32 {
            state.plugins.get_mut("p").unwrap().session = Some(u64::from(i));
            drain_one(
                &mut state,
                &mut model,
                PluginMsg::Event {
                    session: u64::from(i),
                    plugin: "p".into(),
                    event: SessionEvent::Exit { code: Some(1) },
                },
            );
            assert_eq!(state.plugins["p"].restarts, i);
            assert!(!state.plugins["p"].disabled);
        }
        // Fourth crash exceeds the cap: disabled + user-visible status.
        state.plugins.get_mut("p").unwrap().session = Some(4);
        drain_one(
            &mut state,
            &mut model,
            PluginMsg::Event {
                session: 4,
                plugin: "p".into(),
                event: SessionEvent::Exit { code: Some(1) },
            },
        );
        assert!(state.plugins["p"].disabled);
        assert!(model.status.contains("plugin p"), "{}", model.status);
        assert!(
            statusbar_views(&state).is_empty(),
            "disabled plugins render nothing"
        );
    }

    #[test]
    fn stale_session_exit_before_its_respawn_still_restarts() {
        let mut state = state_with(vec![seg_spec("p")]);
        let entry = state.plugins.get_mut("p").unwrap();
        entry.session = None;
        entry.retired = Some(4);
        entry.restarts = 1;
        let mut model = FrameModel::default();
        let (_tx, mut rx) = crate::plugins::plugin_channel();
        rx.inbox()
            .push("p".into(), 5, SessionEvent::Exit { code: Some(1) });

        drain_with_responder(&mut rx, &mut state, &mut model, None, &mut |_, _| {});

        assert_eq!(state.plugins["p"].restarts, 1);
        assert_eq!(state.plugins["p"].pending_exit, Some(5));
        assert_eq!(state.plugins["p"].session, None);
    }

    #[test]
    fn queued_message_from_just_exited_session_is_applied() {
        let mut state = state_with(vec![seg_spec("p")]);
        let mut model = FrameModel::default();
        let (_tx, mut rx) = crate::plugins::plugin_channel();
        rx.inbox().push(
            "p".into(),
            1,
            SessionEvent::Message(msg(
                "update",
                serde_json::json!({
                    "surface": "p/seg",
                    "view": {"spans": [{"text": "final", "role": "Default"}]}
                }),
            )),
        );
        rx.inbox()
            .push("p".into(), 1, SessionEvent::Exit { code: None });

        drain_with_responder(&mut rx, &mut state, &mut model, None, &mut |_, _| {});

        assert_eq!(statusbar_views(&state)[0].1.text_content(), "final");
        assert_eq!(state.plugins["p"].session, None);
    }

    #[test]
    fn effective_grants_cover_surfaces_state_and_notify() {
        let s = spec(
            "p",
            vec![
                contribution("a", ExtensionPoint::StatusBarSegment, "p/seg", "A"),
                contribution("b", ExtensionPoint::NotificationSource, "p/alerts", "B"),
            ],
            Vec::new(),
        );
        let neg = thegn_svc::plugin::loader::negotiate(&s).unwrap();
        let grants = effective_grants(&neg, &s);
        for want in [
            Capability::new("surface", "statusbar"),
            Capability::new("surface", "notification"),
            Capability::new("state", "p"),
            Capability::new("notify", "p"),
        ] {
            assert!(grants.contains(&want), "{want}");
        }
    }

    #[test]
    fn unknown_plugin_and_junk_are_ignored() {
        let mut state = state_with(vec![]);
        let mut model = FrameModel::default();
        // drain_one now returns PluginDamage, not bool: an unknown plugin must
        // produce NO damage at all, which is what keeps the loop idle.
        assert_eq!(
            drain_one(
                &mut state,
                &mut model,
                PluginMsg::Event {
                    session: 1,
                    plugin: "ghost".into(),
                    event: SessionEvent::Message(msg("update", serde_json::json!({}))),
                }
            ),
            PluginDamage::None
        );
        assert_eq!(
            drain_one(
                &mut state,
                &mut model,
                PluginMsg::Event {
                    session: 1,
                    plugin: "ghost".into(),
                    event: SessionEvent::Junk("println! debris".into()),
                }
            ),
            PluginDamage::None
        );
    }

    #[test]
    fn views_survive_and_render_spans() {
        // Sanity on the View plumbing the chrome consumes.
        let v = View::line([
            Span::styled("a", StyleRole::Accent),
            Span::styled("b", StyleRole::Default),
        ]);
        assert_eq!(v.text_content(), "ab");
    }

    #[test]
    fn refused_message_sets_status_naming_plugin_and_flag() {
        let mut state = PluginsState::new(thegn_core::config::Config::default());
        let mut model = FrameModel::default();
        let damage = drain_one(
            &mut state,
            &mut model,
            PluginMsg::Refused(vec![
                thegn_svc::plugin::loader::SpecProblem {
                    plugin: "untrusted-plugin".into(),
                    problem: "refused: declares network:example.com; add trusted_native = true"
                        .into(),
                    rejection_kind: None,
                },
                thegn_svc::plugin::loader::SpecProblem {
                    plugin: "second-plugin".into(),
                    problem: "refused: declares run:git; add trusted_native = true".into(),
                    rejection_kind: None,
                },
            ]),
        );
        assert!(model.status.contains("untrusted-plugin"));
        assert!(model.status.contains("failed validation"));
        assert!(model.status.contains("(+1 more)"));
        assert!(model.status.contains("`thegn plugin check`"));
        assert_ne!(damage, PluginDamage::None);
    }

    #[test]
    fn malformed_manifest_refusal_does_not_expose_source_line() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest_dir = tmp.path().join("plugins").join("bad-manifest");
        std::fs::create_dir_all(&manifest_dir).unwrap();
        let marker = "LITERAL_SECRET_marker_42";
        std::fs::write(
            manifest_dir.join("plugin.toml"),
            format!("this is not valid TOML {marker}"),
        )
        .unwrap();

        let admitted =
            thegn_svc::plugin::loader::admit(&thegn_core::config::Config::default(), tmp.path());
        let problems = admitted.startable().unwrap_err();
        assert!(problems[0].problem.contains(marker));

        let mut state = PluginsState::new(thegn_core::config::Config::default());
        let mut model = FrameModel::default();
        drain_one(&mut state, &mut model, PluginMsg::Refused(problems));

        assert!(model.status.contains("bad-manifest"));
        assert!(model.status.contains("`thegn plugin check`"));
        assert!(!model.status.contains(marker));
        assert!(model.status.len() <= 192);
    }
}

#[cfg(test)]
pub(crate) mod app_tests {
    use super::tests::{contribution, drain_one, event, loaded_state, spec, state_with};
    use super::*;
    use std::sync::MutexGuard;
    use thegn_core::channel::Channel;
    use thegn_core::plugin_api::{ApiVersion, ExtensionPoint, Span, StyleRole};

    static CHANNEL_TEST_LOCK: Mutex<()> = Mutex::new(());

    pub(crate) struct TestChannel {
        _lock: MutexGuard<'static, ()>,
        original: Channel,
    }

    impl Drop for TestChannel {
        fn drop(&mut self) {
            crate::channel_state::install(self.original);
        }
    }

    pub(crate) fn channel_guard(channel: Channel) -> TestChannel {
        let lock = CHANNEL_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let original = crate::channel_state::current();
        crate::channel_state::install(channel);
        TestChannel {
            _lock: lock,
            original,
        }
    }

    fn app_spec(plugin: &str) -> PluginSpec {
        let mut app_spec = spec(
            plugin,
            vec![
                contribution(
                    "app",
                    ExtensionPoint::AppTab,
                    &format!("{plugin}/app"),
                    "App",
                ),
                contribution(
                    "action",
                    ExtensionPoint::PaletteAction,
                    &format!("{plugin}/palette"),
                    "Open app",
                ),
                contribution(
                    "segment",
                    ExtensionPoint::StatusBarSegment,
                    &format!("{plugin}/status"),
                    "Status",
                ),
            ],
            Vec::new(),
        );
        app_spec.manifest.api = ApiVersion::new(0, 4, 0);
        app_spec
    }

    fn install_app(plugin: &str) -> PluginsState {
        crate::channel_state::install(Channel::Dev);
        let state = state_with(vec![app_spec(plugin)]);
        assert_eq!(
            state.plugins[plugin].apps.len(),
            1,
            "install_app requires the dev channel while building the fixture"
        );
        state
    }

    fn app_view(revision: u64, status: &str) -> thegn_core::plugin_app::AppView {
        thegn_core::plugin_app::AppView {
            state_scope: "default".into(),
            revision,
            root: thegn_core::plugin_app::Widget::Text {
                id: "root".into(),
                title: "Title".into(),
                text: "body".into(),
            },
            status: status.into(),
        }
    }

    pub(crate) fn test_state_with_app(
        plugin: &str,
        contribution_id: &str,
        surface: &str,
    ) -> PluginsState {
        crate::channel_state::install(Channel::Dev);
        let mut plugin_spec = app_spec(plugin);
        let app_contribution = plugin_spec
            .manifest
            .contributions
            .iter_mut()
            .find(|row| row.extension_point == ExtensionPoint::AppTab)
            .expect("app contribution fixture");
        app_contribution.id = thegn_core::plugin_api::ContributionId::new(contribution_id);
        app_contribution.surface = Some(thegn_core::plugin_api::SurfaceId::new(surface));
        let mut state = state_with(vec![plugin_spec]);
        state.loading = false;
        state
    }

    #[test]
    fn gate_app_tabs_removes_only_app_contributions_when_disallowed() {
        let _guard = channel_guard(Channel::Dev);
        let mut rows = vec![
            contribution("app", ExtensionPoint::AppTab, "p/app", "App"),
            contribution(
                "segment",
                ExtensionPoint::StatusBarSegment,
                "p/segment",
                "Segment",
            ),
        ];
        let removed = gate_app_tabs(&mut rows, false);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].id.as_str(), "app");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].extension_point, ExtensionPoint::StatusBarSegment);

        let mut allowed = vec![contribution("app", ExtensionPoint::AppTab, "p/app", "App")];
        assert!(gate_app_tabs(&mut allowed, true).is_empty());
        assert_eq!(allowed.len(), 1);
        drop(_guard);
    }

    #[test]
    fn app_grants_include_declared_background_sync_only_when_enabled() {
        let _guard = channel_guard(Channel::Dev);
        let mut enabled = app_spec("enabled");
        enabled.background = true;
        enabled
            .manifest
            .capabilities
            .push(Capability::new("background", "sync"));
        let neg = thegn_svc::plugin::loader::negotiate(&enabled).expect("manifest negotiates");
        assert!(effective_grants(&neg, &enabled).contains(&Capability::new("surface", "app")));
        assert!(effective_grants(&neg, &enabled).contains(&Capability::new("background", "sync")));

        let mut disabled = enabled;
        disabled.background = false;
        let neg = thegn_svc::plugin::loader::negotiate(&disabled).expect("manifest negotiates");
        assert!(
            !effective_grants(&neg, &disabled).contains(&Capability::new("background", "sync"))
        );
        drop(_guard);
    }

    #[test]
    fn next_app_deadline_is_none_for_idle_apps() {
        let _guard = channel_guard(Channel::Dev);
        let state = install_app("p");
        assert_eq!(state.next_app_deadline(), None);
        drop(_guard);
    }

    #[test]
    fn exit_marks_apps_unavailable_and_bumps_epoch() {
        let _guard = channel_guard(Channel::Dev);
        let mut state = install_app("p");
        let app = state.plugins["p"].apps["app"].clone();
        app.lock()
            .unwrap_or_else(|error| error.into_inner())
            .apply_view(app_view(1, "ready"))
            .unwrap();
        let old_epoch = app.lock().unwrap_or_else(|error| error.into_inner()).epoch;
        let mut model = FrameModel::default();
        drain_one(
            &mut state,
            &mut model,
            event("p", 1, SessionEvent::Exit { code: Some(1) }),
        );
        let app = app.lock().unwrap_or_else(|error| error.into_inner());
        assert_eq!(app.session, None);
        assert!(!app.ready);
        assert_eq!(app.epoch, old_epoch + 1);
        assert_eq!(
            app.view.as_ref().unwrap().status,
            "Plugin unavailable; waiting for restart"
        );
        drop(_guard);
    }

    #[test]
    fn respawn_rebinds_apps_to_the_new_generation_and_resets_revision() {
        let _guard = channel_guard(Channel::Dev);
        let mut state = install_app("p");
        let app = state.plugins["p"].apps["app"].clone();
        app.lock()
            .unwrap_or_else(|error| error.into_inner())
            .apply_view(app_view(9, "ready"))
            .unwrap();
        let (runtime, supervisor, session) = test_session();
        let writer = session.writer();
        let mut model = FrameModel::default();
        drain_one(
            &mut state,
            &mut model,
            PluginMsg::Respawned {
                plugin: "p".into(),
                session: Some(2),
                writer: Some(writer.clone()),
            },
        );
        let entry = &state.plugins["p"];
        assert_eq!(entry.session, Some(2));
        assert!(
            entry
                .focus_tickets
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty()
        );
        let app = app.lock().unwrap_or_else(|error| error.into_inner());
        assert_eq!(app.session, Some(2));
        assert_eq!(
            app.writer.as_ref().map(SessionWriter::session_token),
            Some(writer.session_token())
        );
        assert!(!app.ready);
        assert_eq!(app.view.as_ref().unwrap().revision, 0);
        assert_eq!(app.view.as_ref().unwrap().status, "Plugin restarting…");
        drop(app);
        stop_test_session(&runtime, &supervisor, session);
        drop(_guard);
    }

    #[test]
    fn response_from_a_retired_generation_is_not_routed() {
        let _guard = channel_guard(Channel::Dev);
        let mut state = install_app("p");
        state.plugins.get_mut("p").unwrap().session = Some(8);
        let app = state.plugins["p"].apps["app"].clone();
        let mut model = FrameModel::default();
        drain_one(
            &mut state,
            &mut model,
            event(
                "p",
                7,
                SessionEvent::Response(RpcResponse::ok(42, serde_json::Value::Null)),
            ),
        );
        assert!(
            !app.lock()
                .unwrap_or_else(|error| error.into_inner())
                .response_queued(7, 42)
        );
        drop(_guard);
    }

    #[test]
    fn stable_channel_loads_app_tabs() {
        let _guard = channel_guard(Channel::Stable);
        let mut state = PluginsState::new(thegn_core::config::Config::default());
        let mut model = FrameModel::default();
        drain_one(
            &mut state,
            &mut model,
            PluginMsg::Loaded(vec![loaded_state(app_spec("p"))]),
        );
        assert!(
            !state.loading,
            "the first Loaded message ends the discovery loading state"
        );
        assert_eq!(state.plugins["p"].apps.len(), 1);
        assert!(model.status.is_empty());
        drop(_guard);
    }

    #[test]
    fn app_update_with_stale_revision_is_rejected() {
        let _guard = channel_guard(Channel::Dev);
        let mut state = install_app("p");
        let app = state.plugins["p"].apps["app"].clone();
        let mut model = FrameModel::default();
        drain_one(
            &mut state,
            &mut model,
            event(
                "p",
                1,
                SessionEvent::Message(RpcMessage {
                    id: None,
                    method: "update".into(),
                    params: serde_json::json!({"surface":"p/app", "app": app_view(2, "current")}),
                }),
            ),
        );
        assert_eq!(
            app.lock()
                .unwrap_or_else(|error| error.into_inner())
                .view
                .as_ref()
                .unwrap()
                .status,
            "current"
        );
        drop(_guard);
        drain_one(
            &mut state,
            &mut model,
            event(
                "p",
                1,
                SessionEvent::Message(RpcMessage {
                    id: None,
                    method: "update".into(),
                    params: serde_json::json!({"surface":"p/app", "app": app_view(2, "stale")}),
                }),
            ),
        );
        assert_eq!(
            app.lock()
                .unwrap_or_else(|error| error.into_inner())
                .view
                .as_ref()
                .unwrap()
                .status,
            "current"
        );
    }

    #[test]
    fn app_update_for_undeclared_surface_or_other_plugin_is_rejected() {
        let _guard = channel_guard(Channel::Dev);
        let mut state = install_app("p");
        let (other, _) = build_entry(loaded_state(spec("q", Vec::new(), Vec::new())));
        state.plugins.insert("q".into(), other);
        let app = state.plugins["p"].apps["app"].clone();
        let mut model = FrameModel::default();
        drain_one(
            &mut state,
            &mut model,
            event(
                "p",
                1,
                SessionEvent::Message(RpcMessage {
                    id: None,
                    method: "update".into(),
                    params: serde_json::json!({
                        "surface":"p/status", "app": app_view(1, "wrong"),
                        "view": View::line([Span::styled("wrong", StyleRole::Default)])
                    }),
                }),
            ),
        );
        assert!(
            app.lock()
                .unwrap_or_else(|error| error.into_inner())
                .view
                .is_none()
        );
        assert!(
            statusbar_views(&state).is_empty(),
            "an AppTab payload on a non-AppTab surface must not update the statusbar"
        );
        drain_one(
            &mut state,
            &mut model,
            event(
                "q",
                1,
                SessionEvent::Message(RpcMessage {
                    id: None,
                    method: "update".into(),
                    params: serde_json::json!({"surface":"p/app", "app": app_view(1, "cross-plugin")}),
                }),
            ),
        );
        assert!(
            app.lock()
                .unwrap_or_else(|error| error.into_inner())
                .view
                .is_none(),
            "another plugin cannot write the declared app surface"
        );
        drop(_guard);
    }

    #[test]
    fn app_focus_requires_current_causal_one_use_ticket() {
        let _guard = channel_guard(Channel::Dev);
        let mut state = install_app("p");
        let navigation_epoch = state.navigation_epoch;
        let entry = state.plugins.get_mut("p").unwrap();
        entry.session = Some(7);
        let app = entry.apps["app"].clone();
        let token = "7:ticket".to_owned();
        entry
            .focus_tickets
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                token.clone(),
                FocusTicket {
                    surface: "p/app".into(),
                    session: 7,
                    epoch: navigation_epoch.wrapping_add(1),
                    deadline: std::time::Instant::now() + std::time::Duration::from_secs(5),
                },
            );
        let msg = RpcMessage {
            id: None,
            method: "update".into(),
            params: serde_json::json!({
                "surface":"p/app", "app":app_view(1,"ready"), "focus":true, "focus_ticket":token
            }),
        };
        apply_message(&mut state, "p", msg);
        assert!(
            !app.lock()
                .unwrap_or_else(|error| error.into_inner())
                .focus_requested,
            "a ticket from an earlier navigation epoch is refused"
        );
        assert!(
            state.plugins["p"]
                .focus_tickets
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty(),
            "refused tickets are consumed"
        );

        state.modal_owns_input = true;
        state.plugins["p"]
            .focus_tickets
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                "7:modal".into(),
                FocusTicket {
                    surface: "p/app".into(),
                    session: 7,
                    epoch: navigation_epoch,
                    deadline: std::time::Instant::now() + std::time::Duration::from_secs(5),
                },
            );
        let mut model = FrameModel::default();
        drain_one(
            &mut state,
            &mut model,
            event(
                "p",
                7,
                SessionEvent::Message(RpcMessage {
                    id: None,
                    method: "update".into(),
                    params: serde_json::json!({
                        "surface":"p/app", "app":app_view(2,"modal"),
                        "focus":true, "focus_ticket":"7:modal"
                    }),
                }),
            ),
        );
        assert!(
            app.lock()
                .unwrap_or_else(|error| error.into_inner())
                .focus_requested,
            "the prior turn's modal flag does not reject a reply after its palette closed"
        );
        let cfg = thegn_core::config::Config::default();
        let mut app_host = crate::apps::AppHost::from_config(&cfg);
        let mut keymap = crate::keymap::default_keymap();
        crate::handlers::plugin_apps::sync(
            &mut app_host,
            &mut state,
            &mut keymap,
            crate::keymap::Mode::Normal,
            false,
            &cfg,
        );
        assert_eq!(app_host.active_id(), Some("plugin:p:app"));
        // Switching to the app is navigation: it starts a new epoch, so later
        // tickets are minted for the current one.
        let navigation_epoch = state.navigation_epoch;
        app.lock()
            .unwrap_or_else(|error| error.into_inner())
            .focus_requested = false;
        state.modal_owns_input = false;
        state.plugins["p"]
            .focus_tickets
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                "7:ticket".into(),
                FocusTicket {
                    surface: "p/app".into(),
                    session: 7,
                    epoch: navigation_epoch,
                    deadline: std::time::Instant::now() + std::time::Duration::from_secs(5),
                },
            );
        apply_message(
            &mut state,
            "p",
            RpcMessage {
                id: None,
                method: "update".into(),
                params: serde_json::json!({
                    "surface":"p/app", "app":app_view(3,"ready"), "focus":true, "focus_ticket":"7:ticket"
                }),
            },
        );
        assert!(
            app.lock()
                .unwrap_or_else(|error| error.into_inner())
                .focus_requested
        );
        assert!(
            state.plugins["p"]
                .focus_tickets
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty()
        );
        let mut shared = app.lock().unwrap_or_else(|error| error.into_inner());
        shared.focus_requested = false;
        drop(shared);
        apply_message(
            &mut state,
            "p",
            RpcMessage {
                id: None,
                method: "update".into(),
                params: serde_json::json!({
                    "surface":"p/app", "app":app_view(4,"again"), "focus":true, "focus_ticket":"7:ticket"
                }),
            },
        );
        assert!(
            !app.lock()
                .unwrap_or_else(|error| error.into_inner())
                .focus_requested,
            "a used ticket cannot focus twice"
        );
        drop(_guard);
    }

    #[test]
    fn app_focus_from_update_is_denied_by_overlay_opened_before_sync() {
        let _guard = channel_guard(Channel::Dev);
        let mut state = install_app("p");
        state.plugins.get_mut("p").unwrap().session = Some(7);
        let navigation_epoch = state.navigation_epoch;
        let app = state.plugins["p"].apps["app"].clone();
        app.lock()
            .unwrap_or_else(|error| error.into_inner())
            .session = Some(7);
        state.plugins["p"]
            .focus_tickets
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                "7:overlay".into(),
                FocusTicket {
                    surface: "p/app".into(),
                    session: 7,
                    epoch: navigation_epoch,
                    deadline: std::time::Instant::now() + std::time::Duration::from_secs(5),
                },
            );
        let mut model = FrameModel::default();
        drain_one(
            &mut state,
            &mut model,
            event(
                "p",
                7,
                SessionEvent::Message(RpcMessage {
                    id: None,
                    method: "update".into(),
                    params: serde_json::json!({
                        "surface":"p/app", "app":app_view(1,"ready"),
                        "focus":true, "focus_ticket":"7:overlay"
                    }),
                }),
            ),
        );
        assert!(
            app.lock()
                .unwrap_or_else(|error| error.into_inner())
                .focus_requested
        );

        // The run loop applies refresh results before sync; this models a
        // result that opens a modal after the update drain and before focus.
        let cfg = thegn_core::config::Config::default();
        let mut app_host = crate::apps::AppHost::from_config(&cfg);
        let mut keymap = crate::keymap::default_keymap();
        crate::handlers::plugin_apps::sync(
            &mut app_host,
            &mut state,
            &mut keymap,
            crate::keymap::Mode::Normal,
            true,
            &cfg,
        );
        assert_eq!(app_host.active_id(), Some("work"));
        assert!(
            !app.lock()
                .unwrap_or_else(|error| error.into_inner())
                .focus_requested
        );
        crate::handlers::plugin_apps::sync(
            &mut app_host,
            &mut state,
            &mut keymap,
            crate::keymap::Mode::Normal,
            false,
            &cfg,
        );
        assert_eq!(app_host.active_id(), Some("work"));
        drop(_guard);
    }

    #[test]
    fn resident_exit_clears_focus_requested_by_its_last_update() {
        let _guard = channel_guard(Channel::Dev);
        let mut state = install_app("p");
        state.plugins.get_mut("p").unwrap().session = Some(7);
        let navigation_epoch = state.navigation_epoch;
        let app = state.plugins["p"].apps["app"].clone();
        app.lock()
            .unwrap_or_else(|error| error.into_inner())
            .session = Some(7);
        state.plugins["p"]
            .focus_tickets
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                "7:exit".into(),
                FocusTicket {
                    surface: "p/app".into(),
                    session: 7,
                    epoch: navigation_epoch,
                    deadline: std::time::Instant::now() + std::time::Duration::from_secs(5),
                },
            );
        let mut model = FrameModel::default();
        drain_one(
            &mut state,
            &mut model,
            event(
                "p",
                7,
                SessionEvent::Message(RpcMessage {
                    id: None,
                    method: "update".into(),
                    params: serde_json::json!({
                        "surface":"p/app", "app":app_view(1,"ready"),
                        "focus":true, "focus_ticket":"7:exit"
                    }),
                }),
            ),
        );
        assert!(
            app.lock()
                .unwrap_or_else(|error| error.into_inner())
                .focus_requested
        );
        drain_one(
            &mut state,
            &mut model,
            event("p", 7, SessionEvent::Exit { code: Some(1) }),
        );

        let cfg = thegn_core::config::Config::default();
        let mut app_host = crate::apps::AppHost::from_config(&cfg);
        let mut keymap = crate::keymap::default_keymap();
        crate::handlers::plugin_apps::sync(
            &mut app_host,
            &mut state,
            &mut keymap,
            crate::keymap::Mode::Normal,
            false,
            &cfg,
        );
        assert_eq!(app_host.active_id(), Some("work"));
        assert!(
            !app.lock()
                .unwrap_or_else(|error| error.into_inner())
                .focus_requested
        );
        drop(_guard);
    }

    #[test]
    fn app_focus_rejects_wrong_surface_session_and_expired_tickets() {
        let _guard = channel_guard(Channel::Dev);
        let mut state = install_app("p");
        let navigation_epoch = state.navigation_epoch;
        state.plugins.get_mut("p").unwrap().session = Some(7);
        let app = state.plugins["p"].apps["app"].clone();
        app.lock()
            .unwrap_or_else(|error| error.into_inner())
            .session = Some(7);

        let cases = [
            ("wrong surface", "other/app", 7, false),
            ("wrong session", "p/app", 6, false),
            ("expired", "p/app", 7, true),
        ];
        for (index, (name, surface, session, expired)) in cases.into_iter().enumerate() {
            let token = format!("7:{name}");
            state.plugins["p"]
                .focus_tickets
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .insert(
                    token.clone(),
                    FocusTicket {
                        surface: surface.into(),
                        session,
                        epoch: navigation_epoch,
                        deadline: if expired {
                            std::time::Instant::now() - std::time::Duration::from_secs(1)
                        } else {
                            std::time::Instant::now() + std::time::Duration::from_secs(5)
                        },
                    },
                );
            apply_message(
                &mut state,
                "p",
                RpcMessage {
                    id: None,
                    method: "update".into(),
                    params: serde_json::json!({
                        "surface":"p/app", "app":app_view(index as u64 + 1,"view"),
                        "focus":true, "focus_ticket":token
                    }),
                },
            );
            let app = app.lock().unwrap_or_else(|error| error.into_inner());
            assert!(!app.focus_requested, "{name} ticket must not focus the app");
            drop(app);
        }
        drop(_guard);
    }

    #[test]
    fn dead_resident_session_cannot_update_its_app_view() {
        let _guard = channel_guard(Channel::Dev);
        let mut state = install_app("p");
        let app = state.plugins["p"].apps["app"].clone();
        app.lock()
            .unwrap_or_else(|error| error.into_inner())
            .apply_view(app_view(1, "before exit"))
            .unwrap();
        state.plugins.get_mut("p").unwrap().session = None;
        {
            let mut app = app.lock().unwrap_or_else(|error| error.into_inner());
            app.session = None;
            app.ready = false;
        }

        apply_message(
            &mut state,
            "p",
            RpcMessage {
                id: None,
                method: "update".into(),
                params: serde_json::json!({
                    "surface":"p/app", "app":app_view(2,"late update")
                }),
            },
        );

        assert_eq!(
            app.lock()
                .unwrap_or_else(|error| error.into_inner())
                .view
                .as_ref()
                .unwrap()
                .status,
            "before exit"
        );
        drop(_guard);
    }

    #[test]
    fn palette_invoke_on_app_plugin_issues_one_ticket() {
        let _guard = channel_guard(Channel::Dev);
        let mut state = install_app("p");
        let (runtime, supervisor, session) = test_session();
        let writer = session.writer();
        let entry = state.plugins.get_mut("p").unwrap();
        entry.session = Some(7);
        entry.writer = Some(writer.clone());
        let app = entry.apps["app"].clone();
        {
            let mut app = app.lock().unwrap_or_else(|error| error.into_inner());
            app.session = Some(7);
            app.writer = Some(writer);
        }
        assert!(invoke_palette_action(&state, None, "plugin:p:action").is_some());
        let entry = &state.plugins["p"];
        assert_eq!(
            entry
                .focus_tickets
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .len(),
            1
        );
        assert_eq!(
            app.lock()
                .unwrap_or_else(|error| error.into_inner())
                .next_deadline(),
            None,
            "a hidden app request does not contribute a terminal poll deadline"
        );
        stop_test_session(&runtime, &supervisor, session);
        drop(_guard);
    }

    pub(crate) fn test_session() -> (
        tokio::runtime::Runtime,
        thegn_svc::plugin::ResidentSupervisor,
        thegn_svc::plugin::ResidentSession,
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let supervisor = thegn_svc::plugin::ResidentSupervisor::new(runtime.handle().clone());
        let executable = std::env::current_exe().expect("test executable");
        let mut env = BTreeMap::new();
        env.insert("THEGN_PLUGIN_TEST_HOLD".to_owned(), "1".to_owned());
        let args = vec![
            "--exact".to_owned(),
            "handlers::plugins::tests::resident_fixture_child".to_owned(),
        ];
        let argv = std::iter::once(executable.to_string_lossy().into_owned())
            .chain(args)
            .collect::<Vec<_>>();
        let session = thegn_svc::plugin::ResidentSession::spawn(
            &supervisor,
            "app-routing-fixture",
            &argv,
            &env,
            None,
            |_| {},
        )
        .expect("resident fixture starts");
        (runtime, supervisor, session)
    }

    pub(super) fn test_session_observing_events() -> (
        tokio::runtime::Runtime,
        thegn_svc::plugin::ResidentSupervisor,
        thegn_svc::plugin::ResidentSession,
        std::sync::mpsc::Receiver<SessionEvent>,
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let supervisor = thegn_svc::plugin::ResidentSupervisor::new(runtime.handle().clone());
        let executable = std::env::current_exe().expect("test executable");
        let mut env = BTreeMap::new();
        env.insert("THEGN_PLUGIN_TEST_ECHO".to_owned(), "1".to_owned());
        let args = vec![
            "--exact".to_owned(),
            "handlers::plugins::tests::resident_fixture_child".to_owned(),
        ];
        let argv = std::iter::once(executable.to_string_lossy().into_owned())
            .chain(args)
            .collect::<Vec<_>>();
        let (event_tx, event_rx) = std::sync::mpsc::channel();
        let session = thegn_svc::plugin::ResidentSession::spawn(
            &supervisor,
            "scan-writer-fixture",
            &argv,
            &env,
            None,
            move |event| {
                event_tx
                    .send(event)
                    .expect("test event receiver remains alive");
            },
        )
        .expect("resident fixture starts");
        (runtime, supervisor, session, event_rx)
    }

    pub(crate) fn stop_test_session(
        runtime: &tokio::runtime::Runtime,
        _supervisor: &thegn_svc::plugin::ResidentSupervisor,
        session: thegn_svc::plugin::ResidentSession,
    ) {
        session.kill();
        let mut completion = session.completion();
        runtime.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while completion.borrow().is_none() {
                    completion.changed().await.expect("completion channel");
                }
            })
            .await
            .expect("resident fixture terminates");
        });
    }

    #[test]
    fn response_for_current_generation_reaches_the_pending_app_request() {
        let _guard = channel_guard(Channel::Dev);
        let mut state = install_app("p");
        let (runtime, supervisor, session) = test_session();
        let writer = session.writer();
        let app = state.plugins["p"].apps["app"].clone();
        let pending = {
            let mut app = app.lock().unwrap_or_else(|error| error.into_inner());
            app.session = Some(7);
            app.writer = Some(writer);
            app.request_event(thegn_core::plugin_app::AppEventParams {
                surface: "p/app".into(),
                session: session.writer().session_token().into(),
                state_scope: "default".into(),
                revision: 0,
                focus_ticket: None,
                event: thegn_core::plugin_app::AppEvent::Invoke { id: "app".into() },
            })
            .expect("event admitted")
        };
        state.plugins.get_mut("p").unwrap().session = Some(7);
        state.plugins.get_mut("p").unwrap().writer = Some(session.writer());
        let mut model = FrameModel::default();
        drain_one(
            &mut state,
            &mut model,
            event(
                "p",
                7,
                SessionEvent::Response(RpcResponse::ok(pending, serde_json::Value::Null)),
            ),
        );
        assert!(
            app.lock()
                .unwrap_or_else(|error| error.into_inner())
                .response_queued(7, pending)
        );
        stop_test_session(&runtime, &supervisor, session);
        drop(_guard);
    }
}
