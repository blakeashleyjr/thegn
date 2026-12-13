//! Value-free CI credential placement reporting.
//!
//! The report describes the credential path, not the credential itself.  Keep
//! this seam pure so doctor and provider probes can share the same wording and
//! so a configured token, reference, or secret path can never enter output.

use crate::secret::SecretResolution;

/// The CI provider whose credential path is being described.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Github,
    Gitlab,
}

/// The placement family used by the CI command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    Local,
    Ssh,
    Provider,
}

/// Credential state with no secret-bearing data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialMode {
    /// GitHub's `gh` login, which reads host env/keyring locally or its own
    /// login on a remote placement.
    GithubCliManaged,
    /// No GitLab token is available; `glab` must use its own login.
    GitlabTokenRefAbsent,
    /// A GitLab token resolved. `explicit` distinguishes the shipped ambient
    /// env default, which permits remote fallback, from an explicit token,
    /// which the GitLab command refuses to forward remotely.
    GitlabTokenRefPresent { explicit: bool },
    /// A configured GitLab token reference did not resolve.
    GitlabTokenRefUnresolvable,
}

impl CredentialMode {
    const fn label(self) -> &'static str {
        match self {
            Self::GithubCliManaged => "github_cli_managed",
            Self::GitlabTokenRefAbsent => "gitlab_token_ref_absent",
            Self::GitlabTokenRefPresent { explicit: true } => "gitlab_token_ref_present_explicit",
            Self::GitlabTokenRefPresent { explicit: false } => "gitlab_token_ref_present_default",
            Self::GitlabTokenRefUnresolvable => "gitlab_token_ref_unresolvable",
        }
    }
}

/// Evidence level for a credential placement row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeEvidence {
    /// The placement follows from configuration only; no credential probe ran.
    ConfiguredNotProbed,
    /// An existing bounded local probe confirmed the placement.
    ProbedOk,
    /// An existing bounded local probe rejected the placement.
    ProbedFailed(String),
}

impl ProbeEvidence {
    /// The evidence wording used in the human-facing placement row.
    pub fn text(&self) -> String {
        match self {
            Self::ConfiguredNotProbed => "configured (not probed)".into(),
            Self::ProbedOk => "probed: ok".into(),
            Self::ProbedFailed(kind) => format!("probed: failed ({kind})"),
        }
    }

    /// The stable machine-facing state. Failure details stay in the text
    /// rendering, so this field remains a small, additive enum.
    pub const fn json_state(&self) -> &'static str {
        match self {
            Self::ConfiguredNotProbed => "not_probed",
            Self::ProbedOk => "ok",
            Self::ProbedFailed(_) => "failed",
        }
    }
}

/// One value-free credential placement row.
///
/// The human-facing line is rendered by [`Row::note`] from `detail` and the
/// current `probe`, so a bounded probe that replaces `probe` after
/// [`report`] can never leave the text and JSON evidence disagreeing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub provider: Provider,
    pub credential_mode: CredentialMode,
    pub placement: Placement,
    pub reachable: bool,
    pub probe: ProbeEvidence,
    /// The placement-specific wording, without the provider/placement prefix
    /// or the probe evidence suffix.
    pub detail: &'static str,
}

impl Placement {
    pub const ALL: [Self; 3] = [Self::Local, Self::Ssh, Self::Provider];

    const fn label(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Ssh => "ssh",
            Self::Provider => "provider",
        }
    }

    const fn is_remote(self) -> bool {
        !matches!(self, Self::Local)
    }
}

impl Provider {
    const fn label(self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::Gitlab => "gitlab",
        }
    }
}

/// Classify a resolved GitLab config field without retaining its value.
pub fn gitlab_mode(raw: &str, resolution: &SecretResolution) -> CredentialMode {
    match resolution {
        SecretResolution::Resolved(_) => CredentialMode::GitlabTokenRefPresent {
            explicit: raw != thegn_core::config::GitLabCiConfig::default().token,
        },
        SecretResolution::Failed if raw != thegn_core::config::GitLabCiConfig::default().token => {
            CredentialMode::GitlabTokenRefUnresolvable
        }
        SecretResolution::Absent | SecretResolution::Failed => CredentialMode::GitlabTokenRefAbsent,
    }
}

/// Every placement row the selected `[ci] provider` can use. `auto` resolves
/// per worktree from the origin, so it gets both providers' rows: GitHub
/// first, then GitLab (each row's note names its provider). `gitlab_mode` is
/// only evaluated when GitLab rows are emitted. Other kinds have no rows.
pub fn placement_rows(
    kind: thegn_core::config::CiProviderKind,
    gitlab_mode: impl FnOnce() -> CredentialMode,
) -> Vec<Row> {
    use thegn_core::config::CiProviderKind;
    let providers: Vec<(Provider, CredentialMode)> = match kind {
        CiProviderKind::Github => vec![(Provider::Github, CredentialMode::GithubCliManaged)],
        CiProviderKind::Gitlab => vec![(Provider::Gitlab, gitlab_mode())],
        CiProviderKind::Auto => vec![
            (Provider::Github, CredentialMode::GithubCliManaged),
            (Provider::Gitlab, gitlab_mode()),
        ],
        _ => Vec::new(),
    };
    providers
        .into_iter()
        .flat_map(|(provider, mode)| {
            Placement::ALL.map(|placement| report(provider, mode, placement))
        })
        .collect()
}

/// Build one value-free credential placement row.
pub fn report(provider: Provider, credential_mode: CredentialMode, placement: Placement) -> Row {
    let (reachable, detail) = match (provider, credential_mode, placement) {
        (Provider::Github, _, Placement::Local) => (true, "read from host keyring/env; reachable"),
        (Provider::Github, _, Placement::Ssh | Placement::Provider) => {
            (true, "read by remote CLI-managed auth; reachable")
        }
        (Provider::Gitlab, CredentialMode::GitlabTokenRefAbsent, Placement::Local) => (
            true,
            "read by host CLI-managed glab login; account identity unresolved; reachable",
        ),
        (Provider::Gitlab, CredentialMode::GitlabTokenRefAbsent, placement)
            if placement.is_remote() =>
        {
            (
                true,
                "remote glab auth state not verified; account identity unresolved; reachable",
            )
        }
        (Provider::Gitlab, CredentialMode::GitlabTokenRefPresent { .. }, Placement::Local) => {
            (true, "read from host env/configured secret; reachable")
        }
        (
            Provider::Gitlab,
            CredentialMode::GitlabTokenRefPresent { explicit: false },
            placement,
        ) if placement.is_remote() => (
            true,
            "not forwarded: remote glab auth state not verified; reachable",
        ),
        (Provider::Gitlab, CredentialMode::GitlabTokenRefPresent { explicit: true }, placement)
            if placement.is_remote() =>
        {
            (
                false,
                "refused: configured token is never forwarded to a remote; the remote glab login is not used; unreachable",
            )
        }
        (Provider::Gitlab, CredentialMode::GitlabTokenRefUnresolvable, Placement::Local) => {
            (false, "configured token ref is unresolvable; unreachable")
        }
        (Provider::Gitlab, CredentialMode::GitlabTokenRefUnresolvable, placement)
            if placement.is_remote() =>
        {
            (
                false,
                "configured token ref is unresolvable; remote glab login is not attempted; unreachable",
            )
        }
        (Provider::Gitlab, _, _) => (false, "unsupported CI credential mode; unreachable"),
    };
    Row {
        provider,
        credential_mode,
        placement,
        reachable,
        // Doctor deliberately does not add a network call or a new child
        // process merely to fill in this evidence. An existing bounded local
        // probe can replace this state at the call site when one is available.
        probe: ProbeEvidence::ConfiguredNotProbed,
        detail,
    }
}

impl Row {
    /// The human-facing placement line, with evidence taken from the row's
    /// current `probe`.
    pub fn note(&self) -> String {
        format!(
            "credential placement: {}/{} — {}; {}",
            self.provider.label(),
            self.placement.label(),
            self.detail,
            self.probe.text()
        )
    }

    /// Additive JSON representation for `doctor --json` credential rows.
    /// Values and references are intentionally absent.
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "provider": self.provider.label(),
            "credential_mode": self.credential_mode.label(),
            "placement": self.placement.label(),
            "reachable": self.reachable,
            "note": self.note(),
            "probe": self.probe.json_state(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_matrix_is_value_free_and_states_reachability() {
        let secret = "literal-token-configured-in-test";
        let cases = [
            (Provider::Github, CredentialMode::GithubCliManaged),
            (Provider::Gitlab, CredentialMode::GitlabTokenRefAbsent),
            (
                Provider::Gitlab,
                CredentialMode::GitlabTokenRefPresent { explicit: false },
            ),
            (
                Provider::Gitlab,
                CredentialMode::GitlabTokenRefPresent { explicit: true },
            ),
            (Provider::Gitlab, CredentialMode::GitlabTokenRefUnresolvable),
        ];

        for (provider, mode) in cases {
            for placement in Placement::ALL {
                let row = report(provider, mode, placement);
                assert!(!row.note().contains(secret));
                assert!(row.note().contains(placement.label()));
                if matches!(mode, CredentialMode::GitlabTokenRefUnresolvable) {
                    assert!(!row.reachable);
                }
                if provider == Provider::Gitlab && mode == CredentialMode::GitlabTokenRefAbsent {
                    assert!(row.note().contains("account identity unresolved"));
                }
                assert_eq!(row.probe.text(), "configured (not probed)");
                assert_eq!(row.probe.json_state(), "not_probed");
            }
        }

        let remote = report(
            Provider::Gitlab,
            CredentialMode::GitlabTokenRefPresent { explicit: true },
            Placement::Ssh,
        );
        assert!(!remote.reachable);
        assert!(
            remote
                .note()
                .contains("configured token is never forwarded to a remote")
        );
    }

    #[test]
    fn gitlab_mode_collapses_resolution_without_exposing_the_value() {
        let absent = gitlab_mode("env:GITLAB_TOKEN", &SecretResolution::Failed);
        assert_eq!(absent, CredentialMode::GitlabTokenRefAbsent);

        let present = gitlab_mode(
            "literal-token-configured-in-test",
            &SecretResolution::Resolved("literal-token-configured-in-test".into()),
        );
        assert_eq!(
            present,
            CredentialMode::GitlabTokenRefPresent { explicit: true }
        );
        let failed = gitlab_mode("keyring:missing", &SecretResolution::Failed);
        assert_eq!(failed, CredentialMode::GitlabTokenRefUnresolvable);
    }

    #[test]
    fn auto_provider_reports_both_github_and_gitlab_rows() {
        use thegn_core::config::CiProviderKind;
        let providers = |kind| {
            placement_rows(kind, || CredentialMode::GitlabTokenRefAbsent)
                .into_iter()
                .map(|row| (row.provider, row.placement))
                .collect::<Vec<_>>()
        };
        let github = Placement::ALL.map(|p| (Provider::Github, p));
        let gitlab = Placement::ALL.map(|p| (Provider::Gitlab, p));
        assert_eq!(providers(CiProviderKind::Github), github.to_vec());
        assert_eq!(providers(CiProviderKind::Gitlab), gitlab.to_vec());
        assert_eq!(
            providers(CiProviderKind::Auto),
            [github, gitlab].concat(),
            "auto may resolve to either provider, so both providers' rows show"
        );
        assert!(providers(CiProviderKind::None).is_empty());
        let mut called = false;
        let rows = placement_rows(CiProviderKind::Github, || {
            called = true;
            CredentialMode::GitlabTokenRefAbsent
        });
        assert_eq!(rows.len(), 3);
        assert!(
            !called,
            "a GitHub-only selection never resolves the GitLab token"
        );
    }

    #[test]
    fn note_and_json_follow_a_replaced_probe_state() {
        let mut row = report(
            Provider::Github,
            CredentialMode::GithubCliManaged,
            Placement::Local,
        );
        assert!(row.note().ends_with("configured (not probed)"));
        row.probe = ProbeEvidence::ProbedOk;
        assert!(row.note().ends_with("probed: ok"), "{}", row.note());
        assert!(!row.note().contains("not probed"));
        let json = row.json();
        assert_eq!(json["probe"], "ok");
        assert!(json["note"].as_str().unwrap().ends_with("probed: ok"));

        row.probe = ProbeEvidence::ProbedFailed("auth".into());
        assert_eq!(row.json()["probe"], "failed");
        assert!(row.note().ends_with("probed: failed (auth)"));
    }

    #[test]
    fn probe_evidence_has_stable_text_and_json_states() {
        let cases = [
            (
                ProbeEvidence::ConfiguredNotProbed,
                "configured (not probed)",
                "not_probed",
            ),
            (ProbeEvidence::ProbedOk, "probed: ok", "ok"),
            (
                ProbeEvidence::ProbedFailed("auth".into()),
                "probed: failed (auth)",
                "failed",
            ),
        ];
        for (evidence, text, json) in cases {
            assert_eq!(evidence.text(), text);
            assert_eq!(evidence.json_state(), json);
        }
    }
}
