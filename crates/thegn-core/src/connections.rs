//! Value-free Connections action authorization.
//!
//! The host and desktop surfaces may use this contract to preview and dispatch
//! a selected connection action.  Credential material is deliberately absent
//! from every type here: credential replacement is an instruction to the
//! configured owner, not a value transported through Connections.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Which subsystem owns a connection's credentials and lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionOrigin {
    /// An account configured for a native forge or tracker client.
    NativeAccount,
    /// An MCP server configured and owned by an agent harness.
    HarnessMcp,
    /// The Thegn MCP proxy exposed to connected clients.
    ThegnMcpProxy,
}

/// A verification result safe to show without exposing response bodies or secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum VerificationStatus {
    /// Verification completed and the listed permissions were confirmed.
    Verified { permissions: Vec<String> },
    /// The provider rejected the account's authentication.
    AuthenticationFailure,
    /// Authentication worked, but one or more requested permissions were absent.
    InsufficientPermissions { missing: Vec<String> },
    /// The provider could not be reached or returned a transport failure.
    NetworkFailure,
    /// No conclusive verification result is available.
    Unknown,
}

impl VerificationStatus {
    /// Short textual form for narrow terminal and native UI rows.
    pub fn text(&self) -> &'static str {
        match self {
            Self::Verified { .. } => "verified",
            Self::AuthenticationFailure => "authentication failed",
            Self::InsufficientPermissions { .. } => "insufficient permissions",
            Self::NetworkFailure => "network unavailable",
            Self::Unknown => "status unknown",
        }
    }

    /// Whether a permission was positively observed in the last verification.
    pub fn has_permission(&self, permission: &str) -> bool {
        matches!(
            self,
            Self::Verified { permissions }
                if permissions.iter().any(|item| item == permission)
        )
    }
}

/// The last provider check for one exact account and client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VerificationRecord {
    pub identity: ConnectionIdentity,
    pub status: VerificationStatus,
    /// Unix time in milliseconds when the check completed.
    pub checked_at_ms: u64,
}

/// One configured account, together with its safe associations and last check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AccountRow {
    pub identity: ConnectionIdentity,
    pub origin: ConnectionOrigin,
    pub acting_as: String,
    pub workspaces: Vec<String>,
    pub profiles: Vec<String>,
    pub verification: Option<VerificationRecord>,
}

/// Account inventory grouped by provider. Credentials never appear in this model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AccountInventory {
    pub rows: Vec<AccountRow>,
}

impl AccountInventory {
    /// Rows for a provider in stable account/client order.
    pub fn for_provider(&self, provider: &str) -> Vec<&AccountRow> {
        let mut rows = self
            .rows
            .iter()
            .filter(|row| row.identity.provider.as_str() == provider)
            .collect::<Vec<_>>();
        rows.sort_by(|left, right| {
            (&left.identity.account, &left.identity.client)
                .cmp(&(&right.identity.account, &right.identity.client))
        });
        rows
    }

    /// Replace the check for the exact identity, leaving sibling accounts untouched.
    pub fn record_verification(&mut self, record: VerificationRecord) -> Result<(), ActionError> {
        let matches = self
            .rows
            .iter_mut()
            .enumerate()
            .filter_map(|(index, row)| (row.identity == record.identity).then_some(index))
            .collect::<Vec<_>>();
        let index = match matches.as_slice() {
            [] => return Err(ActionError::TargetNotFound),
            [index] => *index,
            _ => return Err(ActionError::AmbiguousTarget),
        };
        let Some(row) = self.rows.get_mut(index) else {
            return Err(ActionError::AmbiguousTarget);
        };
        row.verification = Some(record);
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectionIdentity {
    pub provider: String,
    pub account: String,
    pub client: String,
}

impl ConnectionIdentity {
    pub fn new(provider: &str, account: &str, client: &str) -> Result<Self, ActionError> {
        let identity = Self {
            provider: label(provider, "provider")?,
            account: label(account, "account")?,
            client: label(client, "client")?,
        };
        Ok(identity)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PermissionScope {
    pub label: String,
    pub capabilities: Vec<String>,
}

impl PermissionScope {
    pub fn new(
        scope_label: &str,
        capabilities: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Result<Self, ActionError> {
        Ok(Self {
            label: label(scope_label, "permission scope")?,
            capabilities: capabilities
                .into_iter()
                .map(|capability| label(capability.as_ref(), "capability"))
                .collect::<Result<_, _>>()?,
        })
    }

    fn display(&self) -> String {
        if self.capabilities.is_empty() {
            self.label.clone()
        } else {
            format!("{} [{}]", self.label, self.capabilities.join(", "))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    Reconnect,
    ReplaceCredential,
    Disconnect,
    Grant,
    Revoke,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case", tag = "kind", content = "id")]
pub enum ActionOwner {
    Provider(String),
    Policy(String),
}

impl ActionOwner {
    fn id(&self) -> &str {
        match self {
            Self::Provider(id) | Self::Policy(id) => id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectionTarget {
    pub identity: ConnectionIdentity,
    pub owner: ActionOwner,
    pub scope: PermissionScope,
    pub supported: Vec<ActionKind>,
}

impl ConnectionTarget {
    pub fn supports(&self, action: ActionKind) -> bool {
        self.supported.contains(&action)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActionConfirmation {
    pub identity: ConnectionIdentity,
    pub owner: ActionOwner,
    pub scope: PermissionScope,
    pub action: ActionKind,
}

impl ActionConfirmation {
    pub fn summary(&self) -> String {
        format!(
            "{} / {} via {} — {} — {}",
            self.identity.provider,
            self.identity.account,
            self.identity.client,
            action_name(self.action),
            self.scope.display()
        )
    }
}

fn action_name(action: ActionKind) -> &'static str {
    match action {
        ActionKind::Reconnect => "reconnect",
        ActionKind::ReplaceCredential => "replace credential",
        ActionKind::Disconnect => "disconnect",
        ActionKind::Grant => "grant",
        ActionKind::Revoke => "revoke",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionError {
    InvalidLabel(&'static str),
    TargetNotFound,
    AmbiguousTarget,
    TargetChanged,
    Unsupported { owner: String, action: ActionKind },
    OwnerUnavailable(String),
    Denied,
}

impl fmt::Display for ActionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLabel(what) => write!(f, "invalid {what}"),
            Self::TargetNotFound => f.write_str("selected connection no longer exists"),
            Self::AmbiguousTarget => f.write_str("selected connection is ambiguous"),
            Self::TargetChanged => f.write_str("selected connection or permission scope changed"),
            Self::Unsupported { owner, action } => {
                write!(f, "{owner} does not support {}", action_name(*action))
            }
            Self::OwnerUnavailable(owner) => write!(f, "configured owner {owner} is unavailable"),
            Self::Denied => f.write_str("configured owner denied the action"),
        }
    }
}

impl std::error::Error for ActionError {}

fn label(value: &str, what: &'static str) -> Result<String, ActionError> {
    if value.is_empty()
        || value.trim() != value
        || value.len() > 256
        || value.chars().any(|ch| ch.is_control())
        || value.contains("://")
        || value.contains(['?', '#', '&', '='])
    {
        return Err(ActionError::InvalidLabel(what));
    }
    Ok(value.to_owned())
}

pub trait ActionOwnerAdapter {
    fn id(&self) -> &str;
    fn apply(&self, confirmation: &ActionConfirmation) -> Result<(), ActionError>;
}

impl ConnectionTarget {
    fn confirmation(&self, action: ActionKind) -> Result<ActionConfirmation, ActionError> {
        if !self.supports(action) {
            return Err(ActionError::Unsupported {
                owner: self.owner.id().to_owned(),
                action,
            });
        }
        Ok(ActionConfirmation {
            identity: self.identity.clone(),
            owner: self.owner.clone(),
            scope: self.scope.clone(),
            action,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ConnectionInventory {
    pub targets: Vec<ConnectionTarget>,
}

impl ConnectionInventory {
    fn target(&self, identity: &ConnectionIdentity) -> Result<&ConnectionTarget, ActionError> {
        let mut matches = self
            .targets
            .iter()
            .filter(|target| &target.identity == identity);
        let target = matches.next().ok_or(ActionError::TargetNotFound)?;
        if matches.next().is_some() {
            return Err(ActionError::AmbiguousTarget);
        }
        Ok(target)
    }

    pub fn confirm(
        &self,
        identity: &ConnectionIdentity,
        action: ActionKind,
    ) -> Result<ActionConfirmation, ActionError> {
        self.target(identity)?.confirmation(action)
    }

    pub fn dispatch(
        &self,
        confirmation: &ActionConfirmation,
        provider: Option<&dyn ActionOwnerAdapter>,
        policy: Option<&dyn ActionOwnerAdapter>,
    ) -> Result<(), ActionError> {
        let target = self.target(&confirmation.identity)?;
        if target.owner != confirmation.owner || target.scope != confirmation.scope {
            return Err(ActionError::TargetChanged);
        }
        if !target.supports(confirmation.action) {
            return Err(ActionError::Unsupported {
                owner: target.owner.id().to_owned(),
                action: confirmation.action,
            });
        }
        let owner = match &target.owner {
            ActionOwner::Provider(id) => provider.filter(|owner| owner.id() == id),
            ActionOwner::Policy(id) => policy.filter(|owner| owner.id() == id),
        }
        .ok_or_else(|| ActionError::OwnerUnavailable(target.owner.id().to_owned()))?;
        owner.apply(confirmation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FixtureOwner {
        name: &'static str,
        calls: Mutex<Vec<ActionConfirmation>>,
        deny: bool,
    }

    impl ActionOwnerAdapter for FixtureOwner {
        fn id(&self) -> &str {
            self.name
        }

        fn apply(&self, confirmation: &ActionConfirmation) -> Result<(), ActionError> {
            if self.deny {
                return Err(ActionError::Denied);
            }
            self.calls.lock().unwrap().push(confirmation.clone());
            Ok(())
        }
    }

    fn target(account: &str, owner: ActionOwner, supported: Vec<ActionKind>) -> ConnectionTarget {
        ConnectionTarget {
            identity: ConnectionIdentity::new("linear", account, "linear-owner").unwrap(),
            owner,
            scope: PermissionScope::new("team:thegn", ["issues:read", "issues:write"]).unwrap(),
            supported,
        }
    }

    #[test]
    fn confirmation_is_exact_and_value_free() {
        let inventory = ConnectionInventory {
            targets: vec![target(
                "work",
                ActionOwner::Provider("linear-provider-owner".into()),
                vec![ActionKind::Reconnect, ActionKind::ReplaceCredential],
            )],
        };
        let identity = inventory.targets[0].identity.clone();
        let confirmation = inventory
            .confirm(&identity, ActionKind::ReplaceCredential)
            .unwrap();
        let encoded = serde_json::to_value(&confirmation).unwrap();
        let summary = confirmation.summary();
        assert!(summary.contains("linear / work via linear-owner"));
        assert!(summary.contains("team:thegn [issues:read, issues:write]"));
        assert_eq!(
            encoded,
            serde_json::json!({
                "identity": {
                    "provider": "linear",
                    "account": "work",
                    "client": "linear-owner"
                },
                "owner": {"kind": "provider", "id": "linear-provider-owner"},
                "scope": {
                    "label": "team:thegn",
                    "capabilities": ["issues:read", "issues:write"]
                },
                "action": "replace_credential"
            })
        );
    }

    #[test]
    fn identity_rejects_whitespace_and_control_normalization() {
        assert!(ConnectionIdentity::new("linear", " work ", "linear-owner").is_err());
        assert!(ConnectionIdentity::new("linear", "work\n", "linear-owner").is_err());
        assert_eq!(
            ConnectionIdentity::new("linear", "work", "linear-owner")
                .unwrap()
                .account,
            "work"
        );
    }

    #[test]
    fn supported_actions_route_to_the_configured_owner() {
        let provider = FixtureOwner {
            name: "linear-provider-owner",
            ..Default::default()
        };
        let policy = FixtureOwner {
            name: "agent-policy-owner",
            ..Default::default()
        };
        let inventory = ConnectionInventory {
            targets: vec![
                target(
                    "work",
                    ActionOwner::Provider(provider.name.into()),
                    vec![
                        ActionKind::Reconnect,
                        ActionKind::ReplaceCredential,
                        ActionKind::Disconnect,
                    ],
                ),
                target(
                    "agent",
                    ActionOwner::Policy(policy.name.into()),
                    vec![ActionKind::Grant, ActionKind::Revoke],
                ),
            ],
        };
        for (account, action) in [
            ("work", ActionKind::Reconnect),
            ("work", ActionKind::ReplaceCredential),
            ("work", ActionKind::Disconnect),
            ("agent", ActionKind::Grant),
            ("agent", ActionKind::Revoke),
        ] {
            let identity = inventory
                .targets
                .iter()
                .find(|target| target.identity.account == account)
                .unwrap()
                .identity
                .clone();
            let confirmation = inventory.confirm(&identity, action).unwrap();
            inventory
                .dispatch(&confirmation, Some(&provider), Some(&policy))
                .unwrap();
        }
        assert_eq!(provider.calls.lock().unwrap().len(), 3);
        assert_eq!(policy.calls.lock().unwrap().len(), 2);
    }

    #[test]
    fn changed_account_and_denied_owner_fail_closed() {
        let provider = FixtureOwner {
            name: "linear-provider-owner",
            deny: true,
            ..Default::default()
        };
        let identity = ConnectionIdentity::new("linear", "work", "linear-owner").unwrap();
        let mut inventory = ConnectionInventory {
            targets: vec![target(
                "work",
                ActionOwner::Provider("linear-provider-owner".into()),
                vec![ActionKind::Reconnect],
            )],
        };
        let confirmation = inventory.confirm(&identity, ActionKind::Reconnect).unwrap();
        inventory.targets[0].identity.account = "home".into();
        assert_eq!(
            inventory.dispatch(&confirmation, Some(&provider), None),
            Err(ActionError::TargetNotFound)
        );
        inventory.targets[0].identity = identity.clone();
        inventory.targets[0].scope.capabilities.pop();
        assert_eq!(
            inventory.dispatch(&confirmation, Some(&provider), None),
            Err(ActionError::TargetChanged)
        );
        inventory.targets[0].scope =
            PermissionScope::new("team:thegn", ["issues:read", "issues:write"]).unwrap();
        assert_eq!(
            inventory.dispatch(&confirmation, Some(&provider), None),
            Err(ActionError::Denied)
        );
        assert_eq!(
            inventory.confirm(&identity, ActionKind::Grant),
            Err(ActionError::Unsupported {
                owner: "linear-provider-owner".into(),
                action: ActionKind::Grant,
            })
        );
        let confirmation = inventory.confirm(&identity, ActionKind::Reconnect).unwrap();
        let policy = FixtureOwner {
            name: "agent-policy-owner",
            ..Default::default()
        };
        assert_eq!(
            inventory.dispatch(&confirmation, None, Some(&policy)),
            Err(ActionError::OwnerUnavailable(
                "linear-provider-owner".into()
            ))
        );
    }

    #[test]
    fn duplicate_identity_is_rejected_before_confirmation_or_dispatch() {
        let inventory = ConnectionInventory {
            targets: vec![
                target(
                    "work",
                    ActionOwner::Provider("linear-provider-owner".into()),
                    vec![ActionKind::Reconnect],
                ),
                target(
                    "work",
                    ActionOwner::Provider("other-provider-owner".into()),
                    vec![ActionKind::Reconnect],
                ),
            ],
        };
        let identity = inventory.targets[0].identity.clone();
        assert_eq!(
            inventory.confirm(&identity, ActionKind::Reconnect),
            Err(ActionError::AmbiguousTarget)
        );
    }

    #[test]
    fn account_inventory_keeps_multiple_linear_clients_and_exact_check_results() {
        let identity = |account: &str, client: &str| {
            ConnectionIdentity::new("linear", account, client).unwrap()
        };
        let mut inventory = AccountInventory {
            rows: [("home", "linear-cli"), ("work", "linear-owner")]
                .into_iter()
                .map(|(account, client)| AccountRow {
                    identity: identity(account, client),
                    origin: ConnectionOrigin::NativeAccount,
                    acting_as: format!("{account}@example.test"),
                    workspaces: vec!["workspace-a".into()],
                    profiles: vec!["default".into()],
                    verification: None,
                })
                .collect(),
        };

        inventory
            .record_verification(VerificationRecord {
                identity: identity("work", "linear-owner"),
                status: VerificationStatus::AuthenticationFailure,
                checked_at_ms: 1234,
            })
            .unwrap();

        let rows = inventory.for_provider("linear");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].identity.account, "home");
        assert_eq!(rows[1].identity.account, "work");
        assert_eq!(rows[0].verification, None);
        let check = rows[1].verification.as_ref().unwrap();
        assert_eq!(check.identity, identity("work", "linear-owner"));
        assert_eq!(check.status.text(), "authentication failed");
        assert_eq!(check.checked_at_ms, 1234);
    }

    #[test]
    fn verification_status_requires_positive_read_and_write_evidence() {
        let read_only = VerificationStatus::Verified {
            permissions: vec!["issues:read".into()],
        };
        assert!(read_only.has_permission("issues:read"));
        assert!(!read_only.has_permission("issues:write"));
        assert_eq!(
            VerificationStatus::InsufficientPermissions {
                missing: vec!["issues:write".into()]
            }
            .text(),
            "insufficient permissions"
        );
        assert_eq!(
            VerificationStatus::NetworkFailure.text(),
            "network unavailable"
        );
        assert_eq!(VerificationStatus::Unknown.text(), "status unknown");
    }
}
