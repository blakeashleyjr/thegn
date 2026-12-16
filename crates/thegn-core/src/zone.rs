//! **Zones** — a named group of workspaces inside one profile providing a soft,
//! concurrent firewall (the two-freelance-clients case: both open side by side,
//! each worktree's panes/agents scoped to its zone).
//!
//! A zone is *policy in config* (`[zone.<name>]` — this module's [`ZoneConfig`])
//! plus *membership in the DB* (the [`crate::store::ZoneStore`] `workspaces.zone_id`).
//! The split is deliberate: policy is declarative/git-diffable, membership is
//! runtime state that a config typo must never silently re-zone.
//!
//! Zones plug into the config-resolution trust ladder at
//! [`crate::config_resolve::TrustLevel::Zone`] (between profile and repo): a
//! zone *clamps* its members — egress intersects down, budget caps roll up,
//! sandbox hardening can only rise. It never overlay-replaces. The interim
//! [`apply_zone_ceilings`] is the seam the general clamp engine will absorb.

use serde::{Deserialize, Serialize};

use crate::config::{SandboxConfig, SandboxProfile};

/// Zone policy (`[zone.<name>]`). Explicit clamp fields — deliberately NOT a
/// `SandboxOverlay`, whose semantics are replace/merge; a zone's are *clamp*.
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ZoneConfig {
    /// Bundles bound at the zone scope layer (composed for every member
    /// worktree, below workspace/worktree bindings).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub env_bundles: Vec<String>,
    /// Advisory **ceiling**: member `network_allow` lists are intersected down
    /// into this set (empty ⇒ no zone ceiling). Like every hostname list, it is
    /// not enforced by any local backend.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub network_allow: Vec<String>,
    /// Extra egress blocks appended to every member (deny wins).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub network_block: Vec<String>,
    /// Minimum sandbox hardening: a member profile may only be ≥ this.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox_floor: Option<SandboxProfile>,
    /// Compute-spend cap for the zone scope (`zone:<name>`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<ZoneBudget>,
    /// Placement-mode floor for member worktrees: a member's requested mode
    /// may only be equal-or-stricter (auto < packed < dedicated). The
    /// placement analog of `sandbox_floor`. Production admission rejects
    /// unknown values; tolerant direct loads fail closed to `dedicated`.
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::config_placement::de_mode_floor_opt"
    )]
    pub placement_floor: Option<crate::config_placement::PlacementModePref>,
}

/// A zone's spend cap (`[zone.<name>.budget]`).
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ZoneBudget {
    /// COMPUTE cost ceiling in USD for the period (the placement engine's
    /// ledger).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_compute_cost: Option<f64>,
}

/// The rank used by the sandbox-profile floor (higher = stricter). Kept in sync
/// with [`crate::config_resolve`]'s lattice.
fn profile_rank(p: SandboxProfile) -> u8 {
    match p {
        SandboxProfile::Open => 0,
        SandboxProfile::Hardened => 1,
        SandboxProfile::SealedTunnel => 2,
        SandboxProfile::Sealed => 3,
    }
}

/// A dropped egress entry reported when a member's `network_allow` is narrowed
/// by the zone ceiling.
#[derive(Debug, Clone, PartialEq)]
pub struct DroppedEgress {
    pub entry: String,
    pub zone: String,
}

/// Apply a zone's ceilings to a member's resolved sandbox: intersect egress
/// down, union blocks, raise the hardening floor. Returns the entries dropped by
/// the egress intersection (to surface). Interim engine — the general clamp
/// engine will absorb this at the `TrustLevel::Zone` slot.
pub fn apply_zone_ceilings(
    sb: &mut SandboxConfig,
    zone_name: &str,
    zc: &ZoneConfig,
) -> Vec<DroppedEgress> {
    let mut dropped = Vec::new();

    // Egress intersect-down. Empty zone ceiling ⇒ no narrowing.
    if !zc.network_allow.is_empty() {
        if sb.network_allow.is_empty() {
            // Member allowed everything (within the ceiling) ⇒ adopt the ceiling.
            sb.network_allow = zc.network_allow.clone();
        } else {
            let mut kept = Vec::new();
            for entry in std::mem::take(&mut sb.network_allow) {
                if zc.network_allow.iter().any(|z| {
                    crate::egress::pattern::HostPattern::parse(z)
                        .ok()
                        .zip(crate::egress::pattern::HostPattern::parse(&entry).ok())
                        .is_some_and(|(ceiling, member)| ceiling.covers(&member))
                }) {
                    kept.push(entry);
                } else {
                    dropped.push(DroppedEgress {
                        entry,
                        zone: zone_name.to_string(),
                    });
                }
            }
            if kept.is_empty() {
                // Every member entry fell outside the ceiling: the intersection
                // is empty. An empty `network_allow` means "allow everything",
                // so leaving it empty would widen past the zone ceiling. Encode
                // deny-all as the universal block, like the repo clamp engine
                // (`config_resolve`) does for an empty intersection.
                if !sb.network_block.iter().any(|b| b.trim() == "*") {
                    sb.network_block.push("*".to_string());
                }
            }
            sb.network_allow = kept;
        }
    }

    // Block union (deny wins).
    for b in &zc.network_block {
        if !sb.network_block.contains(b) {
            sb.network_block.push(b.clone());
        }
    }

    // Hardening floor.
    if let Some(floor) = zc.sandbox_floor
        && profile_rank(floor) > profile_rank(sb.profile)
    {
        sb.profile = floor;
    }

    dropped
}

/// Whether `bundle_zone` (a bundle's owning zone, empty = global) is composable
/// by a worktree in `worktree_zone` (its zone name, empty = unzoned). A global
/// bundle is composable everywhere; a zone-owned bundle only inside its zone.
pub fn bundle_visible(bundle_zone: &str, worktree_zone: &str) -> bool {
    bundle_zone.is_empty() || bundle_zone == worktree_zone
}

/// Reconcile configured COMPUTE caps (+ global `[placement] max_monthly_spend`)
/// with the compute ledger — spend and other ledger state are preserved. A
/// non-positive or absent cap clears the configured scope, and capped zones
/// removed from config are cleared. Best-effort; call at startup + the
/// placement CLI.
pub fn sync_compute_budget_caps<S: crate::store::ComputeLedgerStore>(
    cfg: &crate::config::Config,
    db: &S,
) {
    let global_limit =
        (cfg.placement.max_monthly_spend > 0.0).then_some(cfg.placement.max_monthly_spend);
    if let Err(error) = db.set_compute_budget_limits("global", "monthly", global_limit, 0) {
        tracing::debug!(%error, "could not reconcile global compute budget cap");
    }

    let configured_zones: std::collections::BTreeSet<_> = cfg.zone.keys().cloned().collect();
    for (name, zc) in &cfg.zone {
        let limit = zc
            .budget
            .as_ref()
            .and_then(|budget| budget.limit_compute_cost)
            .filter(|limit| *limit > 0.0);
        if let Err(error) =
            db.set_compute_budget_limits(&format!("zone:{name}"), "monthly", limit, 0)
        {
            tracing::debug!(%error, zone = %name, "could not reconcile zone compute budget cap");
        }
    }

    match db.capped_zone_compute_budget_scopes() {
        Ok(scopes) => {
            for scope in scopes {
                let Some(name) = scope.strip_prefix("zone:") else {
                    continue;
                };
                if !configured_zones.contains(name)
                    && let Err(error) = db.set_compute_budget_limits(&scope, "monthly", None, 0)
                {
                    tracing::debug!(
                        %error,
                        zone = %name,
                        "could not clear removed zone compute budget cap"
                    );
                }
            }
        }
        Err(error) => tracing::debug!(%error, "could not list zone compute budget caps"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sb() -> SandboxConfig {
        SandboxConfig::default()
    }

    #[test]
    fn compute_budget_sync_reconciles_caps_and_preserves_other_ledger_state() {
        use crate::store::ComputeLedgerStore;

        let db = crate::db::Db::open_memory().unwrap();
        let seed = |scope: &str, cap: f64, killed: bool| {
            db.add_compute_spend(scope, 4.5, 10).unwrap();
            db.set_compute_budget_limits(scope, "monthly", Some(cap), 0)
                .unwrap();
            if killed {
                db.set_compute_kill_switch(scope, true).unwrap();
            }
            db.compute_budget(scope).unwrap().unwrap()
        };

        let global = seed("global", 100.0, true);
        let kept = seed("zone:kept", 20.0, true);
        let loses_cap = seed("zone:loses-cap", 30.0, false);
        let removed = seed("zone:removed", 40.0, false);
        let provider = seed("provider:hetzner", 50.0, false);
        let worktree = seed("worktree:/repo/wt", 60.0, false);

        let mut cfg = crate::config::Config::default();
        cfg.placement.max_monthly_spend = 0.0;
        cfg.zone.insert(
            "kept".into(),
            ZoneConfig {
                budget: Some(ZoneBudget {
                    limit_compute_cost: Some(25.0),
                }),
                ..ZoneConfig::default()
            },
        );
        cfg.zone.insert("loses-cap".into(), ZoneConfig::default());

        sync_compute_budget_caps(&cfg, &db);

        for (scope, expected_limit, before) in [
            ("global", None, global),
            ("zone:kept", Some(25.0), kept),
            ("zone:loses-cap", None, loses_cap),
            ("zone:removed", None, removed),
            ("provider:hetzner", Some(50.0), provider),
            ("worktree:/repo/wt", Some(60.0), worktree),
        ] {
            let after = db.compute_budget(scope).unwrap().unwrap();
            assert_eq!(after.limit_cost, expected_limit, "{scope} cap");
            assert_eq!(after.spent_cost, before.spent_cost, "{scope} spend");
            assert_eq!(after.reset_ms, before.reset_ms, "{scope} reset");
            assert_eq!(after.killed, before.killed, "{scope} kill-switch");
            assert!(after.reset_ms > 0, "{scope} has a reset window");
        }

        let first_sync: Vec<_> = [
            "global",
            "zone:kept",
            "zone:loses-cap",
            "zone:removed",
            "provider:hetzner",
            "worktree:/repo/wt",
        ]
        .map(|scope| db.compute_budget(scope).unwrap().unwrap())
        .into();
        sync_compute_budget_caps(&cfg, &db);
        let second_sync: Vec<_> = [
            "global",
            "zone:kept",
            "zone:loses-cap",
            "zone:removed",
            "provider:hetzner",
            "worktree:/repo/wt",
        ]
        .map(|scope| db.compute_budget(scope).unwrap().unwrap())
        .into();
        assert_eq!(
            second_sync, first_sync,
            "repeated config sync is idempotent"
        );
    }

    #[test]
    fn egress_intersects_down_and_reports_drops() {
        let mut s = sb();
        s.network_allow = vec!["api.clienta.com".into(), "evil.com".into()];
        let zc = ZoneConfig {
            network_allow: vec!["*.clienta.com".into()],
            ..Default::default()
        };
        let dropped = apply_zone_ceilings(&mut s, "clientA", &zc);
        assert_eq!(s.network_allow, vec!["api.clienta.com".to_string()]);
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].entry, "evil.com");
    }

    #[test]
    fn fully_dropped_member_allow_denies_all_instead_of_allowing_all() {
        let mut s = sb();
        s.network_allow = vec!["evil.com".into(), "other.org".into()];
        let zc = ZoneConfig {
            network_allow: vec!["*.clienta.com".into()],
            ..Default::default()
        };
        let dropped = apply_zone_ceilings(&mut s, "clientA", &zc);
        assert_eq!(dropped.len(), 2);
        // An empty allow list alone would mean "allow everything"; the empty
        // intersection must instead deny all egress.
        assert!(s.network_allow.is_empty());
        assert_eq!(s.network_block, vec!["*".to_string()]);

        // A member that already denies all keeps a single universal block.
        let mut s2 = sb();
        s2.network_allow = vec!["evil.com".into()];
        s2.network_block = vec!["*".into()];
        apply_zone_ceilings(&mut s2, "clientA", &zc);
        assert_eq!(s2.network_block, vec!["*".to_string()]);
    }

    #[test]
    fn zone_ceiling_covers_member_port_pattern() {
        let mut s = sb();
        s.network_allow = vec!["example.com:443".into()];
        let zc = ZoneConfig {
            network_allow: vec!["example.com:*".into()],
            ..Default::default()
        };

        let dropped = apply_zone_ceilings(&mut s, "z", &zc);

        assert!(dropped.is_empty());
        assert_eq!(s.network_allow, vec!["example.com:443".to_string()]);
        assert!(s.network_block.is_empty());
    }

    #[test]
    fn exact_zone_ceiling_does_not_cover_member_subtree() {
        let mut s = sb();
        s.network_allow = vec!["example.com".into()];
        let zc = ZoneConfig {
            network_allow: vec!["=example.com".into()],
            ..Default::default()
        };

        let dropped = apply_zone_ceilings(&mut s, "z", &zc);

        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].entry, "example.com");
        assert!(s.network_allow.is_empty());
        assert_eq!(s.network_block, vec!["*".to_string()]);
    }

    #[test]
    fn empty_member_allow_adopts_zone_ceiling() {
        let mut s = sb();
        assert!(s.network_allow.is_empty());
        let zc = ZoneConfig {
            network_allow: vec!["*.clienta.com".into()],
            ..Default::default()
        };
        apply_zone_ceilings(&mut s, "clientA", &zc);
        assert_eq!(s.network_allow, vec!["*.clienta.com".to_string()]);
    }

    #[test]
    fn empty_zone_ceiling_no_narrowing() {
        let mut s = sb();
        s.network_allow = vec!["anything.com".into()];
        let dropped = apply_zone_ceilings(&mut s, "z", &ZoneConfig::default());
        assert_eq!(s.network_allow, vec!["anything.com".to_string()]);
        assert!(dropped.is_empty());
    }

    #[test]
    fn block_union_dedups() {
        let mut s = sb();
        s.network_block = vec!["a.com".into()];
        let zc = ZoneConfig {
            network_block: vec!["a.com".into(), "b.com".into()],
            ..Default::default()
        };
        apply_zone_ceilings(&mut s, "z", &zc);
        assert_eq!(
            s.network_block,
            vec!["a.com".to_string(), "b.com".to_string()]
        );
    }

    #[test]
    fn floor_raises_but_never_lowers() {
        let mut s = sb();
        s.profile = SandboxProfile::Open;
        let zc = ZoneConfig {
            sandbox_floor: Some(SandboxProfile::Sealed),
            ..Default::default()
        };
        apply_zone_ceilings(&mut s, "z", &zc);
        assert_eq!(s.profile, SandboxProfile::Sealed);

        // A lower floor never weakens an already-stricter member.
        let mut s2 = sb();
        s2.profile = SandboxProfile::Sealed;
        let zc2 = ZoneConfig {
            sandbox_floor: Some(SandboxProfile::Open),
            ..Default::default()
        };
        apply_zone_ceilings(&mut s2, "z", &zc2);
        assert_eq!(s2.profile, SandboxProfile::Sealed);
    }

    #[test]
    fn bundle_visibility() {
        assert!(bundle_visible("", "anything")); // global bundle
        assert!(bundle_visible("clientA", "clientA")); // own zone
        assert!(!bundle_visible("clientA", "clientB")); // foreign zone
        assert!(!bundle_visible("clientA", "")); // unzoned worktree
    }
}
