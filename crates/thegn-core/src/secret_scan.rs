//! Enumerate every configured secret reference in a [`Config`] (THE-66).
//!
//! One place that knows *which* config fields name a secret and *what a bare
//! string means* for each (the per-field [`BareAs`] marker) — so the CLI
//! (`secret list` / `secret audit` / `secret migrate`), `config validate`'s
//! plaintext-secret warning, and `thegn doctor`'s per-ref presence rows all
//! read the same list instead of re-deriving it.
//!
//! It builds typed [`SecretRef`]s; it resolves nothing (that is the broker's
//! job, host-side). The one process environment field with credential syntax,
//! `MPD_HOST`, is inventoried alongside config-backed fields.

use crate::config::VpnConfig;
use crate::config::{CalendarProviderKind, Config};
use crate::secretref::{BareAs, SecretRef};

/// One configured secret field: where it is, its parsed ref, and a stable
/// consumer tag for the audit trail.
#[derive(Debug, Clone)]
pub struct SecretFieldRef {
    /// Dotted config path, e.g. `env.fly.provider.api_key_env`.
    pub path: String,
    /// The parsed reference (with this field's bare-string meaning applied).
    pub reference: SecretRef,
    /// The audit consumer tag (`provider:fly`, `issues:linear`, `ci:gitlab`).
    pub consumer: String,
}

/// Every configured secret field across the config, in a stable order.
///
/// Covers provider, issue, CI, calendar, VPN, snapshot, MCP upstream, inbox,
/// model proxy, and MPD fields. The field-specific bare-string meaning
/// is explicit at every insertion.
pub fn secret_refs(cfg: &Config) -> Vec<SecretFieldRef> {
    let mut out = Vec::new();

    // Provider API tokens — historic bare-as-env-name semantics.
    for (name, env) in &cfg.env {
        let p = &env.provider;
        if p.provider.trim().is_empty() || p.api_key_env.trim().is_empty() {
            continue;
        }
        out.push(SecretFieldRef {
            path: format!("env.{name}.provider.api_key_env"),
            reference: SecretRef::parse(&p.api_key_env, BareAs::EnvName),
            consumer: format!("provider:{}", p.provider.trim()),
        });
    }

    // Issue-tracker account tokens — historic bare-as-literal semantics (a
    // pasted key was silently accepted as plaintext). Typed now, and any scheme
    // (incl. `keyring:`) works uniformly.
    for acct in &cfg.issues.issue_accounts {
        if acct.token.trim().is_empty() {
            continue;
        }
        out.push(SecretFieldRef {
            path: format!("issues.issue_accounts[{}].token", acct.name),
            reference: SecretRef::parse(&acct.token, BareAs::Literal),
            consumer: format!("issues:{}", acct.provider.as_str()),
        });
    }

    // GitLab CI token — historic bare-as-literal semantics.
    let gl = cfg.ci.gitlab.token.trim();
    if !gl.is_empty() {
        out.push(SecretFieldRef {
            path: "ci.gitlab.token".to_string(),
            reference: SecretRef::parse(gl, BareAs::Literal),
            consumer: "ci:gitlab".to_string(),
        });
    }

    // Remote calendar tokens — bare strings are literal secrets, matching the
    // ICS-URL and CalDAV backends' broker resolution semantics.
    for acct in &cfg.calendar.accounts {
        if !matches!(
            acct.provider,
            CalendarProviderKind::IcsUrl | CalendarProviderKind::CalDav
        ) || acct.token.trim().is_empty()
        {
            continue;
        }
        out.push(SecretFieldRef {
            path: format!("calendar.accounts[{}].token", acct.name),
            reference: SecretRef::parse(&acct.token, BareAs::Literal),
            consumer: format!("calendar:{}", acct.name),
        });
    }

    scan_vpn(&mut out, "sandbox.vpn", &cfg.sandbox.vpn);
    for (name, env) in &cfg.env {
        if let Some(vpn) = &env.sandbox.vpn {
            scan_vpn(&mut out, &format!("env.{name}.sandbox.vpn"), vpn);
        }
    }
    for (name, profile) in &cfg.profiles {
        if let Some(vpn) = &profile.sandbox.vpn {
            scan_vpn(&mut out, &format!("profiles.{name}.sandbox.vpn"), vpn);
        }
    }

    if cfg.lifecycle.snapshot.backend == crate::config_env_tables::SnapshotBackend::S3 {
        for (field, value) in [
            ("access_key", &cfg.lifecycle.snapshot.access_key),
            ("secret_key", &cfg.lifecycle.snapshot.secret_key),
        ] {
            if !value.trim().is_empty() {
                out.push(SecretFieldRef {
                    path: format!("lifecycle.snapshot.{field}"),
                    reference: SecretRef::parse(value, BareAs::Literal),
                    consumer: format!("snapshot:s3:{}", field.replace('_', "-")),
                });
            }
        }
    }

    for (server, config) in &cfg.mcp_servers {
        for (name, value) in &config.env {
            if value.trim().is_empty() {
                continue;
            }
            out.push(SecretFieldRef {
                path: format!("mcp_servers.{server}.env.{name}"),
                reference: SecretRef::parse(value, BareAs::Literal),
                consumer: format!("mcp:{server}:{name}"),
            });
        }
    }

    for account in &cfg.inbox.accounts {
        for (field, value) in [("token", &account.token), ("password", &account.password)] {
            if value.trim().is_empty() {
                continue;
            }
            out.push(SecretFieldRef {
                path: format!("inbox.accounts[{}].{field}", account.name),
                reference: SecretRef::parse(value, BareAs::Literal),
                consumer: format!("inbox:{}", account.name),
            });
        }
    }

    if cfg.inbox.slack_socket.enabled && !cfg.inbox.slack_socket.app_token.trim().is_empty() {
        out.push(SecretFieldRef {
            path: "inbox.slack_socket.app_token".to_string(),
            reference: SecretRef::parse(&cfg.inbox.slack_socket.app_token, BareAs::Literal),
            consumer: "inbox:slack_socket".to_string(),
        });
    }

    for provider in &cfg.model_proxy.providers {
        if !provider.api_key.trim().is_empty() {
            out.push(SecretFieldRef {
                path: format!("model_proxy.providers[{}].api_key", provider.name),
                reference: SecretRef::parse(&provider.api_key, BareAs::Literal),
                consumer: format!("model_proxy:{}", provider.name),
            });
        }
        for (index, value) in provider.api_keys.iter().enumerate() {
            if value.trim().is_empty() {
                continue;
            }
            out.push(SecretFieldRef {
                path: format!("model_proxy.providers[{}].api_keys[{index}]", provider.name),
                reference: SecretRef::parse(value, BareAs::Literal),
                consumer: format!("model_proxy:{}", provider.name),
            });
        }
    }

    if let Some(password) = cfg
        .media
        .mpd
        .password
        .as_ref()
        .filter(|value| value.secret_ref().is_configured())
    {
        out.push(SecretFieldRef {
            path: "media.mpd.password".to_string(),
            reference: password.secret_ref().clone(),
            consumer: "media:mpd".to_string(),
        });
    }
    if let Ok(value) = std::env::var("MPD_HOST")
        && let Some(reference) = mpd_host_secret_ref(&value)
    {
        out.push(SecretFieldRef {
            path: "MPD_HOST.password".to_string(),
            reference,
            consumer: "media:mpd".to_string(),
        });
    }

    out
}

/// Extract the legacy `password@host` spelling into a redacted typed ref.
/// A leading `@host` is a host address, not an empty credential.
pub fn mpd_host_secret_ref(value: &str) -> Option<SecretRef> {
    let (password, _) = value.trim().split_once('@')?;
    (!password.is_empty())
        .then(|| SecretRef::Literal(crate::secretref::LiteralSecret::new(password.to_string())))
}

fn scan_vpn(out: &mut Vec<SecretFieldRef>, prefix: &str, vpn: &VpnConfig) {
    if !vpn.is_enabled() {
        return;
    }
    let mut push = |suffix: &str, value: &str, consumer: &str| {
        if !value.trim().is_empty() {
            out.push(SecretFieldRef {
                path: format!("{prefix}.{suffix}"),
                reference: SecretRef::parse(value, BareAs::Literal),
                consumer: format!("vpn:{consumer}"),
            });
        }
    };
    push(
        "tailscale.auth_key",
        &vpn.tailscale.auth_key,
        "tailscale auth_key",
    );
    push(
        "wireguard.config",
        &vpn.wireguard.config,
        "wireguard config",
    );
    push(
        "openvpn.auth_user_pass",
        &vpn.openvpn.auth_user_pass,
        "openvpn auth_user_pass",
    );
    push(
        "netbird.setup_key",
        &vpn.netbird.setup_key,
        "netbird setup_key",
    );
    for (name, value) in &vpn.custom.env {
        push(
            &format!("custom.env.{name}"),
            value,
            &format!("custom env {name}"),
        );
    }
}

/// The configured refs that are deprecated inline literals (plaintext in
/// config) — what `config validate` warns about and `secret migrate` moves.
pub fn literal_refs(cfg: &Config) -> Vec<SecretFieldRef> {
    secret_refs(cfg)
        .into_iter()
        .filter(|s| {
            s.reference.is_literal()
                && (s.path.starts_with("issues.issue_accounts[")
                    || s.path.starts_with("calendar.accounts[")
                    || s.path == "ci.gitlab.token"
                    || s.path == "media.mpd.password"
                    || s.path == "MPD_HOST.password")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, EnvConfig, ProfileConfig, VpnConfig, VpnProviderKind};
    use crate::config_issues::IssueAccount;

    #[test]
    fn scans_mpd_password_refs_and_legacy_literals() {
        let mut cfg = Config::default();
        cfg.media.mpd.password = Some("legacy-mpd-sentinel".into());
        let refs = secret_refs(&cfg);
        let mpd: Vec<_> = refs
            .iter()
            .filter(|row| row.path == "media.mpd.password")
            .collect();
        assert_eq!(mpd.len(), 1);
        assert_eq!(mpd[0].consumer, "media:mpd");
        assert!(mpd[0].reference.is_literal());
        assert!(
            literal_refs(&cfg)
                .iter()
                .any(|row| row.path == "media.mpd.password")
        );
        assert!(!format!("{:?}", mpd[0]).contains("legacy-mpd-sentinel"));

        for (input, backend) in [
            ("keyring:mpd", "keyring"),
            ("env:MPD_PASSWORD", "env"),
            ("file:/run/mpd", "file"),
        ] {
            cfg.media.mpd.password = Some(input.into());
            let row = secret_refs(&cfg)
                .into_iter()
                .find(|row| row.path == "media.mpd.password")
                .unwrap();
            assert_eq!(row.reference.backend_kind(), backend);
            assert!(
                !literal_refs(&cfg)
                    .iter()
                    .any(|literal| literal.path == "media.mpd.password")
            );
        }
    }

    #[test]
    fn mpd_host_embedded_password_is_redacted_and_leading_at_is_not_a_secret() {
        let reference = mpd_host_secret_ref("host-env-sentinel@music.example").unwrap();
        assert!(reference.is_literal());
        assert!(!format!("{reference:?}").contains("host-env-sentinel"));
        assert!(mpd_host_secret_ref("@music.example").is_none());
        assert!(mpd_host_secret_ref("music.example").is_none());
    }

    #[test]
    fn scans_enabled_slack_socket_and_model_proxy_secret_refs() {
        let mut cfg = Config::default();
        cfg.inbox.slack_socket.enabled = true;
        cfg.inbox.slack_socket.app_token = "keyring:slack-app".into();
        let provider = crate::config_model_proxy::ProviderEntry {
            name: "upstream".into(),
            api_key: "file:/run/model-token".into(),
            api_keys: vec!["keyring:model-backup".into(), "plain-value".into()],
            ..Default::default()
        };
        cfg.model_proxy.providers.push(provider);

        let refs = secret_refs(&cfg);
        let slack = refs
            .iter()
            .find(|row| row.path == "inbox.slack_socket.app_token")
            .unwrap();
        assert_eq!(slack.reference.backend_kind(), "keyring");
        assert_eq!(slack.consumer, "inbox:slack_socket");

        let model_file = refs
            .iter()
            .find(|row| row.path == "model_proxy.providers[upstream].api_key")
            .unwrap();
        assert_eq!(model_file.reference.backend_kind(), "file");
        let model_keyring = refs
            .iter()
            .find(|row| row.path == "model_proxy.providers[upstream].api_keys[0]")
            .unwrap();
        assert_eq!(model_keyring.reference.backend_kind(), "keyring");
        let model_literal = refs
            .iter()
            .find(|row| row.path == "model_proxy.providers[upstream].api_keys[1]")
            .unwrap();
        assert!(model_literal.reference.is_literal());
    }

    #[test]
    fn scans_provider_issue_and_ci_tokens_with_right_bare_semantics() {
        let toml = r#"
[env.fly]
[env.fly.provider]
provider = "fly"
api_key_env = "FLY_API_TOKEN"

[[issues.issue_accounts]]
name = "work-linear"
provider = "linear"
token = "lin_plaintext_secret"

[[issues.issue_accounts]]
name = "kr"
provider = "linear"
token = "keyring:work-linear"

[ci.gitlab]
token = "env:GITLAB_TOKEN"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        let refs = secret_refs(&cfg);
        // Provider bare string is an env-name ref.
        let fly = refs.iter().find(|r| r.path.contains("fly")).unwrap();
        assert_eq!(fly.reference.backend_kind(), "env");
        assert_eq!(fly.consumer, "provider:fly");
        // A pasted issue token is a literal (the thing we warn about).
        let lin = refs
            .iter()
            .find(|r| r.path.contains("work-linear"))
            .unwrap();
        assert!(lin.reference.is_literal());
        assert_eq!(lin.consumer, "issues:linear");
        // A keyring ref on an issue token is a keyring ref (the new capability).
        let kr = refs.iter().find(|r| r.path.contains("[kr]")).unwrap();
        assert_eq!(kr.reference.backend_kind(), "keyring");
        // CI token env ref.
        let ci = refs.iter().find(|r| r.path == "ci.gitlab.token").unwrap();
        assert_eq!(ci.reference.backend_kind(), "env");

        // Only the pasted literal is flagged for migration.
        let lits = literal_refs(&cfg);
        assert_eq!(lits.len(), 1);
        assert!(lits[0].path.contains("work-linear"));
    }

    #[test]
    fn scanned_secret_values_are_never_displayed() {
        let mut toml = String::new();
        for (index, credential) in crate::secret_test_corpus::CREDENTIALS.iter().enumerate() {
            toml.push_str(&format!(
                "\n[[issues.issue_accounts]]\nname = \"fake-{index}\"\n\
                 provider = \"linear\"\ntoken = {:?}\n",
                credential.value
            ));
        }
        let cfg: Config = toml::from_str(&toml).unwrap();
        let refs = secret_refs(&cfg);
        let issue_refs: Vec<_> = refs
            .iter()
            .filter(|reference| reference.path.starts_with("issues.issue_accounts["))
            .collect();
        assert_eq!(
            issue_refs.len(),
            crate::secret_test_corpus::CREDENTIALS.len()
        );
        for (index, credential) in crate::secret_test_corpus::CREDENTIALS.iter().enumerate() {
            let path = format!("issues.issue_accounts[fake-{index}].token");
            let reference = issue_refs.iter().find(|reference| reference.path == path);
            let Some(reference) = reference else {
                panic!("missing literal ref for {} at {path}", credential.name);
            };
            assert!(reference.reference.is_literal(), "{}", credential.name);
            assert_eq!(
                reference.reference.expose_literal(),
                Some(credential.value),
                "{}",
                credential.name
            );
        }
        let debug = format!("{refs:?}");
        for credential in crate::secret_test_corpus::CREDENTIALS {
            assert!(
                !debug.contains(credential.value),
                "secret scan debug leaked {}",
                credential.name
            );
        }
    }

    #[test]
    fn calendar_tokens_are_scanned_for_remote_accounts_only() {
        let cfg: Config = toml::from_str(
            r#"
[[calendar.accounts]]
name = "work"
provider = "ics_url"
token = "pasted-literal"

[[calendar.accounts]]
name = "dav"
provider = "caldav"
token = "keyring:cal-dav"

[[calendar.accounts]]
name = "cmd"
provider = "command"
token = "ignored"

[[calendar.accounts]]
name = "quiet"
provider = "ics_url"
token = "   "
"#,
        )
        .unwrap();

        let refs: Vec<_> = secret_refs(&cfg)
            .into_iter()
            .filter(|row| row.path.starts_with("calendar.accounts["))
            .collect();
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].path, "calendar.accounts[work].token");
        assert!(refs[0].reference.is_literal());
        assert_eq!(refs[0].consumer, "calendar:work");
        assert_eq!(refs[1].path, "calendar.accounts[dav].token");
        assert_eq!(refs[1].reference.backend_kind(), "keyring");
        assert_eq!(refs[1].consumer, "calendar:dav");
        assert!(
            !refs
                .iter()
                .any(|row| row.path.contains("[cmd]") || row.path.contains("[quiet]"))
        );
    }

    #[test]
    fn calendar_literal_token_is_a_migratable_literal() {
        let cfg: Config = toml::from_str(
            r#"
[[calendar.accounts]]
name = "work"
provider = "ics_url"
token = "pasted-literal"

[[calendar.accounts]]
name = "dav"
provider = "caldav"
token = "keyring:cal-dav"
"#,
        )
        .unwrap();

        let refs = literal_refs(&cfg);
        assert!(
            refs.iter()
                .any(|row| row.path == "calendar.accounts[work].token")
        );
        assert!(
            !refs
                .iter()
                .any(|row| row.path == "calendar.accounts[dav].token")
        );
    }

    #[test]
    fn default_config_has_no_plaintext_literal_refs() {
        // A fresh default config carries some refs (e.g. the CI token defaults
        // to `env:GITLAB_TOKEN`), but NONE is a plaintext literal — the thing
        // `config validate` warns about and `secret migrate` moves.
        let cfg = Config::default();
        assert!(
            literal_refs(&cfg).is_empty(),
            "default config must not paste a plaintext secret: {:?}",
            literal_refs(&cfg)
                .iter()
                .map(|r| &r.path)
                .collect::<Vec<_>>()
        );
        // Any default refs resolve through env, not inline literals.
        for r in secret_refs(&cfg) {
            assert_ne!(r.reference.backend_kind(), "literal", "{}", r.path);
        }
    }

    #[test]
    fn scans_vpn_snapshot_and_mcp_refs_with_consumer_tags() {
        let cfg: Config = toml::from_str(
            r#"
[sandbox.vpn]
provider = "tailscale"
[sandbox.vpn.tailscale]
auth_key = "keyring:tailnet-dev"

[lifecycle.snapshot]
backend = "s3"
bucket = "snapshots"
access_key = "env:AWS_ACCESS_KEY_ID"
secret_key = "file:/run/secrets/aws-secret"

[mcp_servers.linear]
command = ["linear-mcp"]
[mcp_servers.linear.env]
LINEAR_API_KEY = "keyring:linear-mcp"
"#,
        )
        .unwrap();
        let refs = secret_refs(&cfg);
        for (path, consumer) in [
            ("sandbox.vpn.tailscale.auth_key", "vpn:tailscale auth_key"),
            ("lifecycle.snapshot.access_key", "snapshot:s3:access-key"),
            ("lifecycle.snapshot.secret_key", "snapshot:s3:secret-key"),
            (
                "mcp_servers.linear.env.LINEAR_API_KEY",
                "mcp:linear:LINEAR_API_KEY",
            ),
        ] {
            assert_eq!(
                refs.iter()
                    .find(|field| field.path == path)
                    .map(|field| field.consumer.as_str()),
                Some(consumer),
                "missing {path}"
            );
        }
    }

    #[test]
    fn scans_env_and_profile_vpn_overlays_including_custom_secrets() {
        let mut cfg = Config::default();

        let mut env_vpn = VpnConfig {
            provider: crate::config::VpnProviderKind::Wireguard,
            ..VpnConfig::default()
        };
        env_vpn.wireguard.config = "file:/run/secrets/wg.conf".into();
        env_vpn
            .custom
            .env
            .insert("CORP_TOKEN".into(), "keyring:corp-vpn".into());
        let mut env = crate::config::EnvConfig::default();
        env.sandbox.vpn = Some(env_vpn);
        cfg.env.insert("remote".into(), env);

        let mut profile_vpn = VpnConfig {
            provider: crate::config::VpnProviderKind::Openvpn,
            ..VpnConfig::default()
        };
        profile_vpn.openvpn.auth_user_pass = "env:OPENVPN_AUTH".into();
        profile_vpn.netbird.setup_key = "keyring:netbird-dev".into();
        let mut profile = crate::config::ProfileConfig::default();
        profile.sandbox.vpn = Some(profile_vpn);
        cfg.profiles.insert("work".into(), profile);

        // A disabled overlay may retain template values, but none are active
        // secret consumers until the provider is selected.
        let mut disabled = crate::config::ProfileConfig::default();
        let mut disabled_vpn = VpnConfig::default();
        disabled_vpn.openvpn.auth_user_pass = "must-not-appear".into();
        disabled.sandbox.vpn = Some(disabled_vpn);
        cfg.profiles.insert("disabled".into(), disabled);

        let refs = secret_refs(&cfg);
        for path in [
            "env.remote.sandbox.vpn.wireguard.config",
            "env.remote.sandbox.vpn.custom.env.CORP_TOKEN",
            "profiles.work.sandbox.vpn.openvpn.auth_user_pass",
            "profiles.work.sandbox.vpn.netbird.setup_key",
        ] {
            assert!(
                refs.iter().any(|field| field.path == path),
                "missing {path}"
            );
        }
        assert!(
            refs.iter()
                .all(|field| !field.path.starts_with("profiles.disabled."))
        );
    }

    #[test]
    fn auto_migration_boundary_is_only_legacy_issue_and_gitlab_tokens() {
        let cfg: Config = toml::from_str(
            r#"
[[issues.issue_accounts]]
name = "work"
provider = "linear"
token = "literal-issue-token"

[ci.gitlab]
token = "literal-ci-token"

[sandbox.vpn]
provider = "tailscale"
[sandbox.vpn.tailscale]
auth_key = "literal-vpn-token"

[lifecycle.snapshot]
backend = "s3"
bucket = "snapshots"
access_key = "literal-snapshot-key"

[mcp_servers.linear]
command = ["linear-mcp"]
[mcp_servers.linear.env]
LINEAR_API_KEY = "literal-mcp-token"
"#,
        )
        .unwrap();
        assert_eq!(
            literal_refs(&cfg)
                .into_iter()
                .map(|field| field.path)
                .collect::<Vec<_>>(),
            vec![
                "issues.issue_accounts[work].token".to_string(),
                "ci.gitlab.token".to_string(),
            ]
        );
    }

    #[test]
    fn scans_every_enabled_vpn_overlay_and_skips_empty_secret_fields() {
        fn vpn(provider: VpnProviderKind, prefix: &str) -> VpnConfig {
            let mut vpn = VpnConfig {
                provider,
                ..VpnConfig::default()
            };
            vpn.tailscale.auth_key = format!("keyring:{prefix}-tailscale");
            vpn.wireguard.config = format!("file:/{prefix}/wg.conf");
            vpn.openvpn.auth_user_pass = format!("env:{prefix}_OPENVPN");
            vpn.netbird.setup_key = format!("keyring:{prefix}-netbird");
            vpn.custom
                .env
                .insert("TOKEN".into(), format!("keyring:{prefix}-custom"));
            vpn.custom.env.insert("EMPTY".into(), "   ".into());
            vpn
        }

        let mut cfg = Config::default();
        cfg.sandbox.vpn = vpn(VpnProviderKind::Tailscale, "global");

        let mut env = EnvConfig::default();
        env.sandbox.vpn = Some(vpn(VpnProviderKind::Wireguard, "env"));
        cfg.env.insert("remote".into(), env);

        let mut profile = ProfileConfig::default();
        profile.sandbox.vpn = Some(vpn(VpnProviderKind::Custom, "profile"));
        cfg.profiles.insert("work".into(), profile);

        // Exercise the explicit empty-value skips for account and MCP fields.
        cfg.issues.issue_accounts.push(IssueAccount {
            name: "empty".into(),
            token: "   ".into(),
            ..IssueAccount::default()
        });
        cfg.mcp_servers
            .entry("empty".into())
            .or_default()
            .env
            .insert("EMPTY".into(), " ".into());

        let refs = secret_refs(&cfg);
        let paths = refs
            .iter()
            .map(|field| field.path.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        for prefix in [
            "sandbox.vpn",
            "env.remote.sandbox.vpn",
            "profiles.work.sandbox.vpn",
        ] {
            for suffix in [
                "tailscale.auth_key",
                "wireguard.config",
                "openvpn.auth_user_pass",
                "netbird.setup_key",
                "custom.env.TOKEN",
            ] {
                assert!(paths.contains(format!("{prefix}.{suffix}").as_str()));
            }
            assert!(!paths.contains(format!("{prefix}.custom.env.EMPTY").as_str()));
        }
        assert!(!paths.contains("issues.issue_accounts[empty].token"));
        assert!(!paths.contains("mcp_servers.empty.env.EMPTY"));
    }

    #[test]
    fn disabled_vpn_and_non_s3_snapshot_secrets_are_not_consumers() {
        let mut cfg = Config::default();
        cfg.sandbox.vpn.tailscale.auth_key = "literal-disabled-vpn-key".into();
        cfg.lifecycle.snapshot.access_key = "literal-local-snapshot-key".into();
        cfg.lifecycle.snapshot.secret_key = "literal-local-snapshot-secret".into();

        let paths = secret_refs(&cfg)
            .into_iter()
            .map(|field| field.path)
            .collect::<Vec<_>>();
        assert!(!paths.iter().any(|path| path.starts_with("sandbox.vpn.")));
        assert!(
            !paths
                .iter()
                .any(|path| path.starts_with("lifecycle.snapshot."))
        );
    }
}
