//! The `containers` view topic's producer: one cheap container listing on the
//! service host per build.
//!
//! This is the service half of the System tab's Sandbox section. The UI
//! process's container ticker lists the containers of the machine the TUI runs
//! on; a TUI attached to a remote service must show the *service host's*
//! estate instead (`control-api.md`, "Seat versus workspace"), so the service
//! lists its own and publishes the result here.
//!
//! - **The timer** is the topic builder's `next_refresh`: one armed sleep per build,
//!   only while the topic has a subscriber. With no subscriber nothing runs.
//! - **Off the event loop**: the listing runs the engines' CLIs, so it runs on
//!   the blocking pool, never on a runtime worker.
//! - **Cheap only**: this is the ambient listing (name, image, status,
//!   ownership by prefix). Per-container stats stay behind the UI's visibility
//!   gate; a later slice can add them as a separate topic.

use std::time::Duration;

use thegn_core::sandbox::ContainerInfo;
use thegn_core::view::{ContainerViewItem, ContainersView};

use super::service::DaemonService;
use super::views::Built;

/// How often a held topic re-lists. Matches the UI ticker's detail cadence.
// mechanism: kept equal to the UI ticker's detail cadence
pub(crate) const REFRESH: Duration = Duration::from_secs(5);

/// Most rows one body carries. A host with more containers is cut, flagged
/// `truncated`, owned rows first.
// mechanism: bounds one wire body; the cut is reported as `truncated`
pub(crate) const LIMIT: usize = 500;

/// The topic body for one listing. Pure: owned containers first (stable within
/// each group), capped at [`LIMIT`].
pub(crate) fn view_from(containers: Vec<ContainerInfo>) -> ContainersView {
    let mut items: Vec<ContainerViewItem> = containers
        .into_iter()
        .map(|c| ContainerViewItem {
            name: c.name,
            image: c.image,
            status: c.status,
            ours: c.ours,
            backend: c.backend,
        })
        .collect();
    items.sort_by_key(|item| !item.ours);
    let truncated = items.len() > LIMIT;
    items.truncate(LIMIT);
    ContainersView { items, truncated }
}

/// Build the `containers` topic.
pub(crate) async fn build(_svc: &std::sync::Arc<DaemonService>) -> Built {
    match tokio::task::spawn_blocking(thegn_core::sandbox::running_containers).await {
        Ok(containers) => super::views::fitted(view_from(containers)),
        Err(error) => {
            tracing::warn!(target: "thegn::views", %error, "containers topic listing failed");
            Built::Failed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn container(name: &str, ours: bool) -> ContainerInfo {
        ContainerInfo {
            name: name.to_owned(),
            image: "img:1".to_owned(),
            status: "Up 1 minute".to_owned(),
            ours,
            backend: "podman".to_owned(),
            cpu: "12%".to_owned(),
            mem: String::new(),
            net: String::new(),
            containment: String::new(),
            mounts: String::new(),
        }
    }

    #[test]
    fn owned_rows_lead_and_keep_their_order() {
        let view = view_from(vec![
            container("foreign-a", false),
            container("thegn-one", true),
            container("foreign-b", false),
            container("thegn-two", true),
        ]);
        let names: Vec<_> = view.items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["thegn-one", "thegn-two", "foreign-a", "foreign-b"]);
        assert!(!view.truncated);
        assert_eq!(view.items[0].backend, "podman");
    }

    #[test]
    fn a_crowded_host_is_cut_and_flagged() {
        let many = (0..LIMIT + 3)
            .map(|i| container(&format!("c{i}"), i == LIMIT + 2))
            .collect();
        let view = view_from(many);
        assert!(view.truncated);
        assert_eq!(view.items.len(), LIMIT);
        // The one owned row survives the cut.
        assert!(view.items[0].ours);
    }
}
