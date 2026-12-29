//! Host-neutral posture checks for a headless `thegn serve` deployment.

use thegn_core::config::{Config, EnvProviderKind, ModelCredentials};
use thegn_core::control::{Scope, ScopeSet};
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

fn file_ref_details(
    field: &str,
    candidates: &[std::path::PathBuf],
) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    file_ref_details_with(field, candidates, thegn_core::fsperm::full_mode_bits)
}

fn file_ref_details_with(
    field: &str,
    candidates: &[std::path::PathBuf],
    inspect: impl Fn(&std::path::Path) -> std::io::Result<Option<u32>>,
) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    let mut findings = Vec::new();
    let mut unknown = Vec::new();
    for candidate in candidates {
        match inspect(candidate) {
            Ok(Some(mode)) if mode != 0o600 => findings.push(serde_json::json!({
                "field": field,
                "path": candidate,
                "mode": format!("{:04o}", mode),
            })),
            Ok(Some(_)) => {}
            Ok(None) => unknown.push(serde_json::json!({
                "field": field,
                "path": candidate,
                "reason": "permission mode unavailable",
            })),
            Err(error) => unknown.push(serde_json::json!({
                "field": field,
                "path": candidate,
                "reason": if error.kind() == std::io::ErrorKind::NotFound {
                    "file missing"
                } else {
                    "metadata unavailable"
                },
            })),
        }
    }
    (findings, unknown)
}

fn file_ref_candidates(path: &str) -> Vec<std::path::PathBuf> {
    crate::secret::file_ref_candidates(
        path,
        crate::platform::account_home().as_deref(),
        &thegn_core::util::home(),
    )
    .into_iter()
    .map(std::path::PathBuf::from)
    .collect()
}

fn file_posture(cfg: &Config) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    let mut findings = Vec::new();
    let mut unknown = Vec::new();
    for field in thegn_core::secret_scan::secret_refs(cfg) {
        if let SecretRef::File { path } = field.reference {
            let (mut found, mut uninspected) =
                file_ref_details(&field.path, &file_ref_candidates(&path));
            findings.append(&mut found);
            unknown.append(&mut uninspected);
        }
    }
    (findings, unknown)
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
                && row.expires_at.is_none_or(|expires_at| expires_at > now_ms)
                && ScopeSet::parse(&row.scope).contains(Scope::Admin)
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

fn pairing_rows_from_db(
    db: crate::cmd::doctor::DoctorDb,
) -> (Option<Vec<PairingRow>>, &'static str) {
    match db {
        crate::cmd::doctor::DoctorDb::Ready(db) => match db.pairings() {
            Ok(rows) => (Some(rows), "available"),
            Err(_) => (None, "unavailable"),
        },
        crate::cmd::doctor::DoctorDb::Absent => (Some(Vec::new()), "absent"),
        crate::cmd::doctor::DoctorDb::OtherSchema { .. }
        | crate::cmd::doctor::DoctorDb::Unavailable(_) => (None, "unavailable"),
    }
}

fn pairing_rows() -> (Option<Vec<PairingRow>>, &'static str) {
    pairing_rows_from_db(super::doctor::doctor_db())
}

fn json_with_pairings(
    cfg: &Config,
    pairings: Option<Vec<PairingRow>>,
    pairing_state: &str,
) -> serde_json::Value {
    let keyring = keyring_only_refs(cfg);
    let (loose_files, unknown_files) = file_posture(cfg);
    let sprites = unset_sprites_model_credentials(cfg);
    let admin_pairings =
        pairings.map(|rows| live_admin_pairings(&rows, thegn_core::util::now_ms()));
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
    } else if admin_pairings.is_none() || !unknown_files.is_empty() {
        "incomplete"
    } else {
        "clean"
    };
    serde_json::json!({
        "status": status,
        "findings": findings,
        "keyring_only_secret_refs": keyring,
        "secret_files_not_0600": loose_files,
        "secret_files_unknown": unknown_files,
        "sprites_model_credentials_unset": sprites,
        "admin_remote_pairings": admin_pairings,
        "pairing_state": pairing_state,
        "non_loopback_tcp_bind": bind,
    })
}

pub(crate) fn json(cfg: &Config) -> serde_json::Value {
    let (pairings, state) = pairing_rows();
    json_with_pairings(cfg, pairings, state)
}

pub(crate) fn report(cfg: &Config) {
    outln!("{}", text(cfg));
}

fn escaped(value: &str) -> String {
    value.chars().flat_map(char::escape_default).collect()
}

fn text(cfg: &Config) -> String {
    let report = json(cfg);
    text_from_report(&report)
}

fn text_from_report(report: &serde_json::Value) -> String {
    let mut lines = vec![format!(
        "Headless server posture ({})",
        report["status"].as_str().unwrap_or("unknown")
    )];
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
        let state = if key == "admin_remote_pairings" && value.is_null() {
            "unknown"
        } else if found {
            "review"
        } else {
            "clear"
        };
        lines.push(format!("  {:<39} {state}", label));
        if let Some(rows) = value.as_array() {
            for row in rows {
                let field = row
                    .as_str()
                    .or_else(|| row["field"].as_str())
                    .unwrap_or("unknown field");
                if let Some(mode) = row["mode"].as_str() {
                    let path = row["path"].as_str().unwrap_or("unknown path");
                    lines.push(format!(
                        "    {} mode {mode} ({})",
                        escaped(field),
                        escaped(path)
                    ));
                } else if key == "admin_remote_pairings" {
                    let label = row.as_str().unwrap_or("unknown pairing");
                    lines.push(format!("    pairing {} scope admin", escaped(label)));
                } else if key == "keyring_only_secret_refs" {
                    lines.push(format!("    field {}", escaped(field)));
                } else {
                    lines.push(format!("    environment {}", escaped(field)));
                }
            }
        } else if key == "non_loopback_tcp_bind" && found {
            lines.push(format!(
                "    address {}",
                escaped(value.as_str().unwrap_or("unknown"))
            ));
        }
    }
    if let Some(rows) = report["secret_files_unknown"].as_array() {
        for row in rows {
            lines.push(format!(
                "  unknown secret file {} ({}, {})",
                escaped(row["field"].as_str().unwrap_or("unknown field")),
                escaped(row["path"].as_str().unwrap_or("unknown path")),
                row["reason"].as_str().unwrap_or("unknown reason"),
            ));
        }
    }
    if report["pairing_state"] == "absent" {
        lines.push("  pairing data                            no state database yet".to_string());
    } else if report["pairing_state"] == "unavailable" {
        lines.push(
            "  pairing data                            unknown (state database unavailable)"
                .to_string(),
        );
    }
    lines.join("\n")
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
            allow_topics: Vec::new(),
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
        cfg.inbox.slack_socket.enabled = true;
        cfg.inbox.slack_socket.app_token = "keyring:slack-app".into();
        assert!(keyring_only_refs(&cfg).contains(&"inbox.slack_socket.app_token".to_string()));
        assert_eq!(keyring_only_refs(&cfg).len(), 2);
    }

    #[test]
    fn flags_secret_files_whose_mode_is_not_exactly_0600() {
        let temp = tempfile::tempdir().unwrap();
        let secret = temp.path().join("token");
        std::fs::write(&secret, "secret").unwrap();
        match thegn_core::fsperm::set_mode_for_test(&secret, 0o640) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
            Err(error) => panic!("could not set fixture mode: {error}"),
        }
        let mut cfg = Config::default();
        cfg.model_proxy
            .providers
            .push(thegn_core::config_model_proxy::ProviderEntry {
                name: "upstream".into(),
                api_key: format!("file:{}", secret.display()),
                ..Default::default()
            });
        let (findings, unknown) = file_posture(&cfg);
        assert_eq!(findings.len(), 1);
        assert!(unknown.is_empty());
    }

    #[test]
    fn missing_and_unavailable_secret_file_metadata_are_unknown() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing-secret");
        let (_, missing_unknown) = file_ref_details("issues.token", &[missing]);
        assert_eq!(missing_unknown[0]["reason"], "file missing");

        let mut cfg = Config::default();
        cfg.issues
            .issue_accounts
            .push(thegn_core::config::IssueAccount {
                name: "linear".into(),
                token: format!(
                    "file:{}",
                    temp.path().join("missing-config-secret").display()
                ),
                ..Default::default()
            });
        let report = json_with_pairings(&cfg, Some(Vec::new()), "available");
        assert_eq!(report["status"], "incomplete");
        assert_eq!(report["secret_files_unknown"][0]["reason"], "file missing");

        let path = std::path::PathBuf::from("/opaque/secret");
        let (_, unavailable) = file_ref_details_with("issues.token", &[path], |_| {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        });
        assert_eq!(unavailable[0]["reason"], "metadata unavailable");
    }

    #[test]
    fn exact_owner_only_mode_is_clean_and_special_bits_are_reported() {
        let temp = tempfile::tempdir().unwrap();
        let secret = temp.path().join("token");
        std::fs::write(&secret, "").unwrap();
        match thegn_core::fsperm::set_mode_for_test(&secret, 0o600) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
            Err(error) => panic!("could not set fixture mode: {error}"),
        }
        assert!(
            file_ref_details("issues.token", std::slice::from_ref(&secret))
                .0
                .is_empty()
        );

        match thegn_core::fsperm::set_mode_for_test(&secret, 0o4600) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
            Err(error) => panic!("could not set fixture mode: {error}"),
        }
        let (findings, _) = file_ref_details("issues.token", &[secret]);
        assert_eq!(findings[0]["mode"], "4600");
    }

    #[test]
    fn inspects_fallback_candidate_even_when_first_candidate_is_empty_and_private() {
        let temp = tempfile::tempdir().unwrap();
        let account_home = temp.path().join("account");
        let env_home = temp.path().join("environment");
        std::fs::create_dir_all(&account_home).unwrap();
        std::fs::create_dir_all(&env_home).unwrap();
        let first = account_home.join("token");
        let fallback = env_home.join("token");
        std::fs::write(&first, "").unwrap();
        std::fs::write(&fallback, "fallback").unwrap();
        for (path, mode) in [(&first, 0o600), (&fallback, 0o640)] {
            match thegn_core::fsperm::set_mode_for_test(path, mode) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
                Err(error) => panic!("could not set fixture mode: {error}"),
            }
        }
        let candidates =
            crate::secret::file_ref_candidates("~/token", Some(&account_home), &env_home)
                .into_iter()
                .map(std::path::PathBuf::from)
                .collect::<Vec<_>>();
        let (findings, _) = file_ref_details("issues.token", &candidates);
        assert_eq!(findings.len(), 1);
        let fallback_path = fallback.to_string_lossy().into_owned();
        assert_eq!(findings[0]["path"].as_str(), Some(fallback_path.as_str()));
    }

    #[test]
    fn flags_unset_model_credentials_for_sprites_envs() {
        let mut cfg = Config::default();
        let env = EnvConfig {
            placement: PlacementMode::Provider,
            provider: EnvProviderConfig {
                provider: "sprites".into(),
                ..Default::default()
            },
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

    #[test]
    fn clean_reference_posture_includes_explicit_none_model_credentials() {
        let temp = tempfile::tempdir().unwrap();
        let secret = temp.path().join("issue-token");
        std::fs::write(&secret, "owner-only").unwrap();
        match thegn_core::fsperm::set_mode_for_test(&secret, 0o600) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
            Err(error) => panic!("could not set fixture mode: {error}"),
        }

        let mut cfg = Config::default();
        cfg.issues
            .issue_accounts
            .push(thegn_core::config::IssueAccount {
                name: "linear".into(),
                token: format!("file:{}", secret.display()),
                ..Default::default()
            });
        let mut provider = EnvProviderConfig {
            provider: "sprites".into(),
            api_key_env: "env:SPRITES_TOKEN".into(),
            ..Default::default()
        };
        provider.mark_model_credentials_explicit();
        cfg.env.insert(
            "remote".into(),
            EnvConfig {
                placement: PlacementMode::Provider,
                provider,
                ..Default::default()
            },
        );
        cfg.serve.bind = "127.0.0.1:5380".into();
        let report = json_with_pairings(
            &cfg,
            Some(vec![pairing("read", "token", true, false, Some(i64::MAX))]),
            "available",
        );
        assert_eq!(report["status"], "clean");
        assert_eq!(report["findings"], serde_json::json!([]));
        assert_eq!(report["secret_files_unknown"], serde_json::json!([]));
        assert_eq!(report["admin_remote_pairings"], serde_json::json!([]));
        assert_eq!(report["secret_files_not_0600"], serde_json::json!([]));
        assert_eq!(report["non_loopback_tcp_bind"], serde_json::Value::Null);
    }

    #[test]
    fn text_and_json_show_actionable_posture_details_and_unknown_pairings() {
        let report = serde_json::json!({
            "status": "incomplete",
            "keyring_only_secret_refs": ["inbox.slack_socket.app_token"],
            "secret_files_not_0600": [{
                "field": "model_proxy.providers[api].api_key",
                "path": "/secrets/token",
                "mode": "0640"
            }],
            "secret_files_unknown": [],
            "sprites_model_credentials_unset": ["remote"],
            "admin_remote_pairings": null,
            "pairing_state": "unavailable",
            "non_loopback_tcp_bind": "0.0.0.0:5380"
        });
        let text = text_from_report(&report);
        assert!(text.contains("inbox.slack_socket.app_token"));
        assert!(text.contains("mode 0640 (/secrets/token)"));
        assert!(text.contains("environment remote"));
        assert!(text.contains("unknown (state database unavailable)"));
        assert!(text.contains("address 0.0.0.0:5380"));
        assert_eq!(report["status"], "incomplete");
        assert!(report["admin_remote_pairings"].is_null());

        let unsafe_label = serde_json::json!({
            "status": "findings",
            "keyring_only_secret_refs": [],
            "secret_files_not_0600": [],
            "secret_files_unknown": [],
            "sprites_model_credentials_unset": [],
            "admin_remote_pairings": ["build\n\u{1b}[31m"],
            "pairing_state": "available",
            "non_loopback_tcp_bind": null
        });
        assert!(text_from_report(&unsafe_label).contains("build\\n\\u{1b}[31m"));
    }

    #[test]
    fn absent_pairing_database_is_empty_but_unavailable_database_is_unknown() {
        let (absent, absent_state) = pairing_rows_from_db(crate::cmd::doctor::DoctorDb::Absent);
        assert!(absent.is_some_and(|rows| rows.is_empty()));
        assert_eq!(absent_state, "absent");

        let (unavailable, unavailable_state) = pairing_rows_from_db(
            crate::cmd::doctor::DoctorDb::Unavailable("read failed".into()),
        );
        assert!(unavailable.is_none());
        assert_eq!(unavailable_state, "unavailable");
    }
}
