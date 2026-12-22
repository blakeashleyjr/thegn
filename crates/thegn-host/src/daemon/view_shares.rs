//! Open shares and forwards topic. URLs are sensitive and the registry marks
//! this topic `user_level` so remote pairing policy can gate it.

use thegn_core::store::WorktreeAuxStore;
use thegn_core::view::{ShareViewItem, SharesView, encode_fitting};

use super::service::DaemonService;
use super::views::Built;

const LIMIT_PER_KIND: usize = 200;

pub(crate) async fn build(svc: &std::sync::Arc<DaemonService>) -> Built {
    let result = svc
        .with_db(|db| {
            let shares = db.list_shares()?;
            let forwards = db.list_forwards()?;
            let truncated = shares.len() > LIMIT_PER_KIND || forwards.len() > LIMIT_PER_KIND;
            let mut items = Vec::with_capacity(
                shares.len().min(LIMIT_PER_KIND) + forwards.len().min(LIMIT_PER_KIND),
            );
            items.extend(
                shares
                    .into_iter()
                    .take(LIMIT_PER_KIND)
                    .map(|row| ShareViewItem {
                        kind: "share".to_owned(),
                        target: row.local_port.to_string(),
                        url: row.public_url,
                        expires_at_ms: None,
                        worktree: row.worktree,
                    }),
            );
            items.extend(
                forwards
                    .into_iter()
                    .take(LIMIT_PER_KIND)
                    .map(|row| ShareViewItem {
                        kind: "forward".to_owned(),
                        target: format!("{}:{}", row.container_port, row.host_port),
                        url: Some(row.url),
                        expires_at_ms: None,
                        worktree: row.worktree,
                    }),
            );
            Ok((items, truncated))
        })
        .await;
    match result {
        Ok((items, truncated)) => {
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
