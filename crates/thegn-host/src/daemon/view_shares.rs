//! Open shares and forwards topic. URLs are sensitive and the registry marks
//! this topic `user_level` so remote pairing policy can gate it.

use thegn_core::store::WorktreeAuxStore;
use thegn_core::view::{ShareViewItem, SharesView, encode_fitting};

use super::service::DaemonService;
use super::views::Built;

const LIMIT_PER_KIND: usize = 200;

pub(crate) async fn build(svc: &std::sync::Arc<DaemonService>) -> Built {
    // What the service itself supervises, read before the rows so a share
    // that came up in between is at worst reported one build late.
    let service_shares = svc.shares.share_views();
    let service_forwards = svc.shares.forward_views();
    let result = svc
        .with_db(|db| Ok((db.list_shares()?, db.list_forwards()?)))
        .await;
    match result {
        Ok((shares, forwards)) => {
            let (items, truncated) = items(shares, forwards, &service_shares, &service_forwards);
            let bytes = encode_fitting(SharesView { items, truncated });
            Built::Body(
                String::from_utf8(bytes)
                    .unwrap_or_else(|_| thegn_core::view::TRUNCATED_BODY.to_owned()),
            )
        }
        Err(error) => {
            tracing::warn!(target: "thegn::views", %error, "shares topic store read failed");
            Built::Failed
        }
    }
}

/// The topic's items: every recorded share and forward, plus what the service
/// supervises that has no row yet (a share still starting, or one that failed
/// before it had a URL). Pure, so the merge is unit-tested without a service.
fn items(
    shares: Vec<thegn_core::db::ShareRow>,
    forwards: Vec<thegn_core::db::ForwardRow>,
    service_shares: &[crate::share::ShareView],
    service_forwards: &[crate::forward::ForwardView],
) -> (Vec<ShareViewItem>, bool) {
    let _owned = super::share_service::owned_ports(service_shares);
    let recorded: std::collections::BTreeSet<(String, u16)> = shares
        .iter()
        .map(|row| (row.worktree.clone(), row.local_port))
        .collect();
    let mut share_items: Vec<ShareViewItem> = service_shares
        .iter()
        .filter(|view| !recorded.contains(&(view.worktree.clone(), view.port)))
        .map(|view| ShareViewItem {
            kind: "share".to_owned(),
            target: view.port.to_string(),
            url: view.url.clone(),
            expires_at_ms: None,
            worktree: view.worktree.clone(),
            state: if view.failed {
                "failed"
            } else if view.stopping {
                "stopping"
            } else if view.url.is_some() {
                "up"
            } else {
                "starting"
            }
            .to_owned(),
            provider: view.provider.to_owned(),
            service_owned: true,
            error: view.error.clone().unwrap_or_default(),
        })
        .collect();
    share_items.extend(shares.into_iter().map(|row| {
        let service_view = service_shares
            .iter()
            .find(|view| view.worktree == row.worktree && view.port == row.local_port);
        let service_owned = service_view.is_some();
        let error = service_view
            .and_then(|view| view.error.clone())
            .unwrap_or_default();
        ShareViewItem {
            kind: "share".to_owned(),
            target: row.local_port.to_string(),
            url: service_view.map_or(row.public_url, |view| view.url.clone()),
            expires_at_ms: None,
            worktree: row.worktree,
            state: service_view.map_or(row.state, |view| {
                if view.failed {
                    "failed".to_owned()
                } else if view.stopping {
                    "stopping".to_owned()
                } else if view.url.is_some() {
                    "up".to_owned()
                } else {
                    "starting".to_owned()
                }
            }),
            provider: service_view.map_or(row.provider, |view| view.provider.to_owned()),
            service_owned,
            error,
        }
    }));
    let forward_item = |worktree: String,
                        container_port: u16,
                        host_port: u16,
                        url: String,
                        service_owned: bool| {
        ShareViewItem {
            kind: "forward".to_owned(),
            target: format!("{container_port}:{host_port}"),
            url: Some(url),
            expires_at_ms: None,
            worktree,
            service_owned,
            ..Default::default()
        }
    };
    // The service's own forwards are authoritative for their key: a client's
    // detector may have rewritten or removed the row under them.
    let service_keys: std::collections::BTreeSet<(String, u16)> = service_forwards
        .iter()
        .map(|view| (view.worktree.clone(), view.container_port))
        .collect();
    let mut forward_items: Vec<ShareViewItem> = service_forwards
        .iter()
        .map(|view| {
            forward_item(
                view.worktree.clone(),
                view.container_port,
                view.host_port,
                view.url.clone(),
                true,
            )
        })
        .collect();
    forward_items.extend(
        forwards
            .into_iter()
            .filter(|row| !service_keys.contains(&(row.worktree.clone(), row.container_port)))
            .map(|row| {
                forward_item(
                    row.worktree,
                    row.container_port,
                    row.host_port,
                    row.url,
                    false,
                )
            }),
    );
    let truncated = share_items.len() > LIMIT_PER_KIND || forward_items.len() > LIMIT_PER_KIND;
    share_items.truncate(LIMIT_PER_KIND);
    forward_items.truncate(LIMIT_PER_KIND);
    share_items.extend(forward_items);
    (share_items, truncated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::db::{ForwardRow, ShareRow};

    fn share_row(worktree: &str, port: u16, state: &str) -> ShareRow {
        ShareRow {
            worktree: worktree.into(),
            local_port: port,
            provider: "bore".into(),
            public_url: Some(format!("https://share.invalid/{port}")),
            state: state.into(),
            created_at: 1,
            generation: 7,
            owner: None,
        }
    }

    fn service_view(worktree: &str, port: u16) -> crate::share::ShareView {
        crate::share::ShareView {
            worktree: worktree.into(),
            port,
            provider: "bore",
            public: true,
            ..Default::default()
        }
    }

    #[test]
    fn recorded_rows_carry_state_provider_and_service_ownership() {
        // The supervised share is live: a view without a URL is still starting
        // and overrides the stored row.
        let mut live = service_view("/wt/a", 3000);
        live.url = Some("https://share.invalid/a".into());
        let (items, truncated) = items(
            vec![
                share_row("/wt/a", 3000, "up"),
                share_row("/wt/b", 3001, "up"),
            ],
            Vec::new(),
            &[live],
            &[],
        );
        assert!(!truncated);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].state, "up");
        assert_eq!(items[0].provider, "bore");
        assert!(items[0].service_owned, "the service supervises /wt/a:3000");
        assert!(!items[1].service_owned, "a client process owns /wt/b:3001");
    }

    #[test]
    fn a_service_share_with_no_row_yet_is_listed_as_starting_or_failed() {
        let mut failed = service_view("/wt/a", 3001);
        failed.failed = true;
        failed.error = Some("no URL within 30s".into());
        let (items, _) = items(
            Vec::new(),
            Vec::new(),
            &[service_view("/wt/a", 3000), failed],
            &[],
        );
        assert_eq!(items.len(), 2);
        assert_eq!(
            (items[0].state.as_str(), items[0].url.as_deref()),
            ("starting", None)
        );
        assert!(items[0].service_owned);
        assert_eq!(items[1].state, "failed");
        assert_eq!(items[1].error, "no URL within 30s");
    }

    #[test]
    fn live_service_state_overrides_a_stale_up_row() {
        let mut stopping = service_view("/wt/a", 3000);
        stopping.url = Some("https://share.invalid/new".into());
        stopping.stopping = true;
        let (items, _) = items(
            vec![share_row("/wt/a", 3000, "up")],
            Vec::new(),
            &[stopping],
            &[],
        );
        assert_eq!(items[0].state, "stopping");
        assert_eq!(items[0].url.as_deref(), Some("https://share.invalid/new"));
        assert!(items[0].service_owned);
    }

    #[test]
    fn a_service_forward_wins_over_a_row_for_the_same_port() {
        let row = |port: u16, host: u16| ForwardRow {
            worktree: "/wt/a".into(),
            container_port: port,
            host_port: host,
            url: format!("http://127.0.0.1:{host}"),
            created_at: 1,
        };
        let service = crate::forward::ForwardView {
            worktree: "/wt/a".into(),
            container_port: 3000,
            host_port: 8001,
            url: "http://127.0.0.1:8001".into(),
            remapped: true,
        };
        let (items, _) = items(
            Vec::new(),
            vec![row(3000, 3000), row(4000, 4000)],
            &[],
            &[service],
        );
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].target, "3000:8001");
        assert!(items[0].service_owned);
        assert_eq!(items[1].target, "4000:4000");
        assert!(!items[1].service_owned);
        assert!(
            items
                .iter()
                .all(|item| item.kind == "forward" && item.state.is_empty())
        );
    }
}
