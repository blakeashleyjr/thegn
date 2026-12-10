//! Canonical issue identity helpers for pipeline admission (THE-262).

use crate::identity::RepositoryId;
use sha2::{Digest, Sha256};
use std::fmt;

/// The domain used to derive persisted pipeline lease names.
const PIPELINE_LEASE_DOMAIN: &[u8] = b"thegn/pipeline-lease/v1\0";

/// Issue or run identity protected by a pipeline lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelineLeaseScope<'a> {
    Issue(&'a str),
    Run(&'a str),
}

/// Build the one persisted lease key for a repository authority and pipeline scope.
///
/// Issue scopes use the roster's canonical issue spelling and fold ASCII case,
/// matching [`same_issue`]'s issue-key comparison. Run scopes are opaque,
/// case-sensitive printable ASCII identifiers. The repository component comes
/// from Git's canonical common-directory identity, so checkout basenames and
/// linked worktree paths cannot create separate claims for one repository.
pub fn canonical_pipeline_lease_name(
    repository: RepositoryId,
    scope: PipelineLeaseScope<'_>,
) -> Result<String, IssueIdentityError> {
    let (kind, canonical_scope) = match scope {
        PipelineLeaseScope::Issue(raw) => (
            b"issue".as_slice(),
            if raw.len() > 128 {
                return Err(IssueIdentityError::Invalid {
                    raw: raw.to_string(),
                });
            } else {
                canonical_issue_id(raw)?.to_ascii_lowercase()
            },
        ),
        PipelineLeaseScope::Run(raw) => {
            if raw.is_empty()
                || raw.len() > 128
                || !raw.bytes().all(|byte| (b'!'..=b'~').contains(&byte))
            {
                return Err(IssueIdentityError::Invalid {
                    raw: raw.to_string(),
                });
            }
            (b"run".as_slice(), raw.to_string())
        }
    };

    let mut hash = Sha256::new();
    hash.update(PIPELINE_LEASE_DOMAIN);
    hash.update(kind);
    hash.update([0]);
    hash.update(canonical_scope.as_bytes());
    let digest = hash.finalize();
    let mut name = format!("pl1:{}:", repository.hex());
    for byte in &digest[..20] {
        name.push_str(&format!("{byte:02x}"));
    }
    Ok(name)
}

/// Split an issue id using the historical pipeline artifact-key rule.
///
/// The first component is a provider only when there is a non-empty suffix.
pub fn split_issue_id(issue_id: &str) -> (Option<&str>, &str) {
    match issue_id.split_once(':') {
        Some((provider, key)) if !key.is_empty() => (Some(provider), key),
        _ => (None, issue_id),
    }
}

/// A malformed issue id at a roster write boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssueIdentityError {
    Invalid { raw: String },
}

impl fmt::Display for IssueIdentityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid { raw } => write!(f, "invalid pipeline issue id {raw:?}"),
        }
    }
}

impl std::error::Error for IssueIdentityError {}

/// Trim and normalize the provider portion of an issue id for persistence.
pub fn canonical_issue_id(raw: &str) -> Result<String, IssueIdentityError> {
    let invalid = || IssueIdentityError::Invalid {
        raw: raw.to_string(),
    };
    if raw.chars().any(char::is_control) {
        return Err(invalid());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return Err(invalid());
    }
    if trimmed.ends_with(':') {
        return Err(invalid());
    }
    let (provider, key) = split_issue_id(trimmed);
    if let Some(provider) = provider {
        if provider.is_empty()
            || !provider
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(invalid());
        }
        Ok(format!("{}:{key}", provider.to_ascii_lowercase()))
    } else {
        Ok(key.to_string())
    }
}

/// Resolve aliases to the roster's stable spelling when its provider can be
/// determined. Multiple provider matches leave an unprefixed id unresolved.
pub fn admission_issue_id(raw: &str, existing: &[String]) -> Result<String, IssueIdentityError> {
    let canonical = canonical_issue_id(raw)?;
    let key = split_issue_id(&canonical).1;
    let candidates = existing
        .iter()
        .filter_map(|candidate| {
            let candidate = canonical_issue_id(candidate).ok()?;
            split_issue_id(&candidate)
                .1
                .eq_ignore_ascii_case(key)
                .then_some(candidate)
        })
        .collect::<std::collections::BTreeSet<_>>();
    let providers = candidates
        .iter()
        .filter_map(|candidate| split_issue_id(candidate).0.map(str::to_string))
        .collect::<std::collections::BTreeSet<_>>();
    let (provider, _) = split_issue_id(&canonical);
    match provider {
        Some(wanted) => {
            if let Some(known) = candidates.iter().find(|candidate| {
                split_issue_id(candidate)
                    .0
                    .is_some_and(|found| found.eq_ignore_ascii_case(wanted))
            }) {
                Ok(known.as_str().to_string())
            } else if providers.is_empty() {
                let known_key = candidates
                    .iter()
                    .find(|candidate| split_issue_id(candidate).0.is_none())
                    .map(|candidate| split_issue_id(candidate).1)
                    .unwrap_or(key);
                Ok(format!("{wanted}:{known_key}"))
            } else {
                Ok(canonical)
            }
        }
        None if providers.len() == 1 => {
            let provider = providers.iter().next().expect("one provider");
            let known = candidates
                .iter()
                .find(|candidate| split_issue_id(candidate).0 == Some(provider.as_str()))
                .expect("one provider candidate");
            Ok(known.as_str().to_string())
        }
        None if providers.is_empty() && candidates.len() == 1 => {
            Ok(candidates.into_iter().next().expect("one candidate"))
        }
        None => Ok(canonical),
    }
}

/// Compare issue aliases conservatively for duplicate, sibling, and lease checks.
pub fn same_issue(a: &str, b: &str) -> bool {
    let (provider_a, key_a) = split_issue_id(a.trim());
    let (provider_b, key_b) = split_issue_id(b.trim());
    let (key_a, account_a) = split_account_identity(key_a);
    let (key_b, account_b) = split_account_identity(key_b);
    key_a.eq_ignore_ascii_case(key_b)
        && match (account_a, account_b) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            // An id-only row is ambiguous across accounts; keep it a
            // conservative duplicate of every account-qualified alias.
            _ => true,
        }
        && match (provider_a, provider_b) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            _ => true,
        }
}

fn split_account_identity(key: &str) -> (&str, Option<&str>) {
    key.rsplit_once("|account=")
        .map_or((key, None), |(issue, account)| (issue, Some(account)))
}

#[cfg(test)]
mod tests {
    use super::{
        PipelineLeaseScope, admission_issue_id, canonical_issue_id, canonical_pipeline_lease_name,
        same_issue, split_issue_id,
    };
    use crate::identity::RepositoryId;

    #[test]
    fn canonical_issue_id_lowercases_the_provider_and_trims() {
        assert_eq!(
            canonical_issue_id("  LINEAR:THE-74 ").unwrap(),
            "linear:THE-74"
        );
        assert_eq!(canonical_issue_id("THE-74").unwrap(), "THE-74");
        assert_eq!(
            canonical_issue_id("plugin:acme:K-1").unwrap(),
            "plugin:acme:K-1"
        );
    }

    #[test]
    fn canonical_issue_id_refuses_empty_whitespace_and_control_text() {
        for raw in ["", "   ", "linear:", ":X-1", "linear:THE 74", "linear:X\n"] {
            let error = canonical_issue_id(raw).unwrap_err();
            assert!(error.to_string().contains(&format!("{raw:?}")));
        }
        for raw in ["bad.provider:X-1", "bad/provider:X-1"] {
            assert!(canonical_issue_id(raw).is_err());
        }
    }

    #[test]
    fn same_issue_matches_prefixed_and_unprefixed_aliases() {
        assert!(same_issue("linear:THE-74", "THE-74"));
        assert!(same_issue(" LINEAR:the-74 ", "THE-74"));
    }

    #[test]
    fn same_issue_keeps_distinct_providers_distinct() {
        assert!(!same_issue("jira:X-1", "linear:X-1"));
    }

    #[test]
    fn same_issue_distinguishes_named_accounts_but_keeps_legacy_ids_ambiguous() {
        assert!(same_issue("linear:THE-1|account=a", "LINEAR:the-1|account=A"));
        assert!(!same_issue("linear:THE-1|account=a", "linear:THE-1|account=b"));
        assert!(same_issue("linear:THE-1", "linear:THE-1|account=b"));
    }

    #[test]
    fn admission_resolves_only_a_unique_provider_alias() {
        let known = vec!["linear:THE-74".to_string()];
        assert_eq!(
            admission_issue_id("THE-74", &known).unwrap(),
            "linear:THE-74"
        );
        let legacy = vec!["THE-74".to_string()];
        assert_eq!(
            admission_issue_id("linear:the-74", &legacy).unwrap(),
            "linear:THE-74"
        );
        let ambiguous = vec!["linear:THE-74".to_string(), "jira:THE-74".to_string()];
        assert_eq!(admission_issue_id("THE-74", &ambiguous).unwrap(), "THE-74");
    }

    #[test]
    fn split_issue_id_matches_issue_key_for_every_existing_shape() {
        for (input, old_raw) in [
            ("linear:THE-76", "THE-76"),
            ("THE-76", "THE-76"),
            ("", ""),
            ("linear:", "linear:"),
            ("a:b:c", "b:c"),
            (":x", "x"),
        ] {
            assert_eq!(split_issue_id(input).1, old_raw, "{input:?}");
        }
    }

    #[test]
    fn pipeline_lease_name_canonicalizes_issue_aliases_and_binds_repository_authority() {
        let repo = RepositoryId::from_bytes([7; 32]);
        let alias =
            canonical_pipeline_lease_name(repo, PipelineLeaseScope::Issue(" LINEAR:the-74 "))
                .unwrap();
        let canonical =
            canonical_pipeline_lease_name(repo, PipelineLeaseScope::Issue("linear:THE-74"))
                .unwrap();
        assert_eq!(alias, canonical);

        let other_repo = canonical_pipeline_lease_name(
            RepositoryId::from_bytes([8; 32]),
            PipelineLeaseScope::Issue("linear:THE-74"),
        )
        .unwrap();
        assert_ne!(canonical, other_repo);
        assert_eq!(canonical.len(), 109);
    }

    #[test]
    fn pipeline_lease_name_refuses_invalid_alias_spellings() {
        let repo = RepositoryId::from_bytes([7; 32]);
        let too_long = "界".repeat(44);
        for issue in [
            "",
            "linear:",
            " linear:THE 74 ",
            "linear:X\n",
            too_long.as_str(),
        ] {
            assert!(canonical_pipeline_lease_name(repo, PipelineLeaseScope::Issue(issue)).is_err());
        }
    }

    #[test]
    fn pipeline_lease_name_separates_run_scopes_from_issue_scopes() {
        let repo = RepositoryId::from_bytes([7; 32]);
        let issue =
            canonical_pipeline_lease_name(repo, PipelineLeaseScope::Issue("run-7")).unwrap();
        let run = canonical_pipeline_lease_name(repo, PipelineLeaseScope::Run("run-7")).unwrap();
        assert_ne!(issue, run);
        assert!(canonical_pipeline_lease_name(repo, PipelineLeaseScope::Run("bad scope")).is_err());
    }
}
