//! Per-worktree ingress sharing — the *inbound* sibling of [`crate::sandbox`]'s
//! VPN seam.
//!
//! `[sandbox.vpn]` attaches a worktree's sandbox to an overlay for *egress*;
//! this module resolves a `[share]` config block into a [`ShareSpec`] that
//! exposes a worktree-local port at a public URL (a dev server, a PR preview, a
//! webhook/OAuth callback). Like the VPN seam, this is pure data: the behavior
//! (spawn the tunnel client, scrape its URL, tear it down) lives in
//! `thegn-svc::share`, and the host sequences it off the event loop.
//!
//! Provider knowledge is split exactly as the VPN seam: the config shape lives
//! in [`crate::config`], the resolved [`ShareSpec`] here, and the plan builders
//! plus subprocess I/O in `thegn-svc`. The [`ShareProviderKind`] enum lists the
//! built-in backends; it reserves nothing.

use crate::config::{
    BoreConfig, FrpConfig, IrohShareConfig, ShareConfig, ShareOnError, ShareProviderKind,
    ShareReach, ShareVisibility, TailscaleShareConfig,
};
use crate::msg;
use std::time::Duration;

/// A resolved request to expose one worktree-local port. Pure data assembled by
/// [`build_share_spec`]; any secrets-refs in `params` are left **unresolved**
/// here and dereferenced only at bring-up time in `thegn-svc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareSpec {
    pub provider: ShareProviderKind,
    /// A short, DNS/filesystem-safe id for the worktree (e.g. `app-feat`), used
    /// for stable per-worktree subdomains and the state dir.
    pub label: String,
    /// The worktree-local TCP port to expose (e.g. a dev server on 3000).
    pub local_port: u16,
    /// Who can reach the share (resolved against provider capability).
    pub visibility: ShareVisibility,
    pub on_error: ShareOnError,
    /// How long to wait for the share's URL to appear before applying `on_error`.
    pub ready_timeout: Duration,
    /// The selected provider's configuration (still carrying secrets-refs).
    pub params: ShareParams,
}

/// Provider-specific share parameters, mirroring the `[share.<provider>]`
/// sub-tables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareParams {
    Bore(BoreConfig),
    Frp(FrpConfig),
    Tailscale(TailscaleShareConfig),
    Iroh(IrohShareConfig),
}

/// Leave room for `-65535` when the default FRP web subdomain is generated.
const MAX_GENERATED_LABEL_BYTES: usize = 63 - 6;

/// Space reserved for the stable identity suffix on repaired labels.
const IDENTITY_SUFFIX_BYTES: usize = 8;

/// Label used when a worktree name has no ASCII alphanumerics to keep.
const FALLBACK_LABEL: &str = "worktree";

/// Sanitize a worktree path/name into a DNS/filesystem-safe label: lowercase
/// ASCII alphanumerics and inner `-`, at most 57 bytes (leaving room for the
/// generated FRP port suffix), never empty. A trailing path separator is
/// ignored. Repaired labels carry a stable suffix from the full worktree path
/// so fallback and truncated names remain distinct.
pub fn label_for(worktree: &str) -> String {
    // Hash the same separator-trimmed path the basename comes from, so
    // `/wt/x/` and `/wt/x` get one label even when it carries the suffix.
    let worktree = worktree.trim_end_matches(['/', '\\']);
    let base = crate::util::basename(worktree);
    let s: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let s = s.trim_matches('-');
    if s.is_empty() {
        return format!(
            "{FALLBACK_LABEL}-{}",
            crate::util::short_hash(worktree, IDENTITY_SUFFIX_BYTES)
        );
    }
    if s.len() <= MAX_GENERATED_LABEL_BYTES {
        return s.to_string();
    }
    // Every sanitized char is ASCII, so byte slicing is on a char boundary.
    let prefix_bytes = MAX_GENERATED_LABEL_BYTES - IDENTITY_SUFFIX_BYTES - 1;
    let prefix = s[..prefix_bytes].trim_end_matches('-');
    format!(
        "{prefix}-{}",
        crate::util::short_hash(worktree, IDENTITY_SUFFIX_BYTES)
    )
}

/// Resolve a `[share]` config block into a [`ShareSpec`] for `local_port` on the
/// worktree identified by `label` (see [`label_for`]).
///
/// `reach` selects the provider via the `[share] public`/`team`/`peer` keys
/// (intent-first); `None` falls back to the single `[share] provider`. Returns
/// `None` when the resolved provider is `none` (sharing disabled, or that reach
/// is unset). Reconciles the requested visibility with provider capability.
pub fn build_share_spec(
    cfg: &ShareConfig,
    label: &str,
    local_port: u16,
    reach: Option<ShareReach>,
) -> Option<ShareSpec> {
    let provider = match reach {
        Some(r) => cfg.reach_provider(r),
        None => cfg.provider,
    };
    let params = match provider {
        ShareProviderKind::None => return None,
        ShareProviderKind::Bore => ShareParams::Bore(cfg.bore.clone()),
        ShareProviderKind::Frp => ShareParams::Frp(cfg.frp.clone()),
        ShareProviderKind::Tailscale => ShareParams::Tailscale(cfg.tailscale.clone()),
        ShareProviderKind::Iroh => ShareParams::Iroh(cfg.iroh.clone()),
    };
    let visibility = reconcile_visibility(cfg.visibility, &params);
    Some(ShareSpec {
        provider,
        label: label.to_string(),
        local_port,
        visibility,
        on_error: cfg.on_error,
        ready_timeout: Duration::from_secs(cfg.ready_timeout_secs),
        params,
    })
}

/// Resolve the effective visibility against provider capability. bore/frp are
/// public-only (a `private` request downgrades with a warning). tailscale is
/// authoritative: `funnel` ⇒ public, `serve` ⇒ private, regardless of the
/// requested visibility.
fn reconcile_visibility(requested: ShareVisibility, params: &ShareParams) -> ShareVisibility {
    match (requested, params) {
        (_, ShareParams::Tailscale(ts)) => {
            if ts.funnel {
                ShareVisibility::Public
            } else {
                ShareVisibility::Private
            }
        }
        // iroh is peer-to-peer: a ticket holder connects, never the public web.
        (_, ShareParams::Iroh(_)) => ShareVisibility::Private,
        (ShareVisibility::Private, ShareParams::Bore(_) | ShareParams::Frp(_)) => {
            msg::warn(
                "share: this backend only supports public shares; using 'public' \
                 (use the tailscale/iroh backend for private shares)",
            );
            ShareVisibility::Public
        }
        (v, _) => v,
    }
}

/// Liveness of a share row's recorded owner, from its recorded identity and the live start time of that pid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareOwnerState {
    Unrecorded,
    Alive,
    Exited,
}

impl ShareOwnerState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unrecorded => "unrecorded",
            Self::Alive => "alive",
            Self::Exited => "exited",
        }
    }
}

pub fn share_owner_state(
    owner: Option<crate::models::ShareOwner>,
    live_start_ticks: Option<u64>,
) -> ShareOwnerState {
    match owner {
        None => ShareOwnerState::Unrecorded,
        Some(owner) if live_start_ticks == Some(owner.start_ticks) => ShareOwnerState::Alive,
        Some(_) => ShareOwnerState::Exited,
    }
}

/// Lifecycle state of a share row. `as_str` is the exact text stored in `shares.state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShareState {
    /// A row recorded before exposure; the tunnel may or may not be public yet.
    Starting,
    /// The provider reported a public/served URL and the row was committed.
    Up,
    /// Teardown requested and not yet verified.
    Stopping,
    /// Liveness cannot be established from the recorded identity; needs reconciliation.
    Unknown,
    /// Start or teardown failed; the row is a tombstone that stays visible until stopped or forgotten.
    Failed,
}

/// What a reader that finds a row in a given state, after a crash, must do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareRecovery {
    /// Leave the row alone: its owner is alive, or it is an inert tombstone.
    Keep,
    /// The exposure may exist without an owner: tear it down, then record Failed.
    TearDownThenFail,
    /// Teardown was requested and never confirmed: retry it.
    RetryTeardown,
    /// Re-read provider/process truth before trusting the row.
    Reconcile,
}

impl ShareRecovery {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::TearDownThenFail => "tear_down_then_fail",
            Self::RetryTeardown => "retry_teardown",
            Self::Reconcile => "reconcile",
        }
    }

    pub fn hint(self) -> Option<&'static str> {
        match self {
            Self::Keep => None,
            Self::TearDownThenFail => Some("needs teardown"),
            Self::RetryTeardown => Some("retry: thegn share stop"),
            Self::Reconcile => Some("needs reconcile"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareTransitionRefused {
    pub worktree: String,
    pub local_port: u16,
    pub to: String,
}

impl std::fmt::Display for ShareTransitionRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "share on port {} cannot move to `{}` from its recorded state",
            self.local_port, self.to
        )
    }
}

impl std::error::Error for ShareTransitionRefused {}

impl ShareState {
    pub const ALL: [ShareState; 5] = [
        Self::Starting,
        Self::Up,
        Self::Stopping,
        Self::Unknown,
        Self::Failed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Up => "up",
            Self::Stopping => "stopping",
            Self::Unknown => "unknown",
            Self::Failed => "failed",
        }
    }

    /// Exact, case-sensitive inverse of [`ShareState::as_str`]; `None` for any other text.
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|state| state.as_str() == text)
    }

    /// Whether a row may move from `self` to `next`. Writing the same state again is always allowed (idempotent retry).
    /// The table (rows = from, columns = to):
    /// Starting -> Up, Failed, Stopping; Up -> Stopping, Failed, Unknown; Stopping -> Failed;
    /// Unknown -> Up, Failed, Stopping; Failed -> Starting (an explicit restart, new generation), Stopping (retry a leftover teardown).
    /// A successful teardown deletes the row, so "gone" is not a state.
    pub fn may_become(self, next: ShareState) -> bool {
        use ShareState::{Failed, Starting, Stopping, Unknown, Up};
        self == next
            || matches!(
                (self, next),
                (Starting, Up | Failed | Stopping)
                    | (Up, Stopping | Failed | Unknown)
                    | (Stopping, Failed)
                    | (Unknown, Up | Failed | Stopping)
                    | (Failed, Starting | Stopping)
            )
    }

    /// Crash-recovery decision for a row found in `self` whose recorded owner process is `owner`.
    pub fn recovery(self, owner: ShareOwnerState) -> ShareRecovery {
        match (self, owner) {
            (Self::Failed, _) => ShareRecovery::Keep,
            (Self::Stopping, _) => ShareRecovery::RetryTeardown,
            (Self::Unknown, _) => ShareRecovery::Reconcile,
            (Self::Starting, ShareOwnerState::Alive) | (Self::Up, ShareOwnerState::Alive) => {
                ShareRecovery::Keep
            }
            (Self::Starting, ShareOwnerState::Exited | ShareOwnerState::Unrecorded) => {
                ShareRecovery::TearDownThenFail
            }
            (Self::Up, ShareOwnerState::Exited | ShareOwnerState::Unrecorded) => {
                ShareRecovery::Reconcile
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::WorktreeAuxStore;

    fn enabled_cfg() -> ShareConfig {
        ShareConfig {
            provider: ShareProviderKind::Bore,
            ..ShareConfig::default()
        }
    }

    #[test]
    fn share_state_names_round_trip_and_unknown_text_is_refused() {
        let names = ["starting", "up", "stopping", "unknown", "failed"];
        for (state, name) in ShareState::ALL.into_iter().zip(names) {
            assert_eq!(state.as_str(), name);
            assert_eq!(ShareState::parse(state.as_str()), Some(state));
        }
        for text in ["", "UP", "Up", "up ", "running"] {
            assert_eq!(
                ShareState::parse(text),
                None,
                "unexpectedly parsed {text:?}"
            );
        }
    }

    #[test]
    fn share_state_transition_table_is_pinned_cell_by_cell() {
        const EXPECTED: [[bool; 5]; 5] = [
            [true, true, true, false, true],
            [false, true, true, true, true],
            [false, false, true, false, true],
            [false, true, true, true, true],
            [true, false, true, false, true],
        ];
        for (row, from) in ShareState::ALL.into_iter().enumerate() {
            for (col, to) in ShareState::ALL.into_iter().enumerate() {
                assert_eq!(
                    from.may_become(to),
                    EXPECTED[row][col],
                    "unexpected transition {from:?} -> {to:?}"
                );
            }
        }
    }

    #[test]
    fn share_recovery_text_and_hints_are_total() {
        let entries = [
            (ShareRecovery::Keep, "keep", None),
            (
                ShareRecovery::TearDownThenFail,
                "tear_down_then_fail",
                Some("needs teardown"),
            ),
            (
                ShareRecovery::RetryTeardown,
                "retry_teardown",
                Some("retry: thegn share stop"),
            ),
            (
                ShareRecovery::Reconcile,
                "reconcile",
                Some("needs reconcile"),
            ),
        ];
        for (recovery, name, hint) in entries {
            assert_eq!(recovery.as_str(), name);
            assert_eq!(recovery.hint(), hint);
        }
        let hints = [
            ShareRecovery::TearDownThenFail.hint().unwrap(),
            ShareRecovery::RetryTeardown.hint().unwrap(),
            ShareRecovery::Reconcile.hint().unwrap(),
        ];
        for (index, hint) in hints.iter().enumerate() {
            assert!(!hints[index + 1..].contains(hint));
        }
    }

    #[test]
    fn share_transition_refused_message_names_the_port_and_target() {
        let refusal = ShareTransitionRefused {
            worktree: "/wt/a".to_string(),
            local_port: 3000,
            to: "up".to_string(),
        };
        let message = refusal.to_string();
        assert!(message.contains("3000"));
        assert!(message.contains("up"));
    }

    #[test]
    fn upsert_share_refuses_every_illegal_same_generation_transition() {
        for from in ShareState::ALL {
            for to in ShareState::ALL {
                let db = crate::db::Db::open_memory().unwrap();
                db.upsert_share("/wt/a", 3000, 7, "bore", None, from.as_str())
                    .unwrap();

                let result = db.upsert_share("/wt/a", 3000, 7, "bore", None, to.as_str());
                assert_eq!(result.is_ok(), from.may_become(to), "{from:?} -> {to:?}");
                let rows = db.list_shares().unwrap();
                assert_eq!(rows.len(), 1);
                if from.may_become(to) {
                    assert_eq!(rows[0].state, to.as_str());
                } else {
                    let error = result.unwrap_err();
                    let refusal = error
                        .downcast_ref::<ShareTransitionRefused>()
                        .expect("illegal transition has typed refusal");
                    assert_eq!(refusal.worktree, "/wt/a");
                    assert_eq!(refusal.local_port, 3000);
                    assert_eq!(refusal.to, to.as_str());
                    assert_eq!(rows[0].state, from.as_str());
                }
            }
        }
    }

    #[test]
    fn upsert_share_fences_generations_and_allows_idempotent_writes() {
        let db = crate::db::Db::open_memory().unwrap();
        db.upsert_share("/wt/a", 3000, 7, "bore", None, "up")
            .unwrap();
        let stale_reservation =
            db.upsert_share("/wt/a", 3000, 8, "bore", None, "starting");
        assert!(
            stale_reservation.is_err(),
            "another generation cannot claim a live key"
        );
        let rows = db.list_shares().unwrap();
        assert_eq!(rows[0].state, "up");
        assert_eq!(rows[0].generation, 7);

        assert!(!db.delete_share_generation("/wt/a", 3000, 8).unwrap());
        assert!(db.delete_share_generation("/wt/a", 3000, 7).unwrap());
        db.upsert_share("/wt/a", 3000, 8, "bore", None, "starting")
            .unwrap();

        db.upsert_share(
            "/wt/idempotent",
            3000,
            7,
            "bore",
            Some("https://old.test"),
            "up",
        )
        .unwrap();
        db.upsert_share(
            "/wt/idempotent",
            3000,
            7,
            "bore",
            Some("https://new.test"),
            "up",
        )
        .unwrap();
        db.upsert_share("/wt/b", 3000, 7, "bore", None, "running")
            .unwrap();
        db.upsert_share("/wt/b", 3000, 7, "bore", None, "up")
            .unwrap();
        db.upsert_share("/wt/c", 3000, 7, "bore", None, "up")
            .unwrap();
        db.upsert_share("/wt/c", 3000, 7, "bore", None, "weird")
            .unwrap();

        let rows = db.list_shares().unwrap();
        assert!(rows.iter().any(|row| {
            row.worktree == "/wt/a" && row.generation == 8 && row.state == "starting"
        }));
        assert!(rows.iter().any(|row| {
            row.worktree == "/wt/idempotent"
                && row.state == "up"
                && row.public_url.as_deref() == Some("https://new.test")
        }));
        assert!(
            rows.iter()
                .any(|row| row.worktree == "/wt/b" && row.state == "up")
        );
        assert!(
            rows.iter()
                .any(|row| row.worktree == "/wt/c" && row.state == "weird")
        );
    }

    #[test]
    fn share_state_only_failed_may_restart_and_nothing_returns_to_starting_otherwise() {
        for from in ShareState::ALL {
            if !matches!(from, ShareState::Starting | ShareState::Failed) {
                assert!(!from.may_become(ShareState::Starting));
            }
        }
        assert!(ShareState::Failed.may_become(ShareState::Starting));
        for from in [ShareState::Up, ShareState::Unknown, ShareState::Stopping] {
            assert!(!from.may_become(ShareState::Starting));
        }
        assert!(!ShareState::Stopping.may_become(ShareState::Up));
        assert!(!ShareState::Stopping.may_become(ShareState::Unknown));
    }

    #[test]
    fn share_state_recovery_table_covers_every_state_and_owner_pair() {
        const EXPECTED: [[ShareRecovery; 3]; 5] = [
            [
                ShareRecovery::TearDownThenFail,
                ShareRecovery::Keep,
                ShareRecovery::TearDownThenFail,
            ],
            [
                ShareRecovery::Reconcile,
                ShareRecovery::Keep,
                ShareRecovery::Reconcile,
            ],
            [
                ShareRecovery::RetryTeardown,
                ShareRecovery::RetryTeardown,
                ShareRecovery::RetryTeardown,
            ],
            [
                ShareRecovery::Reconcile,
                ShareRecovery::Reconcile,
                ShareRecovery::Reconcile,
            ],
            [
                ShareRecovery::Keep,
                ShareRecovery::Keep,
                ShareRecovery::Keep,
            ],
        ];
        let owners = [
            ShareOwnerState::Unrecorded,
            ShareOwnerState::Alive,
            ShareOwnerState::Exited,
        ];
        for (row, state) in ShareState::ALL.into_iter().enumerate() {
            for (col, owner) in owners.into_iter().enumerate() {
                assert_eq!(
                    state.recovery(owner),
                    EXPECTED[row][col],
                    "unexpected recovery for {state:?} with owner {owner:?}"
                );
            }
        }
    }

    #[test]
    fn share_state_recovery_never_keeps_an_unowned_starting_share() {
        for owner in [ShareOwnerState::Unrecorded, ShareOwnerState::Exited] {
            assert_eq!(
                ShareState::Starting.recovery(owner),
                ShareRecovery::TearDownThenFail
            );
        }
    }

    #[test]
    fn share_owner_state_is_alive_only_on_an_exact_start_match() {
        let owner = crate::models::ShareOwner {
            pid: 42,
            start_ticks: 99,
        };
        assert_eq!(share_owner_state(None, None), ShareOwnerState::Unrecorded);
        assert_eq!(
            share_owner_state(Some(owner), Some(99)),
            ShareOwnerState::Alive
        );
        assert_eq!(
            share_owner_state(Some(owner), Some(100)),
            ShareOwnerState::Exited
        );
        assert_eq!(
            share_owner_state(Some(owner), None),
            ShareOwnerState::Exited
        );
        assert_eq!(ShareOwnerState::Unrecorded.as_str(), "unrecorded");
        assert_eq!(ShareOwnerState::Alive.as_str(), "alive");
        assert_eq!(ShareOwnerState::Exited.as_str(), "exited");
    }

    #[test]
    fn disabled_provider_yields_none() {
        let cfg = ShareConfig::default(); // provider = none
        assert!(build_share_spec(&cfg, "wt", 3000, None).is_none());
    }

    #[test]
    fn bore_resolves_with_port_and_timeout() {
        let mut cfg = enabled_cfg();
        cfg.ready_timeout_secs = 7;
        let spec = build_share_spec(&cfg, "wt", 8080, None).expect("enabled");
        assert_eq!(spec.provider, ShareProviderKind::Bore);
        assert_eq!(spec.local_port, 8080);
        assert_eq!(spec.ready_timeout, Duration::from_secs(7));
        assert!(matches!(spec.params, ShareParams::Bore(_)));
    }

    #[test]
    fn bore_downgrades_private_to_public() {
        let mut cfg = enabled_cfg();
        cfg.visibility = ShareVisibility::Private;
        let spec = build_share_spec(&cfg, "wt", 3000, None).expect("enabled");
        assert_eq!(spec.visibility, ShareVisibility::Public);
    }

    #[test]
    fn bore_keeps_explicit_public() {
        let mut cfg = enabled_cfg();
        cfg.visibility = ShareVisibility::Public;
        let spec = build_share_spec(&cfg, "wt", 3000, None).expect("enabled");
        assert_eq!(spec.visibility, ShareVisibility::Public);
    }

    #[test]
    fn config_enums_round_trip() {
        use crate::config::{ShareOnError, ShareVisibility};
        assert_eq!(
            ShareProviderKind::from_str_validated("bore"),
            Ok(ShareProviderKind::Bore)
        );
        assert_eq!(
            ShareProviderKind::from_str_validated("off"),
            Ok(ShareProviderKind::None)
        );
        assert_eq!(ShareProviderKind::Bore.as_str(), "bore");
        assert!(ShareProviderKind::from_str_validated("nope").is_err());

        assert_eq!(
            ShareVisibility::from_str_validated("private"),
            Ok(ShareVisibility::Private)
        );
        assert_eq!(ShareVisibility::Public.as_str(), "public");

        assert_eq!(
            ShareOnError::from_str_validated("warn"),
            Ok(ShareOnError::Warn)
        );
        assert_eq!(ShareOnError::Fail.as_str(), "fail");

        // Unknown values are infallible at deserialize time → default.
        assert!(ShareConfig::default().provider == ShareProviderKind::None);
    }

    #[test]
    fn params_carry_bore_config_verbatim() {
        let mut cfg = enabled_cfg();
        cfg.bore.to = "relay.example.com".into();
        cfg.bore.remote_port = 9000;
        let spec = build_share_spec(&cfg, "wt", 3000, None).expect("enabled");
        let ShareParams::Bore(b) = spec.params else {
            panic!("expected bore params");
        };
        assert_eq!(b.to, "relay.example.com");
        assert_eq!(b.remote_port, 9000);
    }

    #[test]
    fn frp_resolves_and_carries_config() {
        let mut cfg = ShareConfig {
            provider: ShareProviderKind::Frp,
            ..ShareConfig::default()
        };
        cfg.frp.server_addr = "frps.example.com".into();
        cfg.frp.subdomain_host = "share.example.com".into();
        let spec = build_share_spec(&cfg, "app-feat", 3000, None).expect("enabled");
        assert_eq!(spec.provider, ShareProviderKind::Frp);
        assert_eq!(spec.label, "app-feat");
        let ShareParams::Frp(f) = spec.params else {
            panic!("expected frp params");
        };
        assert_eq!(f.server_addr, "frps.example.com");
    }

    #[test]
    fn label_for_sanitizes_worktree_path() {
        assert_eq!(label_for("/home/u/code/app/Feat_1"), "feat-1");
        assert_eq!(label_for("plain"), "plain");
    }

    #[test]
    fn label_for_is_always_a_valid_dns_label() {
        fn is_dns_label(label: &str) -> bool {
            let bytes = label.as_bytes();
            !bytes.is_empty()
                && bytes.len() <= MAX_GENERATED_LABEL_BYTES
                && bytes[0].is_ascii_alphanumeric()
                && bytes[bytes.len() - 1].is_ascii_alphanumeric()
                && bytes
                    .iter()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        }
        let long = format!("/wt/{}", "feature-".repeat(12));
        for worktree in [
            "/wt/app/feat/",
            "/wt/日本語",
            "/wt/___",
            "/",
            "",
            long.as_str(),
            "/wt/ab_cd",
        ] {
            let label = label_for(worktree);
            assert!(is_dns_label(&label), "{worktree:?} -> {label:?}");
        }
        assert_eq!(label_for("/wt/app/feat/"), "feat");
        assert!(label_for("/wt/日本語").starts_with("worktree-"));
        assert!(label_for(&long).starts_with("feature-feature"));
    }

    #[test]
    fn label_for_ignores_a_trailing_separator_in_repaired_labels() {
        let long = format!("/wt/{}", "feature-".repeat(12));
        for worktree in ["/wt/日本語", long.as_str()] {
            let label = label_for(worktree);
            assert_eq!(label_for(&format!("{worktree}/")), label, "{worktree:?}");
            assert_eq!(label_for(&format!("{worktree}\\")), label, "{worktree:?}");
        }
    }

    #[test]
    fn repaired_worktree_labels_keep_distinct_identities() {
        let japanese = label_for("/wt/日本語");
        let chinese = label_for("/wt/中文");
        assert_ne!(japanese, chinese);

        let prefix = "feature-".repeat(12);
        let first = label_for(&format!("/wt/{prefix}one"));
        let second = label_for(&format!("/wt/{prefix}two"));
        assert_ne!(first, second);
        assert!(first.len() <= MAX_GENERATED_LABEL_BYTES);
        assert!(second.len() <= MAX_GENERATED_LABEL_BYTES);
    }

    #[test]
    fn tailscale_visibility_follows_serve_vs_funnel() {
        // serve ⇒ private (tailnet), regardless of requested visibility.
        let mut cfg = ShareConfig {
            provider: ShareProviderKind::Tailscale,
            visibility: ShareVisibility::Public,
            ..ShareConfig::default()
        };
        let spec = build_share_spec(&cfg, "wt", 3000, None).expect("enabled");
        assert_eq!(spec.visibility, ShareVisibility::Private);
        assert!(matches!(spec.params, ShareParams::Tailscale(_)));

        // funnel ⇒ public.
        cfg.tailscale.funnel = true;
        let spec = build_share_spec(&cfg, "wt", 3000, None).expect("enabled");
        assert_eq!(spec.visibility, ShareVisibility::Public);
    }

    #[test]
    fn iroh_is_always_peer_private() {
        let cfg = ShareConfig {
            provider: ShareProviderKind::Iroh,
            visibility: ShareVisibility::Public, // requested public…
            ..ShareConfig::default()
        };
        let spec = build_share_spec(&cfg, "wt", 3000, None).expect("enabled");
        assert_eq!(spec.visibility, ShareVisibility::Private); // …resolved private
        assert!(matches!(spec.params, ShareParams::Iroh(_)));
    }

    #[test]
    fn reach_round_trip_and_resolution() {
        assert_eq!(ShareReach::from_str_validated("team"), Ok(ShareReach::Team));
        assert_eq!(ShareReach::Peer.as_str(), "peer");

        // Reach keys map to providers; an unset reach yields `none`.
        let cfg = ShareConfig {
            public: ShareProviderKind::Frp,
            team: ShareProviderKind::Tailscale,
            ..ShareConfig::default()
        };
        // build with reach=team resolves to tailscale.
        let mut tcfg = cfg.clone();
        tcfg.tailscale.funnel = false;
        let spec = build_share_spec(&tcfg, "wt", 3000, Some(ShareReach::Team)).expect("team");
        assert_eq!(spec.provider, ShareProviderKind::Tailscale);
        // peer is unset → no spec.
        assert!(build_share_spec(&cfg, "wt", 3000, Some(ShareReach::Peer)).is_none());
        // reach=None falls back to `provider` (none here) → no spec.
        assert!(build_share_spec(&cfg, "wt", 3000, None).is_none());
    }

    #[test]
    fn configured_reaches_orders_and_respects_allow_public() {
        let mut cfg = ShareConfig {
            public: ShareProviderKind::Frp,
            team: ShareProviderKind::Tailscale,
            peer: ShareProviderKind::Iroh,
            ..ShareConfig::default()
        };
        assert_eq!(
            cfg.configured_reaches(),
            vec![ShareReach::Public, ShareReach::Team, ShareReach::Peer]
        );
        // allow_public=false drops the public reach (the guard would refuse it).
        cfg.allow_public = false;
        assert_eq!(
            cfg.configured_reaches(),
            vec![ShareReach::Team, ShareReach::Peer]
        );
        // Only `provider` set ⇒ no configured reaches (no picker).
        let only_provider = ShareConfig {
            provider: ShareProviderKind::Bore,
            ..ShareConfig::default()
        };
        assert!(only_provider.configured_reaches().is_empty());
    }

    #[test]
    fn new_share_enums_round_trip() {
        use crate::config::FrpProxyType;
        assert_eq!(
            ShareProviderKind::from_str_validated("frp"),
            Ok(ShareProviderKind::Frp)
        );
        assert_eq!(
            ShareProviderKind::from_str_validated("ts"),
            Ok(ShareProviderKind::Tailscale)
        );
        assert_eq!(
            ShareProviderKind::from_str_validated("dumbpipe"),
            Ok(ShareProviderKind::Iroh)
        );
        assert_eq!(ShareProviderKind::Frp.as_str(), "frp");
        assert_eq!(
            FrpProxyType::from_str_validated("tcp"),
            Ok(FrpProxyType::Tcp)
        );
        assert_eq!(FrpProxyType::Https.as_str(), "https");
        assert!(FrpProxyType::from_str_validated("nope").is_err());
    }
}
