//! The provider-as-plugin registry: the loop-owned plugin state publishes
//! its live issue-provider bridges here, and the hydration workers (which
//! build an `IssueRouter` from config on their own threads) append them.
//!
//! Process-global by the same argument as `ci_refresh`'s health map: the
//! producers (the plugins drain) and consumers (hydration, `cmd/kaneo`-style
//! CLI paths) share no other state, and the registry is a snapshot — a dead
//! plugin's bridge errors on send, and the drain removes it on `Exit`.

use std::sync::{Arc, Mutex, OnceLock};

use thegn_core::issue::{Issue, IssueDetail, IssueDraft, IssueFilter, IssuePatch};
use thegn_svc::issue::{IssueBackend, IssueCaps, IssueError};
use thegn_svc::plugin::{PluginIssueBackend, ProviderBridge};

/// One live plugin issue provider: `(plugin id, account label, bridge, caps)`.
type Row = (String, String, Arc<ProviderBridge>, IssueCaps);

fn registry() -> &'static Mutex<Vec<Row>> {
    static REG: OnceLock<Mutex<Vec<Row>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(Vec::new()))
}

fn plugin_allowed_by_scope(
    cfg: &thegn_core::config::IssuesConfig,
    plugin: &str,
    label: &str,
    route_account: &str,
) -> bool {
    !cfg.accounts_restricted
        || cfg
            .account_scope_names
            .iter()
            .any(|name| name == plugin || name == label || name == route_account)
        || cfg.active_accounts().iter().any(|allowed| {
            allowed.name == plugin || allowed.name == label || allowed.name == route_account
        })
}

/// Guard a router-held adapter against use after its bridge is removed from
/// the published provider set.
struct LiveBackend {
    inner: PluginIssueBackend,
    bridge: Arc<ProviderBridge>,
}

impl LiveBackend {
    fn ensure_live(&self) -> Result<(), IssueError> {
        let reg = registry().lock().unwrap_or_else(|e| e.into_inner());
        if reg.iter().any(|row| Arc::ptr_eq(&row.2, &self.bridge)) {
            Ok(())
        } else {
            Err(IssueError::Api(
                "plugin issue provider handle is stale: the plugin was reloaded, restarted or removed"
                    .into(),
            ))
        }
    }
}

impl IssueBackend for LiveBackend {
    fn provider_id(&self) -> &str {
        self.inner.provider_id()
    }

    fn caps(&self) -> IssueCaps {
        self.inner.caps()
    }

    fn list_issues<'a>(
        &'a self,
        filter: &'a IssueFilter,
    ) -> futures::future::BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
        Box::pin(async move {
            self.ensure_live()?;
            self.inner.list_issues(filter).await
        })
    }

    fn get_issue<'a>(
        &'a self,
        id: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<IssueDetail, IssueError>> {
        Box::pin(async move {
            self.ensure_live()?;
            self.inner.get_issue(id).await
        })
    }

    fn create_issue<'a>(
        &'a self,
        draft: &'a IssueDraft,
    ) -> futures::future::BoxFuture<'a, Result<Issue, IssueError>> {
        Box::pin(async move {
            self.ensure_live()?;
            self.inner.create_issue(draft).await
        })
    }

    fn update_issue<'a>(
        &'a self,
        id: &'a str,
        patch: &'a IssuePatch,
    ) -> futures::future::BoxFuture<'a, Result<Issue, IssueError>> {
        Box::pin(async move {
            self.ensure_live()?;
            self.inner.update_issue(id, patch).await
        })
    }

    fn search<'a>(
        &'a self,
        query: &'a str,
        limit: usize,
    ) -> futures::future::BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
        Box::pin(async move {
            self.ensure_live()?;
            self.inner.search(query, limit).await
        })
    }

    fn add_comment<'a>(
        &'a self,
        id: &'a str,
        body: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<(), IssueError>> {
        Box::pin(async move {
            self.ensure_live()?;
            self.inner.add_comment(id, body).await
        })
    }

    fn attach_label<'a>(
        &'a self,
        id: &'a str,
        label: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<(), IssueError>> {
        Box::pin(async move {
            self.ensure_live()?;
            self.inner.attach_label(id, label).await
        })
    }

    fn detach_label<'a>(
        &'a self,
        id: &'a str,
        label: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<(), IssueError>> {
        Box::pin(async move {
            self.ensure_live()?;
            self.inner.detach_label(id, label).await
        })
    }
}

/// Replace the published set (the drain calls this after Loaded/Exit/reload).
pub(crate) fn set_issue_providers(rows: Vec<Row>) {
    let mut reg = registry().lock().unwrap_or_else(|e| e.into_inner());
    *reg = rows;
}

/// Fresh backends over the live bridges, one per registered provider. Each
/// call constructs new adapters (they are thin: an `Arc` clone + an owned
/// immutable id), so a router built on any thread gets the current set and
/// dropping an old router releases its generation's identity.
#[cfg(test)]
pub(crate) fn issue_backends() -> Vec<(String, Box<dyn IssueBackend>)> {
    issue_backends_with_ids()
        .into_iter()
        .map(|(_, account, backend)| (account, backend))
        .collect()
}

#[cfg(test)]
fn issue_backends_with_ids() -> Vec<(String, String, Box<dyn IssueBackend>)> {
    let reg = registry().lock().unwrap_or_else(|e| e.into_inner());
    reg.iter()
        .filter_map(|(plugin, account, bridge, caps)| {
            let backend = match PluginIssueBackend::new(bridge.clone(), plugin, *caps) {
                Ok(backend) => backend,
                Err(error) => {
                    tracing::warn!(plugin, error = %error, "rejecting invalid plugin issue namespace");
                    return None;
                }
            };
            Some((
                plugin.clone(),
                account.clone(),
                Box::new(LiveBackend {
                    inner: backend,
                    bridge: bridge.clone(),
                }) as Box<dyn IssueBackend>,
            ))
        })
    .collect()
}

/// Append every registered plugin issue provider that `cfg`'s repo account
/// scope admits to `router`. Repo account restrictions filter plugin
/// providers exactly as they filter configured accounts, in every process.
pub(crate) fn extend_issue_router(
    router: &mut thegn_svc::issue::IssueRouter,
    cfg: &thegn_core::config::IssuesConfig,
) {
    extend_issue_router_from_rows(
        router,
        cfg,
        &registry().lock().unwrap_or_else(|e| e.into_inner()),
    );
}

fn extend_issue_router_from_rows(
    router: &mut thegn_svc::issue::IssueRouter,
    cfg: &thegn_core::config::IssuesConfig,
    rows: &[Row],
) {
    for (plugin, account, backend) in scoped_plugin_backends(cfg, rows) {
        let route_account = format!("plugin-{plugin}");
        if let Err(error) =
            router.push_backend_with_display_account(route_account, account, backend)
        {
            tracing::warn!(error = %error, "rejecting invalid issue provider registration");
        }
    }
}

pub(crate) fn issue_backends_for_scope(
    cfg: &thegn_core::config::IssuesConfig,
) -> Vec<(String, Box<dyn IssueBackend>)> {
    scoped_plugin_backends(cfg, &registry().lock().unwrap_or_else(|e| e.into_inner()))
        .into_iter()
        .map(|(_, account, backend)| (account, backend))
        .collect()
}

fn scoped_plugin_backends(
    cfg: &thegn_core::config::IssuesConfig,
    rows: &[Row],
) -> Vec<(String, String, Box<dyn IssueBackend>)> {
    let mut out = Vec::new();
    for (plugin, account, bridge, caps) in rows {
        let route_account = format!("plugin-{plugin}");
        if !plugin_allowed_by_scope(cfg, plugin, account, &route_account) {
            continue;
        }
        match PluginIssueBackend::new(bridge.clone(), plugin, *caps) {
            Ok(backend) => out.push((
                plugin.clone(),
                account.clone(),
                Box::new(LiveBackend {
                    inner: backend,
                    bridge: bridge.clone(),
                }) as Box<dyn IssueBackend>,
            )),
            Err(error) => {
                tracing::warn!(plugin, error = %error, "rejecting invalid plugin issue namespace")
            }
        }
    }
    out
}

/// Build the daemon's issue router from config and the current plugin snapshot.
pub(crate) fn daemon_issue_router(
    cfg: &thegn_core::config::IssuesConfig,
) -> thegn_svc::issue::IssueRouter {
    let mut router = thegn_svc::issue::IssueRouter::from_config(cfg);
    extend_issue_router(&mut router, cfg);
    router
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::{IssueCaps, ProviderBridge, set_issue_providers};
    use std::sync::{Mutex, MutexGuard, OnceLock};

    pub(crate) fn lock_registry() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn clear_registry() {
        set_issue_providers(Vec::new());
    }

    pub(crate) fn register_provider() {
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
        let bridge = ProviderBridge::new(session.writer(), std::time::Duration::from_millis(50));
        session.kill();
        assert!(
            runtime
                .block_on(supervisor.shutdown_until(
                    tokio::time::Instant::now() + std::time::Duration::from_secs(3)
                ))
                .is_settled()
        );
        set_issue_providers(vec![(
            "fixture".into(),
            "Fixture tracker".into(),
            bridge,
            IssueCaps::default(),
        )]);
    }
}

#[cfg(test)]
mod tests {
    // The registry is process-global, and the suite runs tests in parallel —
    // exercise set/get in ONE test so nothing races the shared slot.
    use super::*;

    #[test]
    fn plugin_enrollment_obeys_repo_account_scope() {
        let allowed = thegn_core::config::IssuesConfig {
            accounts_restricted: true,
            issue_accounts: vec![thegn_core::config::IssueAccount {
                name: "Team tracker".into(),
                provider: thegn_core::config::IssueProviderKind::Linear,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(plugin_allowed_by_scope(
            &allowed,
            "demo",
            "Team tracker",
            "plugin-demo"
        ));

        let excluded = thegn_core::config::IssuesConfig {
            accounts_restricted: true,
            issue_accounts: Vec::new(),
            ..Default::default()
        };
        assert!(!plugin_allowed_by_scope(
            &excluded,
            "demo",
            "Team tracker",
            "plugin-demo"
        ));
    }

    #[test]
    fn repo_overlay_scopes_live_plugins_without_global_registry() {
        let repo = crate::repo_issues::test_support::git_repo();
        std::fs::write(
            repo.path().join(".thegn.toml"),
            "[issues]\naccounts = [\"plugin-demo\"]\n",
        )
        .unwrap();
        let empty_repo = crate::repo_issues::test_support::git_repo();
        std::fs::write(
            empty_repo.path().join(".thegn.toml"),
            "[issues]\naccounts = []\n",
        )
        .unwrap();
        let app_cfg = thegn_core::config::Config::default();
        let selected = app_cfg.repo_issues(Some(repo.path()));
        let none_selected = app_cfg.repo_issues(Some(empty_repo.path()));
        let (session, _rx) = fake_session();
        let bridge = ProviderBridge::new(session, std::time::Duration::from_millis(50));
        let rows = vec![
            (
                "demo".into(),
                "Demo account".into(),
                bridge.clone(),
                IssueCaps::default(),
            ),
            (
                "other".into(),
                "Other account".into(),
                bridge,
                IssueCaps::default(),
            ),
        ];

        let mut selected_router = thegn_svc::issue::IssueRouter::from_config(&selected);
        extend_issue_router_from_rows(&mut selected_router, &selected, &rows);
        assert_eq!(selected_router.provider_ids(), vec!["plugin:demo"]);

        let mut empty_router = thegn_svc::issue::IssueRouter::from_config(&none_selected);
        extend_issue_router_from_rows(&mut empty_router, &none_selected, &rows);
        assert!(empty_router.provider_ids().is_empty());

        // Autopilot takes the same effective repo scope before selecting the
        // run's account, so a scope change after pickup removes this backend.
        assert_eq!(scoped_plugin_backends(&selected, &rows).len(), 1);
        assert!(scoped_plugin_backends(&none_selected, &rows).is_empty());
    }

    #[test]
    fn registry_round_trips_and_replaces() {
        let _registry_guard = test_support::lock_registry();
        set_issue_providers(Vec::new());
        assert!(issue_backends().is_empty());
        // A bridge over a closed writer still registers; calls just error.
        let (session, _rx) = fake_session();
        let bridge = ProviderBridge::new(session, std::time::Duration::from_millis(50));
        let caps = IssueCaps {
            comments: true,
            labels: false,
            ..Default::default()
        };
        set_issue_providers(vec![("demo".into(), "Demo".into(), bridge, caps)]);
        let backends = issue_backends();
        assert_eq!(backends.len(), 1);
        assert_eq!(backends[0].0, "Demo");
        assert_eq!(backends[0].1.provider_id(), "plugin:demo");
        assert_eq!(backends[0].1.caps(), caps);
        set_issue_providers(Vec::new());
        assert!(issue_backends().is_empty());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let error = runtime
            .block_on(backends[0].1.get_issue("plugin:demo:1"))
            .unwrap_err();
        assert!(matches!(
            error,
            IssueError::Api(message)
                if message.contains("plugin issue provider handle is stale")
        ));

        // Daemon routers use the same live registry and preserve the
        // contribution's account label when composing it with config.
        let (session, _rx) = fake_session();
        let first = ProviderBridge::new(session, std::time::Duration::from_millis(50));
        set_issue_providers(vec![(
            "demo".into(),
            "Team tracker".into(),
            first.clone(),
            IssueCaps::default(),
        )]);

        let router = daemon_issue_router(&thegn_core::config::IssuesConfig::default());
        assert!(router.is_configured());
        assert_eq!(router.provider_ids(), vec!["plugin:demo"]);
        let listed_ref =
            thegn_core::issue::IssueRef::new("plugin:demo", "plugin-demo", "plugin:demo:issue-1")
                .unwrap();
        assert_eq!(listed_ref.account, "plugin-demo");
        let listed = runtime.block_on(router.list_per_provider(&IssueFilter::default()));
        assert_eq!(listed[0].0, "Team tracker");

        let allowed_scope = thegn_core::config::IssuesConfig {
            accounts_restricted: true,
            issue_accounts: vec![thegn_core::config::IssueAccount {
                name: "Team tracker".into(),
                provider: thegn_core::config::IssueProviderKind::Linear,
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(
            daemon_issue_router(&allowed_scope)
                .provider_ids()
                .contains(&"plugin:demo")
        );
        let excluded_scope = thegn_core::config::IssuesConfig {
            accounts_restricted: true,
            issue_accounts: Vec::new(),
            ..Default::default()
        };
        assert!(
            daemon_issue_router(&excluded_scope)
                .provider_ids()
                .is_empty()
        );

        // Replacing the registry generation makes an already-built daemon
        // router stale before it can dispatch into the old plugin session.
        let (replacement_session, _replacement_rx) = fake_session();
        let replacement =
            ProviderBridge::new(replacement_session, std::time::Duration::from_millis(50));
        set_issue_providers(vec![(
            "demo".into(),
            "demo-account".into(),
            replacement,
            IssueCaps::default(),
        )]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let error = runtime
            .block_on(router.get_issue("plugin:demo:1"))
            .unwrap_err();
        assert!(matches!(
            error,
            IssueError::Api(message) if message.contains("handle is stale")
        ));
        set_issue_providers(Vec::new());
    }

    fn fake_session() -> (thegn_svc::plugin::SessionWriter, ()) {
        // Spawn a trivial child purely to obtain a writer; close it at once.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let supervisor = thegn_svc::plugin::ResidentSupervisor::new(runtime.handle().clone());
        let s = thegn_svc::plugin::ResidentSession::spawn(
            &supervisor,
            "fixture",
            &["sh".into(), "-c".into(), "cat >/dev/null".into()],
            &Default::default(),
            None,
            |_| {},
        )
        .unwrap();
        let w = s.writer();
        s.kill();
        assert!(
            runtime
                .block_on(supervisor.shutdown_until(
                    tokio::time::Instant::now() + std::time::Duration::from_secs(3)
                ))
                .is_settled()
        );
        (w, ())
    }
}
