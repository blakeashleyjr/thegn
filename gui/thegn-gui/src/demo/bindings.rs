//! Plausible bindings returned by the demo driver's existing route contract.

use thegn_proto::control_dto::{AccountBindings, AccountChoice, BindingsReply, NamedBindings};

pub fn snapshot(worktree: String) -> BindingsReply {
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
}
