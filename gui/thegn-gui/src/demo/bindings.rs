//! Plausible bindings returned by the demo driver's existing route contract.

use thegn_proto::control_dto::{
    AccountBindings, AccountChoice, BindingsReply, ConnectionAction, ConnectionActionReq,
    ConnectionActionState, ConnectionOwnerKind, ConnectionRow, NamedBindings,
};

const ACTIONS: [ConnectionAction; 5] = [
    ConnectionAction::Reconnect,
    ConnectionAction::ReplaceCredential,
    ConnectionAction::Disconnect,
    ConnectionAction::Grant,
    ConnectionAction::Revoke,
];

/// The two rows the daemon lists for one coding-agent account: its credential
/// (provider owner) and the agents' access to it (policy owner).
fn account_rows(provider: &str, account: &str, authed: bool, bound: bool) -> [ConnectionRow; 2] {
    let row =
        |client: &str,
         owner_kind,
         owner: &str,
         scope: &str,
         capability: &str,
         verdict: &dyn Fn(ConnectionAction) -> Option<&'static str>| ConnectionRow {
            provider: provider.into(),
            account: account.into(),
            client: client.into(),
            owner_kind,
            owner: owner.into(),
            scope: scope.into(),
            capabilities: vec![capability.into()],
            actions: ACTIONS
                .into_iter()
                .map(|action| {
                    let reason = verdict(action);
                    ConnectionActionState {
                        action,
                        supported: reason.is_none(),
                        reason: reason.map(str::to_owned),
                    }
                })
                .collect(),
        };
    [
        row(
            provider,
            ConnectionOwnerKind::Provider,
            "agent-accounts",
            "credential home",
            "agent:login",
            &|action| match action {
                ConnectionAction::Disconnect if authed => None,
                ConnectionAction::Disconnect => Some("Not signed in"),
                ConnectionAction::Grant | ConnectionAction::Revoke => {
                    Some("Agent access is decided on this account's agents row")
                }
                _ => Some("Signing in is interactive; add or re-add the account from a terminal"),
            },
        ),
        row(
            "agents",
            ConnectionOwnerKind::Policy,
            "account-binding",
            "workspace demo",
            "agent:launch",
            &|action| match action {
                ConnectionAction::Grant if bound => {
                    Some("Agents here already launch with this account")
                }
                ConnectionAction::Grant if !authed => Some("Not signed in"),
                ConnectionAction::Grant => None,
                ConnectionAction::Revoke if bound => None,
                ConnectionAction::Revoke => Some("Agents here do not launch with this account"),
                _ => Some(
                    "The binding policy holds no credential; use this account's credential row",
                ),
            },
        ),
    ]
}

/// The listing after `req` is applied to `state`, as the daemon would answer.
pub fn apply(mut state: BindingsReply, req: &ConnectionActionReq) -> BindingsReply {
    for provider in &mut state.accounts {
        if provider.provider != req.provider {
            continue;
        }
        match req.action {
            ConnectionAction::Grant => provider.active = Some(req.account.clone()),
            ConnectionAction::Revoke if provider.active.as_deref() == Some(&req.account) => {
                provider.active = None;
            }
            ConnectionAction::Disconnect => {
                for account in &mut provider.accounts {
                    if account.name == req.account {
                        account.authed = false;
                    }
                }
            }
            _ => {}
        }
    }
    state.connections = connections(&state.accounts);
    state
}

pub fn connections(accounts: &[AccountBindings]) -> Vec<ConnectionRow> {
    accounts
        .iter()
        .flat_map(|provider| {
            provider.accounts.iter().flat_map(|account| {
                account_rows(
                    &provider.provider,
                    &account.name,
                    account.authed,
                    provider.active.as_deref() == Some(account.name.as_str()),
                )
            })
        })
        .collect()
}

pub fn snapshot(worktree: String) -> BindingsReply {
    let mut reply = base(worktree);
    reply.connections = connections(&reply.accounts);
    reply
}

fn base(worktree: String) -> BindingsReply {
    BindingsReply {
        worktree,
        accounts: vec![
            AccountBindings {
                provider: "claude".into(),
                active: Some("work".into()),
                accounts: vec![
                    AccountChoice {
                        name: "work".into(),
                        authed: true,
                    },
                    AccountChoice {
                        name: "personal".into(),
                        authed: true,
                    },
                ],
            },
            AccountBindings {
                provider: "codex".into(),
                active: None,
                accounts: vec![
                    AccountChoice {
                        name: "openai".into(),
                        authed: true,
                    },
                    AccountChoice {
                        name: "old-login".into(),
                        authed: false,
                    },
                ],
            },
        ],
        bundles: NamedBindings {
            active: Some("rust-dev".into()),
            names: vec!["rust-dev".into(), "web-preview".into(), "minimal".into()],
        },
        identities: NamedBindings {
            active: Some("work".into()),
            names: vec!["work".into(), "personal".into()],
        },
        verification: None,
        connections: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn demo_data_has_all_modes_and_an_active_account() {
        let s = super::snapshot("/repo/wt".into());
        assert!(s.accounts.iter().any(|a| a.active.is_some()));
        assert!(!s.bundles.names.is_empty() && !s.identities.names.is_empty());
    }

    #[test]
    fn demo_access_controls_change_only_the_named_account() {
        use thegn_proto::control_dto::{ConnectionAction, ConnectionActionReq};
        let s = super::snapshot("/repo/wt".into());
        let row = s
            .connections
            .iter()
            .find(|r| r.provider == "claude" && r.account == "personal" && r.client == "agents")
            .unwrap();
        let req = ConnectionActionReq::for_row("/repo/wt", row, ConnectionAction::Grant);
        let after = super::apply(s, &req);
        assert_eq!(after.accounts[0].active.as_deref(), Some("personal"));
        assert_eq!(after.accounts[1].active, None, "codex is untouched");
    }
}
