//! `connections.act` and the Connections rows of `bindings.list` (THE-2596).
//!
//! A row names one exact account or agent-access target, its owner and its
//! permission scope. A request names the same things back, and nothing else:
//! there is no credential field anywhere on this path. The daemon rebuilds the
//! inventory, lets `thegn_core::connections` recheck that the identity, owner
//! and scope are still the ones the confirmation showed, and only then hands
//! the confirmation to the one configured owner:
//!
//! - `agent-accounts` (provider owner) signs a thegn-managed coding-agent
//!   account out by removing the login its credential home holds;
//! - `issue-accounts` (provider owner) reconnects a configured issue-tracker
//!   account by having the tracker check the credential the owner already
//!   stores;
//! - `account-binding` (policy owner) grants or revokes agent access by
//!   writing the same active-account pointer the pickers write.
//!
//! Everything else is listed as unsupported with the reason, so a client can
//! explain it instead of hiding it.
//!
//! **Threading.** The inventory is read under `with_db`; dispatch runs on
//! `spawn_blocking` without the DB lock held across the tracker's network
//! check.

use std::path::{Path, PathBuf};

use thegn_core::account::{ActiveSource, Bind};
use thegn_core::connections::{
    ActionConfirmation, ActionError, ActionKind, ActionOwner, ActionOwnerAdapter,
    ConnectionIdentity, ConnectionInventory, ConnectionTarget, PermissionScope,
};
use thegn_core::db::Db;
use thegn_svc::control::{
    BindingsReply, ConnectionAction, ConnectionActionReq, ConnectionActionState,
    ConnectionOwnerKind, ConnectionRow, ControlError, ControlResult,
};
use thegn_svc::issue::IssueError;

use super::service::DaemonService;

/// Provider owner of coding-agent credential homes.
pub(crate) const AGENT_ACCOUNT_OWNER: &str = "agent-accounts";
/// Provider owner of configured issue-tracker accounts.
pub(crate) const ISSUE_ACCOUNT_OWNER: &str = "issue-accounts";
/// Policy owner of which account a workspace's agents launch with.
pub(crate) const BINDING_POLICY_OWNER: &str = "account-binding";
/// The client name of an agent-access row: the agents, not one CLI.
const AGENTS_CLIENT: &str = "agents";

const ALL_ACTIONS: [ActionKind; 5] = [
    ActionKind::Reconnect,
    ActionKind::ReplaceCredential,
    ActionKind::Disconnect,
    ActionKind::Grant,
    ActionKind::Revoke,
];

/// How long the tracker gets to answer a reconnect before the caller is told
/// the owner is unavailable.
const RECONNECT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// One inventory target, with the reason for each action it cannot take.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    target: ConnectionTarget,
    unsupported: Vec<(ActionKind, String)>,
}

impl Entry {
    fn new(
        identity: ConnectionIdentity,
        owner: ActionOwner,
        scope: PermissionScope,
        verdicts: impl Fn(ActionKind) -> Result<(), String>,
    ) -> Self {
        let mut supported = Vec::new();
        let mut unsupported = Vec::new();
        for action in ALL_ACTIONS {
            match verdicts(action) {
                Ok(()) => supported.push(action),
                Err(reason) => unsupported.push((action, reason)),
            }
        }
        Self {
            target: ConnectionTarget {
                identity,
                owner,
                scope,
                supported,
            },
            unsupported,
        }
    }

    fn reason(&self, action: ActionKind) -> Option<&str> {
        self.unsupported
            .iter()
            .find(|(kind, _)| *kind == action)
            .map(|(_, reason)| reason.as_str())
    }

    fn row(&self) -> ConnectionRow {
        let (owner_kind, owner) = match &self.target.owner {
            ActionOwner::Provider(id) => (ConnectionOwnerKind::Provider, id.clone()),
            ActionOwner::Policy(id) => (ConnectionOwnerKind::Policy, id.clone()),
        };
        ConnectionRow {
            provider: self.target.identity.provider.clone(),
            account: self.target.identity.account.clone(),
            client: self.target.identity.client.clone(),
            owner_kind,
            owner,
            scope: self.target.scope.label.clone(),
            capabilities: self.target.scope.capabilities.clone(),
            actions: ALL_ACTIONS
                .into_iter()
                .map(|action| ConnectionActionState {
                    action: wire_action(action),
                    supported: self.target.supports(action),
                    reason: self.reason(action).map(str::to_owned),
                })
                .collect(),
        }
    }
}

fn wire_action(action: ActionKind) -> ConnectionAction {
    match action {
        ActionKind::Reconnect => ConnectionAction::Reconnect,
        ActionKind::ReplaceCredential => ConnectionAction::ReplaceCredential,
        ActionKind::Disconnect => ConnectionAction::Disconnect,
        ActionKind::Grant => ConnectionAction::Grant,
        ActionKind::Revoke => ConnectionAction::Revoke,
    }
}

fn core_action(action: ConnectionAction) -> Option<ActionKind> {
    Some(match action {
        ConnectionAction::Reconnect => ActionKind::Reconnect,
        ConnectionAction::ReplaceCredential => ActionKind::ReplaceCredential,
        ConnectionAction::Disconnect => ActionKind::Disconnect,
        ConnectionAction::Grant => ActionKind::Grant,
        ConnectionAction::Revoke => ActionKind::Revoke,
        ConnectionAction::Unknown => return None,
    })
}

/// Where `bindings.set` and the pickers write a worktree's account pointer.
fn binding_scope(slug: Option<&str>) -> (Bind, String) {
    match slug {
        Some(slug) => (Bind::Workspace, format!("workspace {slug}")),
        None => (Bind::Global, "all workspaces".to_owned()),
    }
}

/// The credential and agent-access rows of every coding-agent account.
fn agent_entries(
    cfg: &thegn_core::config::Config,
    db: &Db,
    worktree: &str,
    slug: Option<&str>,
) -> anyhow::Result<Vec<Entry>> {
    let (bind, scope_label) = binding_scope(slug);
    let mut entries = Vec::new();
    for provider in thegn_core::account::providers() {
        let active =
            thegn_core::account::active_source_checked(cfg, db, worktree, slug, provider.id)?;
        for account in thegn_core::account::list_checked(cfg, db, provider.id)? {
            // A name the contract cannot carry exactly is not offered at all.
            let (Ok(credential), Ok(access)) = (
                ConnectionIdentity::new(provider.id, &account.name, provider.id),
                ConnectionIdentity::new(provider.id, &account.name, AGENTS_CLIENT),
            ) else {
                continue;
            };
            let (managed, authed) = (account.managed, account.authed);
            let safe_home = if managed {
                matches!(
                    thegn_core::account::account_dir_checked(cfg, db, provider.id, &account.name),
                    Ok(Some(ref path)) if path == &account.dir
                )
            } else {
                true
            };
            let cli = provider.id;
            entries.push(Entry::new(
                credential,
                ActionOwner::Provider(AGENT_ACCOUNT_OWNER.into()),
                PermissionScope::new("credential home", ["agent:login"])
                    .map_err(|e| anyhow::anyhow!("credential scope: {e}"))?,
                |action| match action {
                    ActionKind::Disconnect if !authed => Err("Not signed in".into()),
                    ActionKind::Disconnect if !managed => Err(format!(
                        "thegn does not manage this credential home; sign out with the {cli} CLI"
                    )),
                    ActionKind::Disconnect if !safe_home => Err(
                        "thegn cannot verify ownership of this credential home".into(),
                    ),
                    ActionKind::Disconnect => Ok(()),
                    ActionKind::Reconnect => Err(format!(
                        "Signing in to {cli} is interactive; add or re-add the account from a terminal"
                    )),
                    ActionKind::ReplaceCredential => Err(format!(
                        "Connections never carries a credential value; sign in to {cli} again from a terminal"
                    )),
                    ActionKind::Grant | ActionKind::Revoke => {
                        Err("Agent access is decided on this account's agents row".into())
                    }
                },
            ));
            let Ok(scope) = PermissionScope::new(&scope_label, ["agent:launch"]) else {
                continue;
            };
            let selected = active.as_ref().filter(|(name, _)| *name == account.name);
            // A pin or config block that outranks the pointer this owner writes.
            let outranked = match active.as_ref().map(|(_, source)| *source) {
                Some(ActiveSource::Worktree) => Some("a pin on this worktree"),
                Some(ActiveSource::Overlay) => Some("this workspace's config"),
                _ => None,
            };
            let own_pointer = matches!(
                (selected.map(|(_, source)| *source), bind),
                (Some(ActiveSource::Workspace), Bind::Workspace)
                    | (Some(ActiveSource::Global), Bind::Global)
            );
            let inherited_same = if selected
                .is_some_and(|(_, source)| *source == ActiveSource::Workspace)
            {
                thegn_core::account::active_source_checked(cfg, db, worktree, None, provider.id)?
                    .is_some_and(|(name, _)| name == account.name)
            } else {
                false
            };
            entries.push(Entry::new(
                access,
                ActionOwner::Policy(BINDING_POLICY_OWNER.into()),
                scope,
                |action| match action {
                    ActionKind::Grant if selected.is_some() => {
                        Err("Agents here already launch with this account".into())
                    }
                    ActionKind::Grant if !authed => Err("Not signed in".into()),
                    ActionKind::Grant => match outranked {
                        Some(what) => Err(format!(
                            "The account is chosen by {what}; change it there"
                        )),
                        None => Ok(()),
                    },
                    ActionKind::Revoke if selected.is_none() => {
                        Err("Agents here do not launch with this account".into())
                    }
                    ActionKind::Revoke if !own_pointer => Err(match outranked {
                        Some(what) => format!("The account is chosen by {what}; change it there"),
                        None => "The account is the default for every workspace; choose another account here instead".into(),
                    }),
                    ActionKind::Revoke if inherited_same => Err(
                        "Clearing this workspace choice would still inherit this account globally".into(),
                    ),
                    ActionKind::Revoke => Ok(()),
                    ActionKind::Reconnect
                    | ActionKind::ReplaceCredential
                    | ActionKind::Disconnect => Err(
                        "The binding policy holds no credential; use this account's credential row"
                            .into(),
                    ),
                },
            ));
        }
    }
    Ok(entries)
}

/// The rows of the issue-tracker accounts configured for `repo_root`. Read
/// from config alone: building the inventory never touches a credential.
fn issue_entries(cfg: &thegn_core::config::Config, repo_root: &Path) -> Vec<Entry> {
    cfg.repo_issues(Some(repo_root))
        .active_accounts()
        .into_iter()
        .filter_map(|account| {
            let provider = account.provider.as_str();
            let identity = ConnectionIdentity::new(provider, &account.name, provider).ok()?;
            let scope = PermissionScope::new("issue tracker", ["issues"]).ok()?;
            Some(Entry::new(
                identity,
                ActionOwner::Provider(ISSUE_ACCOUNT_OWNER.into()),
                scope,
                |action| match action {
                    ActionKind::Reconnect if issue_verification_supported(provider) => Ok(()),
                    ActionKind::Reconnect => Err(format!(
                        "{provider} does not support credential verification"
                    )),
                    ActionKind::ReplaceCredential => Err(
                        "Connections never carries a credential value; store the new token with `thegn secret set`"
                            .into(),
                    ),
                    ActionKind::Disconnect => Err(
                        "Issue accounts are configured; set enabled = false on the account to disconnect it"
                            .into(),
                    ),
                    ActionKind::Grant | ActionKind::Revoke => {
                        Err("Issue accounts have no per-agent access policy".into())
                    }
                },
            ))
        })
        .collect()
}

fn issue_verification_supported(provider: &str) -> bool {
    provider == "linear"
}

/// Every Connections target for one worktree.
pub(crate) fn entries(
    cfg: &thegn_core::config::Config,
    db: &Db,
    worktree: &str,
    repo_root: &str,
) -> anyhow::Result<Vec<Entry>> {
    let slug = crate::run::bundle_scope_slug(db, worktree)?;
    let mut entries = agent_entries(cfg, db, worktree, slug.as_deref())?;
    entries.extend(issue_entries(cfg, Path::new(repo_root)));
    Ok(entries)
}

pub(crate) fn rows(entries: &[Entry]) -> Vec<ConnectionRow> {
    entries.iter().map(Entry::row).collect()
}

/// The exact target a request names, as the confirmation the core checks.
fn confirmation(req: &ConnectionActionReq) -> ControlResult<ActionConfirmation> {
    let invalid = |e: ActionError| ControlError::InvalidArgument(format!("connections.act: {e}"));
    let owner = match req.owner_kind {
        ConnectionOwnerKind::Provider => ActionOwner::Provider(req.owner.clone()),
        ConnectionOwnerKind::Policy => ActionOwner::Policy(req.owner.clone()),
        ConnectionOwnerKind::Unknown => {
            return Err(ControlError::InvalidArgument(
                "connections.act: unknown owner kind".into(),
            ));
        }
    };
    let action = core_action(req.action)
        .ok_or_else(|| ControlError::InvalidArgument("connections.act: unknown action".into()))?;
    Ok(ActionConfirmation {
        identity: ConnectionIdentity::new(&req.provider, &req.account, &req.client)
            .map_err(invalid)?,
        owner,
        scope: PermissionScope::new(&req.scope, &req.capabilities).map_err(invalid)?,
        action,
    })
}

/// A refusal, as a typed control error that says what to do.
fn refusal(
    error: ActionError,
    entries: &[Entry],
    confirmation: &ActionConfirmation,
) -> ControlError {
    let text = format!("connections.act: {error}");
    match error {
        ActionError::InvalidLabel(_) => ControlError::InvalidArgument(text),
        ActionError::TargetNotFound => ControlError::NotFound(text),
        ActionError::AmbiguousTarget | ActionError::TargetChanged => {
            ControlError::Conflict(format!("{text}; reopen Connections and confirm again"))
        }
        ActionError::Unsupported { .. } => {
            let reason = entries
                .iter()
                .find(|entry| entry.target.identity == confirmation.identity)
                .and_then(|entry| entry.reason(confirmation.action));
            ControlError::FailedPrecondition(match reason {
                Some(reason) => format!("{text}: {reason}"),
                None => text,
            })
        }
        ActionError::OwnerUnavailable(_) => ControlError::Unavailable(text),
        ActionError::Denied => ControlError::FailedPrecondition(text),
    }
}

/// Recheck the confirmation against `entries` and hand it to its owner.
pub(crate) fn dispatch(
    entries: &[Entry],
    confirmation: &ActionConfirmation,
    provider: Option<&dyn ActionOwnerAdapter>,
    policy: Option<&dyn ActionOwnerAdapter>,
) -> ControlResult<()> {
    let inventory = ConnectionInventory {
        targets: entries.iter().map(|entry| entry.target.clone()).collect(),
    };
    inventory
        .dispatch(confirmation, provider, policy)
        .map_err(|error| refusal(error, entries, confirmation))
}

/// The provider owner of coding-agent credential homes.
struct AgentAccountOwner<'a> {
    cfg: &'a thegn_core::config::Config,
    db: &'a crate::daemon::service::SharedDb,
}

impl ActionOwnerAdapter for AgentAccountOwner<'_> {
    fn id(&self) -> &str {
        AGENT_ACCOUNT_OWNER
    }

    fn apply(&self, confirmation: &ActionConfirmation) -> Result<(), ActionError> {
        if confirmation.action != ActionKind::Disconnect {
            return Err(ActionError::Unsupported {
                owner: AGENT_ACCOUNT_OWNER.into(),
                action: confirmation.action,
            });
        }
        let unavailable = || ActionError::OwnerUnavailable(AGENT_ACCOUNT_OWNER.into());
        let provider = thegn_core::account::provider(&confirmation.identity.provider)
            .ok_or(ActionError::TargetNotFound)?;
        let db = self.db.lock().map_err(|_| unavailable())?;
        thegn_core::account::remove_login_checked(
            self.cfg,
            &db,
            provider.id,
            &confirmation.identity.account,
        )
        .map(|_| ())
        .map_err(|_| {
            tracing::warn!(
                target: "thegn::connections",
                provider = provider.id,
                account = %confirmation.identity.account,
                "agent account sign-out failed"
            );
            unavailable()
        })
    }
}

/// The policy owner of which account a workspace's agents launch with.
struct BindingPolicyOwner<'a> {
    cfg: &'a thegn_core::config::Config,
    db: &'a crate::daemon::service::SharedDb,
    worktree: &'a str,
}

impl ActionOwnerAdapter for BindingPolicyOwner<'_> {
    fn id(&self) -> &str {
        BINDING_POLICY_OWNER
    }

    fn apply(&self, confirmation: &ActionConfirmation) -> Result<(), ActionError> {
        let unavailable = || ActionError::OwnerUnavailable(BINDING_POLICY_OWNER.into());
        let (provider, account) = (
            confirmation.identity.provider.as_str(),
            confirmation.identity.account.as_str(),
        );
        let db = self.db.lock().map_err(|_| unavailable())?;
        let slug = crate::run::bundle_scope_slug(&db, self.worktree).map_err(|_| unavailable())?;
        // The scope the confirmation showed must still be the one written.
        let (bind, label) = binding_scope(slug.as_deref());
        if label != confirmation.scope.label {
            return Err(ActionError::TargetChanged);
        }
        match confirmation.action {
            ActionKind::Grant => {
                let provider_info =
                    thegn_core::account::provider(provider).ok_or(ActionError::TargetNotFound)?;
                let accounts = thegn_core::account::list_checked(self.cfg, &db, provider_info.id)
                    .map_err(|_| unavailable())?;
                let target = accounts
                    .iter()
                    .find(|item| item.name == account)
                    .ok_or(ActionError::TargetNotFound)?;
                if !target.authed {
                    return Err(ActionError::Denied);
                }
                if let Some(slug) = slug.as_deref()
                    && self.cfg.workspace_overlay_for_key(slug).is_refused()
                {
                    return Err(ActionError::Denied);
                }
                let active = thegn_core::account::active_source_checked(
                    self.cfg,
                    &db,
                    self.worktree,
                    slug.as_deref(),
                    provider,
                )
                .map_err(|_| unavailable())?;
                if active.as_ref().is_some_and(|(name, _)| name == account) {
                    return Err(ActionError::TargetChanged);
                }
                if active.as_ref().is_some_and(|(_, source)| {
                    matches!(source, ActiveSource::Worktree | ActiveSource::Overlay)
                }) {
                    return Err(ActionError::Denied);
                }
                thegn_core::account::set_active(
                    &db,
                    bind,
                    self.worktree,
                    slug.as_deref(),
                    provider,
                    account,
                )
                .map_err(|_| unavailable())
            }
            ActionKind::Revoke => {
                let current = thegn_core::account::active_source_checked(
                    self.cfg,
                    &db,
                    self.worktree,
                    slug.as_deref(),
                    provider,
                )
                .map_err(|_| unavailable())?;
                if matches!(current, Some((_, ActiveSource::Workspace)))
                    && thegn_core::account::active_source_checked(
                        self.cfg,
                        &db,
                        self.worktree,
                        None,
                        provider,
                    )
                    .map_err(|_| unavailable())?
                    .is_some_and(|(name, _)| name == account)
                {
                    return Err(ActionError::Denied);
                }
                let cleared = thegn_core::account::clear_active(
                    &db,
                    bind,
                    self.worktree,
                    slug.as_deref(),
                    provider,
                    account,
                )
                .map_err(|_| unavailable())?;
                // Another account was bound in between: nothing of it is cleared.
                if cleared {
                    Ok(())
                } else {
                    Err(ActionError::TargetChanged)
                }
            }
            action => Err(ActionError::Unsupported {
                owner: BINDING_POLICY_OWNER.into(),
                action,
            }),
        }
    }
}

/// The provider owner of issue-tracker accounts. `verify` asks the tracker to
/// check the credential the owner already stores for one exact account.
pub(crate) struct IssueAccountOwner<V> {
    pub(crate) verify: V,
}

impl<V> ActionOwnerAdapter for IssueAccountOwner<V>
where
    V: Fn(&str, &str) -> Result<(), IssueError>,
{
    fn id(&self) -> &str {
        ISSUE_ACCOUNT_OWNER
    }

    fn apply(&self, confirmation: &ActionConfirmation) -> Result<(), ActionError> {
        if confirmation.action != ActionKind::Reconnect {
            return Err(ActionError::Unsupported {
                owner: ISSUE_ACCOUNT_OWNER.into(),
                action: confirmation.action,
            });
        }
        match (self.verify)(
            &confirmation.identity.provider,
            &confirmation.identity.account,
        ) {
            Ok(()) => Ok(()),
            Err(IssueError::Auth(_) | IssueError::PermissionDenied(_)) => Err(ActionError::Denied),
            Err(IssueError::UnknownAccount { .. }) => Err(ActionError::TargetNotFound),
            Err(IssueError::AmbiguousAccount { .. }) => Err(ActionError::AmbiguousTarget),
            // The detail of a tracker failure can quote a request; only its
            // kind is reported.
            Err(_) => Err(ActionError::OwnerUnavailable(ISSUE_ACCOUNT_OWNER.into())),
        }
    }
}

impl DaemonService {
    /// The registered repository root of `worktree`.
    async fn connections_repo_root(&self, worktree: &str) -> ControlResult<String> {
        let wanted = worktree.to_owned();
        self.with_db(move |db| {
            use thegn_core::store::WorkspaceStore;
            db.worktrees()?
                .into_iter()
                .find(|row| row.worktree == wanted)
                .map(|row| row.repo_root)
                .ok_or_else(|| anyhow::anyhow!("worktree disappeared during connections read"))
        })
        .await
    }

    /// `connections.act`: one confirmed action, through its configured owner.
    pub(crate) async fn native_connections_act(
        &self,
        req: ConnectionActionReq,
    ) -> ControlResult<BindingsReply> {
        super::native_rows::require_absolute(&req.worktree, "connections.act")?;
        self.confine_worktree(&req.worktree).await?;
        let confirmation = confirmation(&req)?;
        let repo_root = self.connections_repo_root(&req.worktree).await?;

        let cfg = self.config.clone();
        let (worktree, root) = (req.worktree.clone(), repo_root.clone());
        let entries = self
            .with_db(move |db| entries(&cfg, db, &worktree, &root))
            .await?;

        let cfg = self.config.clone();
        let db = self.db.clone();
        let runtime = tokio::runtime::Handle::current();
        let worktree = req.worktree.clone();
        let applied = confirmation.clone();
        tokio::task::spawn_blocking(move || {
            let policy = BindingPolicyOwner {
                cfg: &cfg,
                db: &db,
                worktree: &worktree,
            };
            let agents = AgentAccountOwner { cfg: &cfg, db: &db };
            let issues = IssueAccountOwner {
                verify: |provider: &str, account: &str| {
                    let root = PathBuf::from(&repo_root);
                    let issues = cfg.repo_issues(Some(&root));
                    let router =
                        thegn_svc::issue::IssueRouter::from_config_at(&issues, Some(&root));
                    runtime
                        .block_on(tokio::time::timeout(
                            RECONNECT_DEADLINE,
                            router.verify_account(provider, account),
                        ))
                        .unwrap_or(Err(IssueError::Unsupported("reconnect timed out")))
                },
            };
            // The confirmation's owner id picks the provider adapter; the core
            // still refuses unless it is the target's configured owner.
            let provider: &dyn ActionOwnerAdapter = match &applied.owner {
                ActionOwner::Provider(id) if id == ISSUE_ACCOUNT_OWNER => &issues,
                _ => &agents,
            };
            dispatch(&entries, &applied, Some(provider), Some(&policy))
        })
        .await
        .map_err(|e| ControlError::Internal(anyhow::anyhow!("connections.act task join: {e}")))??;

        tracing::info!(
            target: "thegn::connections",
            provider = %confirmation.identity.provider,
            account = %confirmation.identity.account,
            client = %confirmation.identity.client,
            action = ?confirmation.action,
            "connection action applied"
        );
        self.native_bindings_list(thegn_svc::control::BindingsQuery {
            worktree: req.worktree,
            provider: None,
            account: None,
        })
        .await
    }
}

#[cfg(test)]
#[path = "native_connections_tests.rs"]
mod tests;
