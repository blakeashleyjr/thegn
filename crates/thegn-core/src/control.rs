//! Control-plane domain model, re-exported from `thegn-proto`, plus the
//! relay-lease planning that needs the store's row type.
//!
//! The pure wire-facing model (scopes, verbs, tokens, pairing URLs) lives in
//! `thegn_proto::control` so clients that cannot link the store — a browser or
//! a phone — share it. What stays here depends on [`crate::store::LeaseRow`].

pub use thegn_proto::control::*;

use crate::store::LeaseRow;

// --- relay-lease math -------------------------------------------------------

/// What the daemon's lease supervisor should do right now.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LeasePlan {
    /// Lease ids whose grace period has ended — reap their PTYs.
    pub reap: Vec<i64>,
    /// When the next un-expired relay lease ends (the supervisor's next wake);
    /// `None` when no timed lease is pending (sleep until notified).
    pub next_wake_at: Option<i64>,
}

/// Pure supervisor decision: given the daemon's leases and now, which relay
/// leases to reap and when to wake next. `attached` leases (no expiry) never
/// reap; only `kind == "relay"` rows with an expiry participate.
pub fn plan_leases(leases: &[LeaseRow], now_ms: i64) -> LeasePlan {
    let mut plan = LeasePlan::default();
    for l in leases {
        if l.kind != "relay" {
            continue;
        }
        let Some(exp) = l.expires_at else { continue };
        if exp <= now_ms {
            plan.reap.push(l.lease_id);
        } else {
            plan.next_wake_at = Some(match plan.next_wake_at {
                Some(cur) => cur.min(exp),
                None => exp,
            });
        }
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease(id: i64, kind: &str, expires_at: Option<i64>) -> LeaseRow {
        LeaseRow {
            lease_id: id,
            session_id: format!("s{id}"),
            daemon_id: "d".into(),
            client_id: None,
            kind: kind.into(),
            created_at: 0,
            expires_at,
        }
    }

    #[test]
    fn huge_unsigned_lease_grace_stays_timed_and_never_wraps() {
        for seconds in [i64::MAX as u64 - 1, i64::MAX as u64 + 1, u64::MAX] {
            let grace = crate::time_policy::duration_millis(seconds);
            assert!(grace > 0);
            assert_eq!(relay_expiry(1000, grace), i64::MAX);
        }
        assert_eq!(crate::time_policy::duration_millis(0), 0);
        assert_eq!(relay_expiry(i64::MAX, 1), i64::MAX);
    }

    #[test]
    fn plan_leases_reap_boundary_and_next_wake() {
        let leases = vec![
            lease(1, "attached", None),     // never reaps
            lease(2, "relay", Some(5_000)), // expired at 5_000
            lease(3, "relay", Some(9_000)), // pending
            lease(4, "relay", Some(7_000)), // pending, earlier
            lease(5, "relay", None),        // malformed (no expiry): ignored
        ];
        // Strictly before the boundary nothing reaps.
        let p = plan_leases(&leases, 4_999);
        assert!(p.reap.is_empty());
        assert_eq!(p.next_wake_at, Some(5_000));
        // At the boundary the expired lease reaps; wake = earliest survivor.
        let p = plan_leases(&leases, 5_000);
        assert_eq!(p.reap, vec![2]);
        assert_eq!(p.next_wake_at, Some(7_000));
        // Past everything: all timed leases reap, nothing to wake for.
        let p = plan_leases(&leases, 10_000);
        assert_eq!(p.reap, vec![2, 3, 4]);
        assert_eq!(p.next_wake_at, None);
        // Empty input → idle plan.
        assert_eq!(plan_leases(&[], 0), LeasePlan::default());
    }
}
