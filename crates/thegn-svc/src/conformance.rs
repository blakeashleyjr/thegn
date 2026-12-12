//! Seam conformance: the cross-seam invariants every provider probe must
//! hold, asserted over the whole registry at once so a new seam or provider
//! is checked the day it lands (`openspec/specs/provider-seams`).
//!
//! Per-seam tests own the *specific* behavior (kind coverage, ladder order,
//! caps); this module owns the *shape*: every report names a known seam and a
//! non-empty id, every `Unavailable` carries a reason, every reserved
//! selection says so, factories return `None` exactly for deactivated
//! accounts, and a missing binary is reported by name.

use thegn_core::seam::{Availability, ProbeReport};

/// Every seam the registry may report. A new seam is added here in the same
/// change that adds its `*_probes` — the conformance tests fail either way
/// if the two drift.
pub const KNOWN_SEAMS: &[&str] = &[
    "ci",
    "forge",
    "issues",
    "calendar",
    "git",
    "editor",
    "files",
    "sandbox",
    "media",
    "push",
    "structural",
    "host_discovery",
    "weather",
    "debug",
    "inbox",
    "voice",
];

/// Shape invariants for a batch of probe reports (typically
/// `seam::registry::probes(cfg)`); panics with the offending report.
pub fn assert_report_invariants(reports: &[ProbeReport]) {
    assert!(
        !reports.is_empty(),
        "a probe registry never reports nothing"
    );
    for r in reports {
        assert!(
            KNOWN_SEAMS.contains(&r.seam.as_str()),
            "unknown seam {:?} — add it to conformance::KNOWN_SEAMS: {r:?}",
            r.seam
        );
        assert!(!r.id.trim().is_empty(), "empty provider id: {r:?}");
        if let Availability::Unavailable(reason) = &r.availability {
            assert!(
                !reason.trim().is_empty(),
                "Unavailable without a reason: {r:?}"
            );
        }
        for n in &r.notes {
            assert!(!n.trim().is_empty(), "empty note line: {r:?}");
        }
    }
}

/// The seam names present in a batch.
pub fn seams_of(reports: &[ProbeReport]) -> std::collections::BTreeSet<String> {
    reports.iter().map(|r| r.seam.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::issue::{IssueBackend, IssueCaps, IssueError};
    use crate::seam::registry::{binary_availability, probes};
    use futures_util::future::BoxFuture;
    use thegn_core::config::Config;
    use thegn_core::config_calendar::{CalendarAccount, CalendarProviderKind};
    use thegn_core::config_issues::{IssueAccount, IssueProviderKind};
    use thegn_core::issue::{Issue, IssueDetail, IssueDraft, IssueFilter, IssuePatch};
    use thegn_core::seam::Kind;

    fn hermetic_config() -> Config {
        let mut cfg = Config::default();
        cfg.host_discovery.tailnet.enabled = false;
        cfg.managed_tools.insert(
            "bugstalker".into(),
            thegn_core::managed_tool::ToolOverride {
                path: "/fixture/bs".into(),
                args: Vec::new(),
            },
        );
        cfg
    }

    #[test]
    fn default_config_reports_hold_the_shape() {
        // Keep the batch hermetic — don't shell out to a real tailscale client
        // (the disabled tailnet path still reports the host_discovery seam).
        let mut cfg = hermetic_config();
        cfg.host_discovery.tailnet.enabled = false;
        let reports = probes(&cfg);
        assert_report_invariants(&reports);
        // The always-on seams report even with nothing configured.
        for s in [
            "ci",
            "forge",
            "git",
            "editor",
            "files",
            "sandbox",
            "media",
            "host_discovery",
        ] {
            assert!(seams_of(&reports).contains(s), "missing {s}: {reports:?}");
        }
    }

    /// A config with every per-account seam populated reports one entry per
    /// account, and the shape still holds.
    #[test]
    fn fully_configured_registry_reports_every_account() {
        let mut cfg = hermetic_config();
        cfg.host_discovery.tailnet.enabled = false; // hermetic: no real tailscale exec
        for (name, provider) in [
            ("lin", IssueProviderKind::Linear),
            ("gh", IssueProviderKind::Github),
            ("jira", IssueProviderKind::Jira),
            ("kaneo", IssueProviderKind::Kaneo),
        ] {
            cfg.issues.issue_accounts.push(IssueAccount {
                name: name.into(),
                provider,
                token: "env:THEGN_CONFORMANCE_UNSET".into(),
                ..Default::default()
            });
        }
        for (name, provider) in [
            ("f", CalendarProviderKind::Ics),
            ("u", CalendarProviderKind::IcsUrl),
            ("d", CalendarProviderKind::CalDav),
            ("c", CalendarProviderKind::Command),
        ] {
            cfg.calendar.accounts.push(CalendarAccount {
                name: name.into(),
                provider,
                ..Default::default()
            });
        }
        let reports = probes(&cfg);
        assert_report_invariants(&reports);
        assert_eq!(
            reports.iter().filter(|r| r.seam == "issues").count(),
            4,
            "one issues report per account: {reports:?}"
        );
        for (kind, name, caps) in [
            (
                "linear",
                "lin",
                serde_json::json!({
                    "patch_status": true,
                    "patch_title": true,
                    "patch_assignee_me": false,
                    "patch_priority": true,
                    "comments": false,
                    "labels": false
                }),
            ),
            (
                "github",
                "gh",
                serde_json::json!({
                    "patch_status": true,
                    "patch_title": true,
                    "patch_assignee_me": false,
                    "patch_priority": false,
                    "comments": false,
                    "labels": false
                }),
            ),
            (
                "jira",
                "jira",
                serde_json::json!({
                    "patch_status": true,
                    "patch_title": true,
                    "patch_assignee_me": false,
                    "patch_priority": false,
                    "comments": false,
                    "labels": false
                }),
            ),
            (
                "kaneo",
                "kaneo",
                serde_json::json!({
                    "patch_status": true,
                    "patch_title": true,
                    "patch_assignee_me": false,
                    "patch_priority": true,
                    "comments": true,
                    "labels": true
                }),
            ),
        ] {
            let report = reports
                .iter()
                .find(|r| r.id == format!("{kind}:{name}"))
                .unwrap();
            assert_eq!(report.caps, caps, "{kind}: {report:?}");
        }
        assert!(
            reports.iter().filter(|r| r.seam == "calendar").count() >= 4,
            "one calendar report per account: {reports:?}"
        );
    }

    /// Opt-in seams that report nothing under the default config (inbox
    /// accounts, voice) still name a known seam once configured — the shape
    /// check must not panic on a seam the registry really reports.
    #[test]
    fn opt_in_seams_are_known_once_configured() {
        let mut cfg = hermetic_config();
        cfg.inbox
            .accounts
            .push(thegn_core::config_inbox::InboxAccount {
                name: "work".into(),
                kind: thegn_core::config_inbox::InboxKind::Command,
                ..Default::default()
            });
        cfg.voice.enabled = true;
        cfg.voice.kind = thegn_core::config::VoiceKind::Command;
        cfg.voice.command = vec!["thegn-conformance-no-such-transcriber".into()];
        let reports = probes(&cfg);
        for seam in ["inbox", "voice"] {
            assert!(
                seams_of(&reports).contains(seam),
                "missing {seam}: {reports:?}"
            );
        }
        assert_report_invariants(&reports);
    }

    /// Every reserved selection reports itself as reserved — the doctor
    /// explains *why* a seam is unavailable rather than omitting it.
    #[test]
    fn reserved_selections_report_reserved() {
        let mut cfg = hermetic_config();
        cfg.host_discovery.tailnet.enabled = false; // hermetic: no real tailscale exec
        cfg.ci.provider = thegn_core::config_ci::CiProviderKind::Drone;
        cfg.media.backend = thegn_core::config::MediaBackendKind::Spotify;
        cfg.media.enabled = true;
        let reports = probes(&cfg);
        assert_report_invariants(&reports);
        for seam in ["ci", "media"] {
            let r = reports.iter().find(|r| r.seam == seam).unwrap();
            match &r.availability {
                Availability::Unavailable(reason) => {
                    assert!(reason.contains("reserved"), "{seam}: {reason}")
                }
                other => panic!("{seam} should be reserved-unavailable, got {other:?}"),
            }
        }
    }

    /// A CLI-backed provider whose binary is absent reports `Unavailable`
    /// naming the binary (the NotInstalled honesty rule).
    #[test]
    fn missing_binary_is_reported_by_name() {
        match binary_availability("thegn-conformance-no-such-binary") {
            Availability::Unavailable(reason) => {
                assert!(
                    reason.contains("thegn-conformance-no-such-binary"),
                    "{reason}"
                );
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    /// Factories return `None` exactly for deactivated (`provider = "none"`)
    /// accounts and `Some` for every implemented kind — the per-account
    /// analogue of `seam::kind_coverage`.
    #[test]
    fn account_factories_cover_every_kind() {
        let isolated_state = thegn_core::testenv::IsolatedState::new();
        for k in IssueProviderKind::ALL {
            let a = IssueAccount {
                provider: *k,
                // Avoid Kaneo's legacy-token fallback, then assert it did not
                // open the state DB anyway in this isolated test environment.
                token: "offline-conformance-token".into(),
                ..Default::default()
            };
            let built = crate::issue::backend_from_account(
                &a,
                None,
                crate::issue::http::TrackerHttpBudget::process(),
            )
            .is_some();
            assert_eq!(
                built,
                *k != IssueProviderKind::None && !k.is_reserved(),
                "issue kind {k:?}"
            );
        }
        assert!(
            !isolated_state
                .state_home()
                .join("thegn/thegn.db")
                .exists(),
            "account factory loop opened the isolated state DB"
        );
        for k in CalendarProviderKind::ALL {
            let a = CalendarAccount {
                provider: *k,
                ..Default::default()
            };
            let built = crate::calendar::backend_from_account(
                &a,
                crate::calendar::AccountAdmission::isolated(
                    thegn_core::calendar::AdmissionBudget::default(),
                    thegn_core::calendar::Tz::UTC,
                ),
            )
            .is_some();
            assert_eq!(
                built,
                *k != CalendarProviderKind::None && !k.is_reserved(),
                "calendar kind {k:?}"
            );
        }
    }

    /// The file-manager seam factory builds every implemented kind and returns
    /// `None` for reserved ones (the seam analogue of `kind_coverage`).
    #[test]
    fn file_manager_factory_covers_every_kind() {
        use thegn_core::file_manager::{DrawerKind, file_manager_for_kind};
        let cfg = Config::default();
        for k in DrawerKind::ALL {
            let built = file_manager_for_kind(*k, &cfg).is_some();
            assert_eq!(built, !k.is_reserved(), "drawer kind {k:?}");
        }
    }

    /// Two registry runs over the same config agree — probes are pure
    /// snapshots (cheap by contract, no network), so doctor output is stable.
    #[test]
    fn probes_are_deterministic() {
        let mut cfg = hermetic_config();
        cfg.host_discovery.tailnet.enabled = false;
        let a = probes(&cfg);
        let b = probes(&cfg);
        let key = |rs: &[ProbeReport]| {
            rs.iter()
                .map(|r| format!("{}/{}", r.seam, r.id))
                .collect::<Vec<_>>()
        };
        assert_eq!(key(&a), key(&b));
    }

    fn expected_issue_caps(kind: IssueProviderKind) -> IssueCaps {
        match kind {
            IssueProviderKind::Kaneo => IssueCaps {
                comments: true,
                labels: true,
                patch_status: true,
                patch_title: true,
                patch_priority: true,
                ..Default::default()
            },
            IssueProviderKind::Linear => IssueCaps {
                patch_status: true,
                patch_title: true,
                patch_priority: true,
                ..Default::default()
            },
            IssueProviderKind::Github | IssueProviderKind::Jira => IssueCaps {
                patch_status: true,
                patch_title: true,
                ..Default::default()
            },
            IssueProviderKind::None => IssueCaps::default(),
        }
    }

    #[test]
    fn issue_capability_ledger_covers_every_provider_offline() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        for kind in IssueProviderKind::ALL {
            let backend = crate::issue::backend_from_account(
                &IssueAccount {
                    provider: *kind,
                    // Keep factory construction hermetic: an empty Kaneo
                    // token would trigger its legacy stored-token fallback,
                    // which reads the live state DB before the offline cap
                    // assertions even begin.
                    token: "offline-conformance-token".into(),
                    ..Default::default()
                },
                None,
                crate::issue::http::TrackerHttpBudget::process(),
            );
            if *kind == IssueProviderKind::None {
                assert!(backend.is_none());
                continue;
            }
            let backend = backend.expect("implemented issue kind has a backend");
            assert_eq!(backend.caps(), expected_issue_caps(*kind), "{kind:?}");

            // The false-cap path is intentionally exercised only on providers
            // whose optional methods are inherited defaults. Kaneo's positive
            // methods perform REST I/O and belong to its provider-local tests.
            if !backend.caps().comments {
                assert!(matches!(
                    rt.block_on(backend.add_comment("issue:1", "body")),
                    Err(IssueError::Unsupported("add_comment"))
                ));
            }
            if !backend.caps().labels {
                assert!(matches!(
                    rt.block_on(backend.attach_label("issue:1", "label")),
                    Err(IssueError::Unsupported("attach_label"))
                ));
                assert!(matches!(
                    rt.block_on(backend.detach_label("issue:1", "label")),
                    Err(IssueError::Unsupported("detach_label"))
                ));
            }
        }
    }

    #[test]
    fn issue_error_classification_covers_seam_contract() {
        use thegn_core::seam::{ErrorClass, SeamError};

        assert_eq!(
            IssueError::unsupported("comment").class(),
            ErrorClass::Unsupported
        );
        assert_eq!(IssueError::NotConfigured.class(), ErrorClass::NotConfigured);
        assert_eq!(
            IssueError::Auth("bad token".into()).class(),
            ErrorClass::Auth
        );
        assert_eq!(
            IssueError::Api("bad response".into()).class(),
            ErrorClass::Other
        );
        assert_eq!(
            IssueError::Parse("bad json".into()).class(),
            ErrorClass::Other
        );
        assert_eq!(
            IssueError::Subprocess("No such file or directory".into()).class(),
            ErrorClass::NotInstalled
        );
        assert_eq!(
            IssueError::Subprocess("vendor returned exit 1".into()).class(),
            ErrorClass::Other
        );
    }

    /// A small offline backend makes the ledger's caps ⇔ optional-method rule
    /// executable. Deliberate over- and underclaims must both be rejected.
    struct LedgerBackend {
        declared: IssueCaps,
        implemented: IssueCaps,
    }

    impl IssueBackend for LedgerBackend {
        fn provider_id(&self) -> &str {
            "ledger"
        }

        fn caps(&self) -> IssueCaps {
            self.declared
        }

        fn list_issues<'a>(
            &'a self,
            _filter: &'a IssueFilter,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            Box::pin(async { Err(IssueError::NotConfigured) })
        }

        fn get_issue<'a>(&'a self, _id: &'a str) -> BoxFuture<'a, Result<IssueDetail, IssueError>> {
            Box::pin(async { Err(IssueError::NotConfigured) })
        }

        fn create_issue<'a>(
            &'a self,
            _draft: &'a IssueDraft,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::NotConfigured) })
        }

        fn update_issue<'a>(
            &'a self,
            _id: &'a str,
            _patch: &'a IssuePatch,
        ) -> BoxFuture<'a, Result<Issue, IssueError>> {
            Box::pin(async { Err(IssueError::NotConfigured) })
        }

        fn search<'a>(
            &'a self,
            _query: &'a str,
            _limit: usize,
        ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
            Box::pin(async { Err(IssueError::NotConfigured) })
        }

        fn add_comment<'a>(
            &'a self,
            _id: &'a str,
            _body: &'a str,
        ) -> BoxFuture<'a, Result<(), IssueError>> {
            if self.implemented.comments {
                Box::pin(async { Ok(()) })
            } else {
                Box::pin(async { Err(IssueError::unsupported("add_comment")) })
            }
        }

        fn attach_label<'a>(
            &'a self,
            _id: &'a str,
            _label: &'a str,
        ) -> BoxFuture<'a, Result<(), IssueError>> {
            if self.implemented.labels {
                Box::pin(async { Ok(()) })
            } else {
                Box::pin(async { Err(IssueError::unsupported("attach_label")) })
            }
        }

        fn detach_label<'a>(
            &'a self,
            _id: &'a str,
            _label: &'a str,
        ) -> BoxFuture<'a, Result<(), IssueError>> {
            self.attach_label(_id, _label)
        }
    }

    fn assert_optional_contract(backend: &LedgerBackend, rt: &tokio::runtime::Runtime) {
        let comments = rt.block_on(backend.add_comment("issue:1", "body"));
        assert_eq!(comments.is_ok(), backend.caps().comments);
        let attach = rt.block_on(backend.attach_label("issue:1", "label"));
        assert_eq!(attach.is_ok(), backend.caps().labels);
        let detach = rt.block_on(backend.detach_label("issue:1", "label"));
        assert_eq!(detach.is_ok(), backend.caps().labels);
    }

    #[test]
    fn issue_capability_ledger_rejects_over_and_underclaims() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let overclaim = LedgerBackend {
            declared: IssueCaps {
                comments: true,
                labels: false,
                ..Default::default()
            },
            implemented: IssueCaps::default(),
        };
        assert!(std::panic::catch_unwind(|| assert_optional_contract(&overclaim, &rt)).is_err());

        let underclaim = LedgerBackend {
            declared: IssueCaps::default(),
            implemented: IssueCaps {
                comments: true,
                labels: false,
                ..Default::default()
            },
        };
        assert!(std::panic::catch_unwind(|| assert_optional_contract(&underclaim, &rt)).is_err());
    }
}
