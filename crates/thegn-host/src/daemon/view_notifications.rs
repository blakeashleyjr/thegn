//! The personal notification inbox topic, read from the daemon notification store.

use thegn_core::store::NotificationStore;
use thegn_core::view::{NotificationViewItem, NotificationsView, encode_fitting};

use super::service::DaemonService;
use super::views::Built;

pub(crate) const LIMIT: usize = 100;

pub(crate) async fn build(svc: &std::sync::Arc<DaemonService>) -> Built {
    match svc
        .with_db(|db| {
            let rows = db.get_all_notifications(LIMIT + 1)?;
            let unread = db.get_unread_notifications()?.len();
            let truncated = rows.len() > LIMIT;
            let items: Vec<_> = rows
                .into_iter()
                .take(LIMIT)
                .map(|row| {
                    let kind = serde_json::to_value(row.kind)
                        .unwrap_or(serde_json::Value::Null)
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    let (repo, url) = source_links(&row.source_ref);
                    let (title, body) = split_message(&row.message);
                    NotificationViewItem {
                        id: row.id,
                        kind,
                        title,
                        body,
                        worktree: (!row.worktree_path.is_empty()).then_some(row.worktree_path),
                        repo,
                        url,
                        created_at: row.created_at_ms,
                        read: row.read,
                    }
                })
                .collect();
            Ok(NotificationsView {
                items,
                unread: u32::try_from(unread).unwrap_or(u32::MAX),
                truncated,
            })
        })
        .await
    {
        Ok(view) => {
            let bytes = encode_fitting(view);
            Built::Body(
                String::from_utf8(bytes)
                    .unwrap_or_else(|_| thegn_core::view::TRUNCATED_BODY.to_owned()),
            )
        }
        Err(error) => {
            tracing::warn!(target: "thegn::views", %error, "notifications topic store read failed");
            Built::Failed
        }
    }
}

fn split_message(message: &str) -> (String, String) {
    message.split_once(" — ").map_or_else(
        || (message.to_owned(), String::new()),
        |(title, body)| (title.to_owned(), body.to_owned()),
    )
}

fn source_links(source: &str) -> (Option<String>, Option<String>) {
    if source.starts_with("https://") || source.starts_with("http://") {
        (None, Some(source.to_owned()))
    } else if let Some((repo, _)) = source.split_once('#') {
        (!repo.is_empty())
            .then(|| repo.to_owned())
            .map_or((None, None), |repo| (Some(repo), None))
    } else {
        (None, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_are_only_projected_from_explicit_url_or_repo_reference() {
        assert_eq!(
            source_links("https://example.test/o/r/1"),
            (None, Some("https://example.test/o/r/1".into()))
        );
        assert_eq!(source_links("o/r#42"), (Some("o/r".into()), None));
        assert_eq!(source_links("private-id"), (None, None));
    }

    #[test]
    fn pushed_notification_title_and_body_are_separated() {
        assert_eq!(
            split_message("Deploy finished — revision abc"),
            ("Deploy finished".into(), "revision abc".into())
        );
        assert_eq!(
            split_message("Agent exited"),
            ("Agent exited".into(), String::new())
        );
    }
}
