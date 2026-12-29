//! The Iroh endpoint a running `thegn serve` listens on, published so that
//! `thegn pair phone` can address an invitation without the operator copying
//! the peer ID and addresses from the startup banner.
//!
//! One record per state scope, overwritten by each `serve`. It names the
//! daemon that wrote it, and is only believed while that daemon's registry row
//! is live, so a crashed or stopped server leaves nothing usable behind. The
//! peer ID, addresses and relay URLs are not secrets.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use thegn_core::db::Db;
use thegn_core::store::{ControlStore as _, WorkspaceStore as _};
use thegn_svc::control::client::DAEMON_HEARTBEAT_TTL_MS;

const STATE_SCOPE: &str = "iroh-control";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ServingIroh {
    pub daemon_id: String,
    pub endpoint_id: String,
    pub addresses: Vec<String>,
    pub relay_urls: Vec<String>,
}

pub(crate) fn publish(db: &Db, scope: &str, serving: &ServingIroh) -> Result<()> {
    db.set_ui_state(STATE_SCOPE, scope, &serde_json::to_string(serving)?)
}

/// The endpoint of the live `serve` for `scope`, or `None` when none runs.
pub(crate) fn serving(db: &Db, scope: &str, now_ms: i64) -> Result<Option<ServingIroh>> {
    let Some(json) = db.get_ui_state(STATE_SCOPE, scope)? else {
        return Ok(None);
    };
    let serving: ServingIroh =
        serde_json::from_str(&json).context("parse the published Iroh control endpoint")?;
    let live = db
        .live_daemons(scope, now_ms, DAEMON_HEARTBEAT_TTL_MS)?
        .iter()
        .any(|row| row.daemon_id == serving.daemon_id);
    Ok(live.then_some(serving))
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::store::DaemonRow;

    #[test]
    fn endpoint_is_served_only_while_its_daemon_is_live() {
        let db = Db::open_memory().unwrap();
        let now = 1_000_000;
        assert_eq!(serving(&db, "scope-a", now).unwrap(), None);

        let advert = ServingIroh {
            daemon_id: "d1".into(),
            endpoint_id: "peer".into(),
            addresses: vec!["192.0.2.7:4567".into()],
            relay_urls: Vec::new(),
        };
        publish(&db, "scope-a", &advert).unwrap();
        assert_eq!(serving(&db, "scope-a", now).unwrap(), None);

        db.put_daemon(&DaemonRow {
            daemon_id: "d1".into(),
            pid: 1,
            scope: "scope-a".into(),
            endpoint: "/run/a.sock".into(),
            tcp_addr: None,
            control_origin: None,
            hostname: "example-host".into(),
            version: "0".into(),
            started_at: now,
            heartbeat_at: now,
        })
        .unwrap();
        assert_eq!(serving(&db, "scope-a", now).unwrap(), Some(advert));
        assert_eq!(serving(&db, "scope-b", now).unwrap(), None);
        let stale = now + DAEMON_HEARTBEAT_TTL_MS + 1;
        assert_eq!(serving(&db, "scope-a", stale).unwrap(), None);
    }
}
