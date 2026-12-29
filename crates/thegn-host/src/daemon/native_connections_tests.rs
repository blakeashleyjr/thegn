//! Disposable-fixture tests for `connections.act` (THE-2596): exact account
//! targeting, owner routing, denied access, and no credential material in the
//! inventory or in a refusal.

use super::*;
use crate::daemon::service::tests::service_with_config;
use std::sync::Mutex;
use thegn_core::store::{AccountStore, WorkspaceStore};
use thegn_svc::control::{BindingsQuery, ControlApi};

/// What the fixture login files hold. It must never leave the credential home.
const FIXTURE_LOGIN: &str = "fixture-login-material";

struct Rig {
    _state: crate::daemon::support::IsolatedState,
    _dir: tempfile::TempDir,
    worktree: String,
    adopted: PathBuf,
    svc: DaemonService,
}

fn marker(dir: &Path) -> PathBuf {
    dir.join(thegn_core::account::provider("claude").unwrap().auth_marker)
}

/// Two thegn-managed claude accounts (`work`, `spare`), one adopted
/// (`adopted`), all signed in, and two configured linear accounts.
async fn rig() -> Rig {
    let state = crate::daemon::support::IsolatedState::new();
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap().join("app");
    let adopted = dir.path().canonicalize().unwrap().join("adopted-home");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&adopted).unwrap();
    std::fs::write(marker(&adopted), FIXTURE_LOGIN).unwrap();

    let mut cfg = thegn_core::config::Config::default();
    cfg.accounts.push(thegn_core::account::Account {
        name: "adopted".into(),
        provider: "claude".into(),
        dir: Some(adopted.display().to_string()),
    });
    for name in ["work-linear", "home-linear"] {
        cfg.issues
            .issue_accounts
            .push(thegn_core::config_issues::IssueAccount {
                name: name.into(),
                provider: thegn_core::config_issues::IssueProviderKind::Linear,
                ..Default::default()
            });
    }
    let (svc, _rx) = service_with_config(0, cfg);
    let root = repo.display().to_string();
    let registered = root.clone();
    svc.with_db(move |db| {
        db.put_workspace(&registered, "app", "repo")?;
        db.put_worktree("app/home", &registered, &registered, "main", None, None)?;
        for name in ["work", "spare"] {
            let home = thegn_core::account::create_managed_home("claude", name)?;
            std::fs::write(marker(&home), FIXTURE_LOGIN)?;
            db.put_account("claude", name, &home.display().to_string(), true, 1)?;
        }
        Ok(())
    })
    .await
    .unwrap();
    Rig {
        _state: state,
        _dir: dir,
        worktree: root,
        adopted,
        svc,
    }
}

impl Rig {
    async fn list(&self) -> BindingsReply {
        self.svc
            .bindings_list(BindingsQuery {
                worktree: self.worktree.clone(),
                provider: None,
                account: None,
            })
            .await
            .unwrap()
    }

    async fn row(&self, account: &str, client: &str) -> ConnectionRow {
        self.list()
            .await
            .connections
            .into_iter()
            .find(|row| row.account == account && row.client == client)
            .unwrap_or_else(|| panic!("no {account} via {client} row"))
    }

    async fn act(
        &self,
        account: &str,
        client: &str,
        action: ConnectionAction,
    ) -> ControlResult<BindingsReply> {
        let row = self.row(account, client).await;
        self.svc
            .connections_act(ConnectionActionReq::for_row(&self.worktree, &row, action))
            .await
    }

    async fn signed_in(&self, account: &str) -> bool {
        self.list()
            .await
            .accounts
            .into_iter()
            .find(|a| a.provider == "claude")
            .unwrap()
            .accounts
            .into_iter()
            .find(|a| a.name == account)
            .unwrap()
            .authed
    }

    async fn bound(&self) -> Option<String> {
        self.list()
            .await
            .accounts
            .into_iter()
            .find(|a| a.provider == "claude")
            .unwrap()
            .active
    }
}

fn state(row: &ConnectionRow, action: ConnectionAction) -> &ConnectionActionState {
    row.actions
        .iter()
        .find(|state| state.action == action)
        .expect("every action is listed")
}

#[tokio::test]
async fn inventory_names_owner_and_scope_and_explains_every_unsupported_action() {
    let r = rig().await;
    let reply = r.list().await;

    let credential = r.row("work", "claude").await;
    assert_eq!(credential.owner_kind, ConnectionOwnerKind::Provider);
    assert_eq!(credential.owner, AGENT_ACCOUNT_OWNER);
    assert_eq!(credential.scope, "credential home");
    assert!(state(&credential, ConnectionAction::Disconnect).supported);

    let access = r.row("work", "agents").await;
    assert_eq!(access.owner_kind, ConnectionOwnerKind::Policy);
    assert_eq!(access.owner, BINDING_POLICY_OWNER);
    assert_eq!(access.scope, "workspace app");
    assert_eq!(access.capabilities, ["agent:launch"]);
    assert!(state(&access, ConnectionAction::Grant).supported);

    let adopted = r.row("adopted", "claude").await;
    let disconnect = state(&adopted, ConnectionAction::Disconnect);
    assert!(!disconnect.supported);
    assert!(
        disconnect
            .reason
            .as_deref()
            .unwrap()
            .contains("does not manage this credential home"),
        "{disconnect:?}"
    );

    let issue = r.row("work-linear", "linear").await;
    assert_eq!(issue.owner, ISSUE_ACCOUNT_OWNER);
    assert!(state(&issue, ConnectionAction::Reconnect).supported);

    // Every row lists all five actions, and each unsupported one says why.
    for row in &reply.connections {
        assert_eq!(row.actions.len(), 5, "{row:?}");
        for action in &row.actions {
            assert_eq!(
                action.supported,
                action.reason.is_none(),
                "{} {:?}",
                row.account,
                action
            );
        }
    }

    // The inventory carries no login material and no credential path.
    let wire = serde_json::to_string(&reply).unwrap();
    assert!(!wire.contains(FIXTURE_LOGIN), "{wire}");
    assert!(!wire.contains("adopted-home"), "{wire}");
    assert!(!wire.contains("accounts/claude"), "{wire}");
    assert!(!wire.contains("://"), "{wire}");
}

#[tokio::test]
async fn disconnect_signs_out_exactly_the_confirmed_managed_account() {
    let r = rig().await;
    let reply = r
        .act("work", "claude", ConnectionAction::Disconnect)
        .await
        .unwrap();
    assert!(!r.signed_in("work").await);
    assert!(r.signed_in("spare").await, "a sibling account is untouched");
    assert!(r.signed_in("adopted").await);
    // The reply is the fresh inventory: a second disconnect is now explained.
    let row = reply
        .connections
        .iter()
        .find(|row| row.account == "work" && row.client == "claude")
        .unwrap();
    assert_eq!(
        state(row, ConnectionAction::Disconnect).reason.as_deref(),
        Some("Not signed in")
    );

    // An account thegn does not manage is refused and its login stays.
    let adopted = r.row("adopted", "claude").await;
    let error = r
        .svc
        .connections_act(ConnectionActionReq::for_row(
            &r.worktree,
            &adopted,
            ConnectionAction::Disconnect,
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ControlError::FailedPrecondition(m) if m.contains("does not manage")),
        "{error:?}"
    );
    assert_eq!(
        std::fs::read_to_string(marker(&r.adopted)).unwrap(),
        FIXTURE_LOGIN
    );
}

#[tokio::test]
async fn grant_and_revoke_write_only_the_confirmed_binding() {
    let r = rig().await;
    assert_eq!(r.bound().await, None);
    r.act("work", "agents", ConnectionAction::Grant)
        .await
        .unwrap();
    assert_eq!(r.bound().await.as_deref(), Some("work"));

    // A confirmation taken while `work` was bound, replayed after the binding
    // moved to `spare`, clears nothing.
    let stale = ConnectionActionReq::for_row(
        &r.worktree,
        &r.row("work", "agents").await,
        ConnectionAction::Revoke,
    );
    r.act("spare", "agents", ConnectionAction::Grant)
        .await
        .unwrap();
    let error = r.svc.connections_act(stale).await.unwrap_err();
    assert!(
        matches!(&error, ControlError::FailedPrecondition(m) if m.contains("do not launch")),
        "{error:?}"
    );
    assert_eq!(r.bound().await.as_deref(), Some("spare"));

    r.act("spare", "agents", ConnectionAction::Revoke)
        .await
        .unwrap();
    assert_eq!(r.bound().await, None);
}

#[tokio::test]
async fn a_changed_or_malformed_target_is_refused_before_any_owner_runs() {
    let r = rig().await;
    let row = r.row("work", "claude").await;
    let req = |edit: &dyn Fn(&mut ConnectionActionReq)| {
        let mut req = ConnectionActionReq::for_row(&r.worktree, &row, ConnectionAction::Disconnect);
        edit(&mut req);
        req
    };
    let refused =
        |req: ConnectionActionReq| async { r.svc.connections_act(req).await.unwrap_err() };

    let error = refused(req(&|q| q.scope = "every credential home".into())).await;
    assert!(matches!(error, ControlError::Conflict(_)), "{error:?}");
    let error = refused(req(&|q| q.capabilities.push("agent:launch".into()))).await;
    assert!(matches!(error, ControlError::Conflict(_)), "{error:?}");
    let error = refused(req(&|q| q.owner = ISSUE_ACCOUNT_OWNER.into())).await;
    assert!(matches!(error, ControlError::Conflict(_)), "{error:?}");
    let error = refused(req(&|q| q.owner_kind = ConnectionOwnerKind::Policy)).await;
    assert!(matches!(error, ControlError::Conflict(_)), "{error:?}");
    let error = refused(req(&|q| q.account = "wor".into())).await;
    assert!(matches!(error, ControlError::NotFound(_)), "{error:?}");
    // A label that could smuggle a value or a URL never reaches the inventory.
    for bad in [
        "work?token=abc",
        "https://tracker.invalid/work",
        "work\nspare",
    ] {
        let error = refused(req(&|q| q.account = bad.into())).await;
        assert!(
            matches!(error, ControlError::InvalidArgument(_)),
            "{bad:?}: {error:?}"
        );
    }
    let error = refused(req(&|q| q.action = ConnectionAction::Unknown)).await;
    assert!(
        matches!(error, ControlError::InvalidArgument(_)),
        "{error:?}"
    );
    let error = refused(req(&|q| q.action = ConnectionAction::Reconnect)).await;
    assert!(
        matches!(&error, ControlError::FailedPrecondition(m) if m.contains("interactive")),
        "{error:?}"
    );
    let error = refused(req(&|q| q.worktree = "/not/registered".into())).await;
    assert!(matches!(error, ControlError::NotFound(_)), "{error:?}");

    assert!(
        r.signed_in("work").await,
        "no refusal signed the account out"
    );
}

/// A disposable tracker: it records which exact account was checked and
/// answers with a fixed result.
struct Tracker {
    calls: Mutex<Vec<(String, String)>>,
    answer: fn() -> Result<(), IssueError>,
}

impl Tracker {
    fn new(answer: fn() -> Result<(), IssueError>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            answer,
        }
    }

    fn reconnect(&self, entries: &[Entry], account: &str) -> ControlResult<()> {
        let owner = IssueAccountOwner {
            verify: |provider: &str, account: &str| {
                self.calls
                    .lock()
                    .unwrap()
                    .push((provider.to_owned(), account.to_owned()));
                (self.answer)()
            },
        };
        let entry = entries
            .iter()
            .find(|entry| entry.target.identity.account == account)
            .unwrap();
        let req = ConnectionActionReq::for_row("/w", &entry.row(), ConnectionAction::Reconnect);
        dispatch(entries, &confirmation(&req).unwrap(), Some(&owner), None)
    }
}

fn tracker_entries() -> Vec<Entry> {
    let mut cfg = thegn_core::config::Config::default();
    for name in ["work-linear", "home-linear"] {
        cfg.issues
            .issue_accounts
            .push(thegn_core::config_issues::IssueAccount {
                name: name.into(),
                provider: thegn_core::config_issues::IssueProviderKind::Linear,
                ..Default::default()
            });
    }
    let dir = tempfile::tempdir().unwrap();
    issue_entries(&cfg, dir.path())
}

#[test]
fn reconnect_checks_only_the_confirmed_issue_account() {
    let entries = tracker_entries();
    let tracker = Tracker::new(|| Ok(()));
    tracker.reconnect(&entries, "work-linear").unwrap();
    assert_eq!(
        *tracker.calls.lock().unwrap(),
        [("linear".to_owned(), "work-linear".to_owned())]
    );
}

#[test]
fn a_tracker_that_denies_access_fails_closed_without_quoting_its_answer() {
    let entries = tracker_entries();
    for answer in [
        (|| {
            Err(IssueError::PermissionDenied(
                "token=fixture-login-material".into(),
            ))
        }) as fn() -> Result<(), IssueError>,
        || Err(IssueError::Auth("token=fixture-login-material".into())),
    ] {
        let tracker = Tracker::new(answer);
        let error = tracker.reconnect(&entries, "home-linear").unwrap_err();
        let ControlError::FailedPrecondition(message) = &error else {
            panic!("{error:?}")
        };
        assert!(message.contains("denied the action"), "{message}");
        assert!(!message.contains(FIXTURE_LOGIN), "{message}");
        assert_eq!(tracker.calls.lock().unwrap().len(), 1);
    }

    // Any other tracker failure is an unavailable owner, again without detail.
    let tracker = Tracker::new(|| Err(IssueError::Api("token=fixture-login-material".into())));
    let error = tracker.reconnect(&entries, "work-linear").unwrap_err();
    let ControlError::Unavailable(message) = &error else {
        panic!("{error:?}")
    };
    assert!(!message.contains(FIXTURE_LOGIN), "{message}");
}

#[test]
fn an_account_configured_twice_is_ambiguous_and_never_checked() {
    let mut entries = tracker_entries();
    entries.push(entries[0].clone());
    let tracker = Tracker::new(|| Ok(()));
    let error = tracker.reconnect(&entries, "work-linear").unwrap_err();
    assert!(matches!(error, ControlError::Conflict(_)), "{error:?}");
    assert!(tracker.calls.lock().unwrap().is_empty());
}

#[test]
fn an_owner_refuses_an_action_that_is_not_its_own() {
    // The provider owner of issue accounts cannot be made to grant access,
    // even by a confirmation that reached it.
    let entries = tracker_entries();
    let owner = IssueAccountOwner {
        verify: |_: &str, _: &str| Ok(()),
    };
    let mut granted = confirmation(&ConnectionActionReq::for_row(
        "/w",
        &entries[0].row(),
        ConnectionAction::Reconnect,
    ))
    .unwrap();
    granted.action = ActionKind::Grant;
    assert_eq!(
        owner.apply(&granted),
        Err(ActionError::Unsupported {
            owner: ISSUE_ACCOUNT_OWNER.into(),
            action: ActionKind::Grant,
        })
    );
}
