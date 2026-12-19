//! Host-neutral posture checks for a headless `thegn serve` deployment.

use thegn_core::config::{Config, EnvProviderKind, ModelCredentials};
use thegn_core::secretref::SecretRef;
use thegn_core::store::{ControlStore, PairingRow};

fn keyring_only_refs(cfg: &Config) -> Vec<String> {
    thegn_core::secret_scan::secret_refs(cfg)
        .into_iter()
        .filter(|field| {
            field.reference.is_configured() && matches!(&field.reference, SecretRef::Keyring { .. })
        })
        .map(|field| field.path)
        .collect()
}

fn non_private_file_refs(cfg: &Config) -> Vec<serde_json::Value> {
    thegn_core::secret_scan::secret_refs(cfg)
        .into_iter()
        .filter_map(|field| {
            let SecretRef::File { path } = field.reference else {
                return None;
            };
            let candidates = file_ref_candidates(&path);
            candidates
                .iter()
                .find_map(|candidate| match thegn_core::fsperm::mode_bits(candidate) {
                    Ok(Some(mode)) if mode != 0o600 => Some(serde_json::json!({
                        "field": field.path.clone(),
                        "mode": format!("{:04o}", mode),
                    })),
                    Ok(Some(_)) | Ok(None) => Some(serde_json::Value::Null),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(_) => Some(serde_json::Value::Null),
                })
                .filter(|value| !value.is_null())
        })
        .collect()
}

fn file_ref_candidates(path: &str) -> Vec<std::path::PathBuf> {
    if !path.starts_with('~') {
        return vec![std::path::PathBuf::from(path)];
    }
    let env_home = thegn_core::util::home();
    let mut candidates = Vec::new();
    if let Some(account_home) = crate::platform::account_home() {
        candidates.push(std::path::PathBuf::from(thegn_core::util::expand_tilde_in(
            path,
            &account_home,
        )));
    }
    let env_candidate =
        std::path::PathBuf::from(thegn_core::util::expand_tilde_in(path, &env_home));
    if !candidates.contains(&env_candidate) {
        candidates.push(env_candidate);
    }
    candidates
}

fn unset_sprites_model_credentials(cfg: &Config) -> Vec<String> {
    cfg.env
        .iter()
        .filter(|(_, env)| {
            EnvProviderKind::of(env.provider.provider.trim()) == EnvProviderKind::Sprites
                && !env.provider.model_credentials_is_explicit()
                && env.provider.model_credentials == ModelCredentials::None
        })
        .map(|(name, _)| name.clone())
        .collect()
}

fn live_admin_pairings(rows: &[PairingRow], now_ms: i64) -> Vec<String> {
    rows.iter()
        .filter(|row| {
            row.kind == "token"
                && row.approved_at.is_some()
                && row.revoked_at.is_none()
                && row
                    .expires_at
                    .map_or(true, |expires_at| expires_at > now_ms)
                && row.scope.split(',').any(|scope| scope.trim() == "admin")
        })
        .map(|row| row.label.clone())
        .collect()
}

fn non_loopback_bind(cfg: &Config) -> Option<String> {
    cfg.serve
        .bind
        .parse::<std::net::SocketAddr>()
        .ok()
        .filter(|address| !address.ip().is_loopback())
        .map(|address| address.to_string())
}

fn pairing_labels() -> Option<Vec<String>> {
    let db = super::doctor::doctor_db().ready()?;
    db.pairings()
        .ok()
        .map(|rows| live_admin_pairings(&rows, crate::daemon::now_ms()))
}

pub(crate) fn json(cfg: &Config) -> serde_json::Value {
    let keyring = keyring_only_refs(cfg);
    let loose_files = non_private_file_refs(cfg);
    let sprites = unset_sprites_model_credentials(cfg);
    let admin_pairings = pairing_labels();
    let bind = non_loopback_bind(cfg);
    let mut findings = Vec::new();
    if !keyring.is_empty() {
        findings.push("keyring_only_secret_refs");
    }
    if !loose_files.is_empty() {
        findings.push("secret_files_not_0600");
    }
    if !sprites.is_empty() {
        findings.push("sprites_model_credentials_unset");
    }
    if admin_pairings.as_ref().is_some_and(|rows| !rows.is_empty()) {
        findings.push("admin_remote_pairings");
    }
    if bind.is_some() {
        findings.push("non_loopback_tcp_bind");
    }
    let status = if !findings.is_empty() {
        "findings"
    } else if admin_pairings.is_none() {
        "incomplete"
    } else {
        "clean"
    };
    serde_json::json!({
        "status": status,
        "findings": findings,
        "keyring_only_secret_refs": keyring,
        "secret_files_not_0600": loose_files,
        "sprites_model_credentials_unset": sprites,
        "admin_remote_pairings": admin_pairings,
        "non_loopback_tcp_bind": bind,
    })
}

pub(crate) fn report(cfg: &Config) {
    let report = json(cfg);
    outln!(
        "Headless server posture ({})",
        report["status"].as_str().unwrap_or("unknown")
    );
    for (key, label) in [
        ("keyring_only_secret_refs", "keyring-only SecretRefs"),
        ("secret_files_not_0600", "secret files not 0600"),
        (
            "sprites_model_credentials_unset",
            "Sprites model_credentials unset",
        ),
        ("admin_remote_pairings", "live admin-scoped remote pairings"),
        ("non_loopback_tcp_bind", "non-loopback TCP bind"),
    ] {
        let value = &report[key];
        let found = if key == "non_loopback_tcp_bind" {
            !value.is_null()
        } else {
            value.as_array().is_some_and(|rows| !rows.is_empty())
        };
        outln!("  {:<39} {}", label, if found { "review" } else { "clear" });
    }
    if report["admin_remote_pairings"].is_null() {
        outln!("  pairing status                          unavailable (state database unreadable)");
    }
}

use thegn_core::outln;

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::config::{EnvConfig, EnvProviderConfig, PlacementMode};

    fn pairing(
        scope: &str,
        kind: &str,
        approved: bool,
        revoked: bool,
        expiry: Option<i64>,
    ) -> PairingRow {
        PairingRow {
            pairing_id: "pair-1".into(),
            kind: kind.into(),
            token_hash: "hash".into(),
            scope: scope.into(),
            label: "build-host-1".into(),
            parent_id: None,
            created_at: 0,
            expires_at: expiry,
            redeemed_at: None,
            approved_at: approved.then_some(1),
            revoked_at: revoked.then_some(1),
            device_kind: None,
            device_policy: None,
            bound_peer: None,
        }
    }

    #[test]
    fn flags_keyring_secret_refs_for_headless_hosts() {
        let mut cfg = Config::default();
        cfg.issues
            .issue_accounts
            .push(thegn_core::config::IssueAccount {
                name: "linear".into(),
                token: "keyring:work-token".into(),
                ..Default::default()
            });
        assert_eq!(keyring_only_refs(&cfg).len(), 1);
    }

    #[test]
    fn flags_secret_files_whose_mode_is_not_exactly_0600() {
        let temp = tempfile::tempdir().unwrap();
        let secret = temp.path().join("token");
        std::fs::write(&secret, "secret").unwrap();
        if thegn_core::fsperm::set_mode_for_test(&secret, 0o640).is_err() {
            return;
        }
        let mut cfg = Config::default();
        cfg.issues
            .issue_accounts
            .push(thegn_core::config::IssueAccount {
                name: "linear".into(),
                token: format!("file:{}", secret.display()),
                ..Default::default()
            });
        assert_eq!(non_private_file_refs(&cfg).len(), 1);
    }

    #[test]
    fn flags_unset_model_credentials_for_sprites_envs() {
        let mut cfg = Config::default();
        let mut env = EnvConfig::default();
        env.placement = PlacementMode::Provider;
        env.provider = EnvProviderConfig {
            provider: "sprites".into(),
            ..Default::default()
        };
        cfg.env.insert("remote".into(), env);
        assert_eq!(
            unset_sprites_model_credentials(&cfg),
            vec!["remote".to_string()]
        );
    }

    #[test]
    fn flags_only_live_approved_admin_pairings() {
        let rows = [
            pairing("read,admin", "token", true, false, Some(200)),
            pairing("read", "token", true, false, Some(200)),
            pairing("admin", "token", false, false, Some(200)),
            pairing("admin", "token", true, true, Some(200)),
            pairing("admin", "code", true, false, Some(200)),
            pairing("admin", "token", true, false, Some(99)),
        ];
        assert_eq!(
            live_admin_pairings(&rows, 100),
            vec!["build-host-1".to_string()]
        );
    }

    #[test]
    fn flags_a_non_loopback_serve_tcp_bind() {
        let mut cfg = Config::default();
        cfg.serve.bind = "0.0.0.0:5380".into();
        assert_eq!(non_loopback_bind(&cfg).as_deref(), Some("0.0.0.0:5380"));
    }
}
