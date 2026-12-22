//! Daemon/program status: the pure state-mapping for the far-right statusbar
//! chip, the off-loop snapshot builder that fills [`DaemonStatus`] from the
//! control-plane registry. The TUI's session roster arrives on the shared view
//! stream.
//!
//! The registry snapshot runs on the ticker thread, and the state mapping is a
//! pure function so it can be unit-tested.

use thegn_core::store::ControlStore;

use crate::chrome::{DaemonChipState, DaemonStatus};

/// Resolve the always-on chip's glyph state from the cached daemon status and
/// whether the focused pane is daemon-backed.
///
/// Precedence: a daemon serving remote thin clients (`tcp_addr`) reads as
/// **Server**; an instance attached to a *remote* daemon reads as **Client**;
/// otherwise a daemon-backed focused pane is **Persist** and everything else is
/// **NonPersist** (the plain, always-shown default).
pub(crate) fn daemon_chip_state(status: &DaemonStatus, persistent_pane: bool) -> DaemonChipState {
    if status.present && !status.tcp_addr.is_empty() {
        DaemonChipState::Server
    } else if status.stale {
        // A registered daemon whose heartbeat went stale (crashed or wedged) is
        // an error, not an unremarkable stale value — it takes precedence over
        // the Persist/NonPersist relationship so a crash is visible without
        // `THEGN_LOG`. Additive on the same chip slot as the persistence states.
        DaemonChipState::Error
    } else if status.remote {
        DaemonChipState::Client
    } else if persistent_pane {
        DaemonChipState::Persist
    } else {
        DaemonChipState::NonPersist
    }
}

/// Build a [`DaemonStatus`] for `scope` (the canonical state dir) from the
/// control store — the daemon's **registry row**, nothing more. Returns an
/// absent status (`present: false`) when no live daemon is registered. Sync +
/// cheap — ticker-thread only.
///
/// Session counts are deliberately NOT derived here. They used to be read out
/// of the lease table, but the daemon only writes a lease for a *detached*
/// session (`kind = "relay"`) and deletes it again on attach, so a daemon busy
/// serving panes reported `0`; `kind = "attached"` leases are documented but
/// never written, so the attached count was structurally always `0`. The
/// daemon's in-memory session registry is the source of truth and is consumed
/// by the TUI from the sessions view topic.
///
/// `Err` is a control-store read failure — distinct from "no daemon", so the
/// ticker keeps the last known row instead of silently downgrading the chip.
pub(crate) fn snapshot(
    db: &dyn ControlStore,
    scope: &str,
    now_ms: i64,
) -> anyhow::Result<DaemonStatus> {
    use thegn_svc::control::client::DAEMON_HEARTBEAT_TTL_MS;
    let mut rows = db.live_daemons(scope, now_ms, DAEMON_HEARTBEAT_TTL_MS)?;
    let Some(row) = rows.drain(..).next() else {
        // No LIVE daemon. A crashed/wedged daemon leaves a registry row whose
        // heartbeat is past the TTL — surface that as an error state rather than
        // an unremarkable "no daemon". Newest stale row for this scope wins.
        let stale = db
            .daemons()?
            .into_iter()
            .filter(|r| r.scope == scope)
            .max_by_key(|r| r.heartbeat_at);
        return Ok(match stale {
            Some(row) => DaemonStatus {
                present: false,
                stale: true,
                pid: u32::try_from(row.pid).ok(),
                version: row.version,
                hostname: row.hostname,
                endpoint: row.endpoint,
                tcp_addr: row.tcp_addr.unwrap_or_default(),
                control_origin: row.control_origin.unwrap_or_default(),
                started_at_ms: row.started_at,
                heartbeat_at: row.heartbeat_at,
                daemon_id: row.daemon_id,
                scope: row.scope,
                remote: false,
            },
            None => DaemonStatus::default(),
        });
    };
    Ok(DaemonStatus {
        present: true,
        stale: false,
        pid: u32::try_from(row.pid).ok(),
        version: row.version,
        hostname: row.hostname,
        endpoint: row.endpoint,
        tcp_addr: row.tcp_addr.unwrap_or_default(),
        control_origin: row.control_origin.unwrap_or_default(),
        started_at_ms: row.started_at,
        heartbeat_at: row.heartbeat_at,
        daemon_id: row.daemon_id,
        scope: row.scope,
        // A daemon found under the local scope is reached over the local
        // socket; remote-client detection is set by the caller when this
        // instance attaches to a daemon on another machine.
        remote: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::db::Db;
    use thegn_core::store::{ControlStore, DaemonRow};

    #[test]
    fn snapshot_keeps_listener_and_public_origin_distinct() {
        let db = Db::open_memory().unwrap();
        db.put_daemon(&DaemonRow {
            daemon_id: "serve".into(),
            pid: 1,
            scope: "/state".into(),
            endpoint: "/run/thegn.sock".into(),
            tcp_addr: Some("127.0.0.1:5380".into()),
            control_origin: Some("https://thegn.example".into()),
            hostname: "host".into(),
            version: "test".into(),
            started_at: 1_000,
            heartbeat_at: 2_000,
        })
        .unwrap();
        let status = snapshot(&db, "/state", 2_001).unwrap();
        assert_eq!(status.tcp_addr, "127.0.0.1:5380");
        assert_eq!(status.control_origin, "https://thegn.example");
    }

    #[test]
    fn chip_state_precedence() {
        let mut s = DaemonStatus::default();
        // No daemon, inline pane → the plain default.
        assert_eq!(daemon_chip_state(&s, false), DaemonChipState::NonPersist);
        // Daemon-backed focused pane → Persist.
        assert_eq!(daemon_chip_state(&s, true), DaemonChipState::Persist);
        // Serving remote clients wins over pane persistence → Server.
        s.present = true;
        s.tcp_addr = "0.0.0.0:8484".into();
        assert_eq!(daemon_chip_state(&s, true), DaemonChipState::Server);
        // Remote attachment (no serve) → Client.
        s.tcp_addr.clear();
        s.remote = true;
        assert_eq!(daemon_chip_state(&s, false), DaemonChipState::Client);
    }

    #[test]
    fn stale_daemon_renders_error_over_persistence() {
        // A stale registry row (crashed/wedged daemon) is an error state, and it
        // wins over the Persist/NonPersist pane relationship so a crash is
        // visible without THEGN_LOG.
        let mut s = DaemonStatus {
            stale: true,
            ..Default::default()
        };
        assert_eq!(daemon_chip_state(&s, false), DaemonChipState::Error);
        assert_eq!(daemon_chip_state(&s, true), DaemonChipState::Error);
        // A live server still wins over stale (present + tcp_addr).
        s.present = true;
        s.tcp_addr = "0.0.0.0:8484".into();
        assert_eq!(daemon_chip_state(&s, false), DaemonChipState::Server);
    }
}
