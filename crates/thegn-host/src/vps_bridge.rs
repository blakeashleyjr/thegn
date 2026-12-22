//! `thegn vps-ssh [--provider-env <env>] <name> [--] [cmd…]` — the self-bridge
//! that gives VPS envs and Fly machines their CLI exec prefix. Provider
//! endpoint, custody, and host-key pin selection follow the configured account.

use anyhow::{Context, Result, anyhow};
use thegn_core::config::{Config, EnvProviderConfig, EnvProviderKind};
use thegn_svc::vps::{registry, ssh_shim};

/// The ssh login user on a fly machine (the fly provider's image runs as root).
const FLY_USER: &str = "root";

#[derive(Debug, Clone)]
struct Candidate {
    env_name: String,
    config: EnvProviderConfig,
    provider: String,
    account: String,
    identity: registry::ScopedKey,
}

/// Resolve one config entry to the complete provider/account/controller key.
fn candidate(env_name: &str, config: &EnvProviderConfig, name: &str) -> Result<Option<Candidate>> {
    let kind = EnvProviderKind::of(&config.provider);
    let provider = if let Some(vps) = thegn_svc::vps::VpsKind::from_kind(kind) {
        vps.as_str()
    } else if kind == EnvProviderKind::Fly {
        "fly"
    } else {
        return Ok(None);
    };
    let api_base = if let Some(vps) = thegn_svc::vps::VpsKind::from_kind(kind) {
        if config.api_base.trim().is_empty() {
            vps.api_base_default()
        } else {
            config.api_base.trim()
        }
    } else if config.api_base.trim().is_empty() {
        thegn_svc::fly::machines::DEFAULT_API_BASE
    } else {
        config.api_base.trim()
    };
    let authority = thegn_svc::provider::authority_key(api_base)
        .context("vps-ssh: configured provider authority is invalid")?;
    let credential_ref = crate::provider_factory::token_ref(config)
        .ok_or_else(|| anyhow!("vps-ssh: provider credential identity is unavailable"))?;
    let account = registry::account_fingerprint(provider, &authority, &credential_ref);
    let controller = thegn_svc::vps::controller::controller_id()
        .context("vps-ssh: controller identity is unavailable")?;
    let resource = if provider == "fly" {
        thegn_svc::fly::app_name(name)
    } else {
        name.to_owned()
    };
    let identity = registry::ScopedKey::new(provider, &authority, &account, &controller, &resource)
        .context("vps-ssh: configured provider identity is invalid")?;
    Ok(Some(Candidate {
        env_name: env_name.to_owned(),
        config: config.clone(),
        provider: provider.to_owned(),
        account,
        identity,
    }))
}

/// Resolve the selected provider candidate. Legacy CLI invocations remain
/// valid only when exactly one configured VPS/Fly identity can own the name.
fn select_candidate(cfg: &Config, name: &str, provider_env: Option<&str>) -> Result<Candidate> {
    let candidates = if let Some(env_name) = provider_env {
        let env = cfg.env.get(env_name).ok_or_else(|| {
            anyhow!("vps-ssh: configured provider environment {env_name:?} does not exist")
        })?;
        candidate(env_name, &env.provider, name)?
            .into_iter()
            .collect()
    } else {
        let mut candidates = Vec::new();
        for (env_name, env) in &cfg.env {
            if let Some(candidate) = candidate(env_name, &env.provider, name)?
                && !candidates
                    .iter()
                    .any(|existing: &Candidate| existing.identity == candidate.identity)
            {
                candidates.push(candidate);
            }
        }
        candidates
    };
    if provider_env.is_none() && candidates.len() > 1 {
        let root = registry::dir();
        let mut scoped_matches = Vec::new();
        for candidate in &candidates {
            if registry::read_scoped_at(&root, &candidate.identity)
                .context("vps-ssh: scoped ledger candidate is unreadable")?
                .is_some()
            {
                scoped_matches.push(candidate);
            }
        }
        anyhow::ensure!(
            scoped_matches.len() <= 1,
            "vps-ssh: instance name is ambiguous across scoped provider records"
        );
        if let Some(candidate) = scoped_matches.first() {
            return Ok((**candidate).clone());
        }
        let legacy = registry::read_checked(name)
            .context("vps-ssh: legacy ledger candidate is unreadable")?;
        if let Some(record) = legacy.filter(|record| !record.account.is_empty()) {
            let mut matching = candidates.iter().filter(|candidate| {
                record.provider.eq_ignore_ascii_case(&candidate.provider)
                    && record.account == candidate.account
            });
            if let Some(candidate) = matching.next() {
                anyhow::ensure!(
                    matching.next().is_none(),
                    "vps-ssh: legacy ledger candidate is ambiguous across provider environments"
                );
                return Ok(candidate.clone());
            }
        }
    }
    match candidates.as_slice() {
        [candidate] => Ok(candidate.clone()),
        [] => Err(anyhow!(
            "vps-ssh: no configured VPS or Fly provider environment"
        )),
        _ => Err(anyhow!(
            "vps-ssh: instance name is ambiguous across configured provider environments; \
             pass --provider-env"
        )),
    }
}

/// Resolve a scoped registry endpoint, then query only its configured provider.
fn resolve_ip(cfg: &Config, name: &str, provider_env: Option<&str>) -> Result<(Candidate, String)> {
    registry::checked_name(name).context("vps-ssh: invalid instance name")?;
    let selected = select_candidate(cfg, name, provider_env)?;
    let root = registry::dir();
    let scoped = registry::read_scoped_at(&root, &selected.identity)
        .context("vps-ssh: scoped ledger record is unreadable; refusing to guess its address")?;
    // Always inspect the legacy name row as well: unreadable or contradictory
    // rows must not be hidden by a scoped hit or an API fallback.
    let legacy = registry::read_checked(name)
        .context("vps-ssh: legacy ledger record is unreadable; refusing to guess its address")?;
    if selected.provider == "fly" && scoped.is_none() {
        anyhow::bail!(
            "vps-ssh: scoped Fly ownership is absent; refusing provider address fallback"
        );
    }
    if let Some(row) = scoped {
        anyhow::ensure!(
            row.record.state == "ready" && !row.record.ip.is_empty(),
            "vps-ssh: scoped provider lifecycle is unresolved; refusing address fallback"
        );
        return Ok((selected, row.record.ip));
    }
    if let Some(record) = &legacy {
        let same_provider = record.provider.eq_ignore_ascii_case(&selected.provider);
        let proven_foreign =
            !record.account.is_empty() && (!same_provider || record.account != selected.account);
        if !proven_foreign && !same_provider {
            return Err(anyhow!(
                "vps-ssh: legacy ledger row has ambiguous provider ownership"
            ));
        }
    }

    let provider_name = selected.provider.clone();
    let provider = if provider_name == "fly" {
        let provider = crate::provider_factory::fly_provider_for(&selected.config, name)
            .ok_or_else(|| {
                anyhow!("vps-ssh: configured Fly provider credentials are unavailable")
            })?;
        let rt = crate::agent::provider_runtime()?;
        let ip = rt
            .block_on(provider.resolve_ip_readonly(name))
            .context("vps-ssh: configured Fly provider could not resolve the instance")?;
        return Ok((selected, ip));
    } else {
        crate::provider_factory::vps_provider_for(&selected.config, name).ok_or_else(|| {
            anyhow!("vps-ssh: configured VPS provider credentials are unavailable")
        })?
    };
    let rt = crate::agent::provider_runtime()?;
    let ip = rt
        .block_on(provider.resolve_ip_readonly(name))
        .context("vps-ssh: configured VPS provider could not resolve the instance")?;
    Ok((selected, ip))
}

/// Exec ssh to the named instance, running `cmd` (empty ⇒ a login shell).
/// Replaces this process on success (the pane/exec owns the PTY directly).
pub fn run(cfg: &Config, name: &str, cmd: &[String], provider_env: Option<&str>) -> Result<()> {
    use std::io::IsTerminal;

    let name = registry::checked_name(name).context("vps-ssh: invalid instance name")?;
    let selected = select_candidate(cfg, name, provider_env)?;
    crate::provider_factory::managed_custody_record_for_bridge(&selected.config, name)
        .context("vps-ssh: configured account SSH custody is unreadable or ambiguous")?;
    let (selected, ip) = resolve_ip(cfg, name, Some(&selected.env_name))?;
    let (key_path, _) = crate::provider_factory::managed_keypair_for_bridge(&selected.config, name)
        .context("vps-ssh: configured account SSH custody is unreadable or ambiguous")?;
    let shim = ssh_shim::SshShim {
        name: name.to_string(),
        ip,
        user: if selected.provider == "fly" {
            FLY_USER
        } else {
            thegn_svc::vps::VPS_USER
        }
        .into(),
        key_path,
        scope: Some(selected.identity),
    };
    shim.prepare_known_hosts()
        .context("vps-ssh: prepare the scoped known_hosts pin")?;
    let mut argv = shim.base_argv().context("vps-ssh: build the ssh argv")?;
    if std::io::stdin().is_terminal() {
        argv.insert(1, "-tt".into());
    }
    if !cmd.is_empty() {
        argv.push("--".into());
        argv.extend(cmd.iter().cloned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = std::process::Command::new(&argv[0]).args(&argv[1..]).exec();
        Err(err).with_context(|| format!("vps-ssh: exec {}", argv.join(" ")))
    }
    #[cfg(not(unix))]
    {
        let status = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .status()
            .with_context(|| format!("vps-ssh: run {}", argv.join(" ")))?;
        std::process::exit(status.code().unwrap_or(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider_config(provider: &str, token_ref: &str) -> EnvProviderConfig {
        EnvProviderConfig {
            provider: provider.into(),
            api_key_env: token_ref.into(),
            ..Default::default()
        }
    }

    fn config_with(providers: &[(&str, &str, &str)]) -> Config {
        let mut config = Config::default();
        for (env_name, provider, token_ref) in providers {
            config.env.insert(
                (*env_name).into(),
                thegn_core::config::EnvConfig {
                    provider: provider_config(provider, token_ref),
                    ..Default::default()
                },
            );
        }
        config
    }

    #[test]
    fn legacy_name_only_invocation_resolves_when_configured_identity_is_unique() {
        let _state = crate::testenv::IsolatedState::new();
        let config = config_with(&[("work", "hetzner", "TOKEN_A")]);
        let selected = select_candidate(&config, "same-name", None).unwrap();
        assert_eq!(selected.env_name, "work");
        assert_eq!(selected.provider, "hetzner");
    }

    #[test]
    fn fly_bridge_candidate_uses_the_canonical_app_scope() {
        let _state = crate::testenv::IsolatedState::new();
        let config = config_with(&[("fly", "fly", "FLY_TOKEN")]);
        let selected = select_candidate(&config, "same-name", None).unwrap();
        assert_eq!(
            selected.identity.name(),
            &thegn_svc::fly::app_name("same-name")
        );
    }

    #[test]
    fn name_only_invocation_refuses_equal_names_across_accounts_and_providers() {
        let _state = crate::testenv::IsolatedState::new();
        let accounts = config_with(&[
            ("work-a", "hetzner", "TOKEN_A"),
            ("work-b", "hetzner", "TOKEN_B"),
        ]);
        assert!(
            select_candidate(&accounts, "same-name", None)
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
        assert_eq!(
            select_candidate(&accounts, "same-name", Some("work-b"))
                .unwrap()
                .env_name,
            "work-b"
        );
        let providers = config_with(&[
            ("work-a", "hetzner", "TOKEN_A"),
            ("work-b", "fly", "TOKEN_A"),
        ]);
        assert!(
            select_candidate(&providers, "same-name", None)
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
    }

    #[test]
    fn resolve_ip_refuses_an_unreadable_legacy_candidate() {
        let _state = crate::testenv::IsolatedState::new();
        let config = config_with(&[("work", "hetzner", "TOKEN_A")]);
        let dir = registry::dir();
        thegn_core::fsperm::ensure_private_dir(&dir).unwrap();
        std::fs::write(dir.join("tg-corrupt.json"), b"not json").unwrap();

        let error = resolve_ip(&config, "tg-corrupt", Some("work")).unwrap_err();
        assert!(format!("{error:#}").contains("legacy ledger record is unreadable"));
    }

    #[test]
    fn name_only_invocation_uses_the_single_scoped_record_among_configured_envs() {
        let _state = crate::testenv::IsolatedState::new();
        let config = config_with(&[
            ("work-a", "hetzner", "TOKEN_A"),
            ("work-b", "hetzner", "TOKEN_B"),
        ]);
        let selected = candidate("work-b", &config.env["work-b"].provider, "same-name")
            .unwrap()
            .unwrap();
        let record = registry::VpsRecord {
            name: "same-name".into(),
            provider: selected.provider.clone(),
            state: "ready".into(),
            instance_id: "instance-b".into(),
            ip: "192.0.2.20".into(),
            created_at: 0,
            intent_id: None,
            owner: String::new(),
            account: selected.account,
            worktree: String::new(),
        };
        let row = registry::ScopedRecord::new(selected.identity, record).unwrap();
        registry::reserve_scoped_at(&registry::dir(), &row, 2).unwrap();

        let resolved = select_candidate(&config, "same-name", None).unwrap();
        assert_eq!(resolved.env_name, "work-b");
    }

    #[test]
    fn scoped_endpoint_selection_isolated_by_configured_account() {
        let _state = crate::testenv::IsolatedState::new();
        let config = config_with(&[
            ("work-a", "hetzner", "TOKEN_A"),
            ("work-b", "hetzner", "TOKEN_B"),
        ]);
        let name = "same-name";
        for (env_name, ip) in [("work-a", "192.0.2.10"), ("work-b", "192.0.2.20")] {
            let selected = candidate(env_name, &config.env[env_name].provider, name)
                .unwrap()
                .unwrap();
            let legacy = registry::VpsRecord {
                name: name.into(),
                provider: selected.provider.clone(),
                state: "ready".into(),
                instance_id: format!("id-{env_name}"),
                ip: ip.into(),
                created_at: 0,
                intent_id: None,
                owner: String::new(),
                account: selected.account.clone(),
                worktree: String::new(),
            };
            let row = registry::ScopedRecord::new(selected.identity, legacy).unwrap();
            registry::reserve_scoped_at(&registry::dir(), &row, 4).unwrap();
        }
        for (env_name, expected_ip) in [("work-a", "192.0.2.10"), ("work-b", "192.0.2.20")] {
            let (selected, ip) = resolve_ip(&config, name, Some(env_name)).unwrap();
            assert_eq!(selected.env_name, env_name);
            assert_eq!(ip, expected_ip);
        }
    }

    #[test]
    fn configured_custody_lookup_selects_the_matching_account_record() {
        let _state = crate::testenv::IsolatedState::new();
        let config = provider_config("hetzner", "TOKEN_A");
        let account_a = crate::provider_factory::managed_custody_account(&config);
        let other_config = provider_config("hetzner", "TOKEN_B");
        let account_b = crate::provider_factory::managed_custody_account(&other_config);
        assert_ne!(account_a, account_b);
        let public_key = concat!(
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIgVgF3FLyN2aHUalBpkk3cMVfTgD+7TrbdfTAcSvLvB ",
            "thegn"
        );
        thegn_core::managed_ssh::record_authorized(
            "hetzner",
            &account_a,
            "same-name",
            std::path::Path::new("/state/account-a"),
            public_key,
        )
        .unwrap();
        thegn_core::managed_ssh::record_authorized(
            "hetzner",
            &account_b,
            "same-name",
            std::path::Path::new("/state/account-b"),
            public_key,
        )
        .unwrap();
        let selected =
            crate::provider_factory::managed_custody_record_for_bridge(&config, "same-name")
                .unwrap()
                .unwrap();
        assert_eq!(selected.account, account_a);
        assert_eq!(
            selected.key_path.as_path(),
            std::path::Path::new("/state/account-a")
        );
    }
}
