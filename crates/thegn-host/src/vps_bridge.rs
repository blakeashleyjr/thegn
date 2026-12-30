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

/// Start a Fly machine the idle policy parked before a pane attaches to it.
/// Attaching to an already-provisioned worktree skips the provisioning pipeline
/// (and `auto_provision` is off by default), so nothing else would. Wakes only:
/// a missing machine is never created here. Doing it in the pane's own process
/// keeps the wait off the event loop, as `machine0-ssh` does.
fn wake_for_pane(
    selected: &Candidate,
    name: &str,
    managed_key: (std::path::PathBuf, String),
) -> Result<()> {
    if selected.provider != "fly" {
        return Ok(());
    }
    // ssh itself needs no API token, so an unresolved one (already warned about)
    // must not refuse an attach to a machine that is still running.
    let Some(thegn_svc::provider::Provider::Fly(provider)) =
        crate::provider_factory::provider_for_named_with_key(
            &selected.config,
            name,
            Some(managed_key),
        )
    else {
        return Ok(());
    };
    crate::agent::provider_runtime()?
        .block_on(provider.wake_existing(name, || {
            thegn_core::msg::info(&format!("starting the parked Fly machine for {name}"));
        }))
        .context("vps-ssh: the Fly machine could not be woken")
}

/// Exec ssh to the named instance, running `cmd` (empty ⇒ a login shell).
/// Replaces this process on success (the pane/exec owns the PTY directly).
/// A pane (stdin is a tty) wakes a parked Fly machine first; a control read
/// never does.
pub fn run(cfg: &Config, name: &str, cmd: &[String], provider_env: Option<&str>) -> Result<()> {
    use std::io::IsTerminal;

    let name = registry::checked_name(name).context("vps-ssh: invalid instance name")?;
    let selected = select_candidate(cfg, name, provider_env)?;
    crate::provider_factory::managed_custody_record_for_bridge(&selected.config, name)
        .context("vps-ssh: configured account SSH custody is unreadable or ambiguous")?;
    let (selected, ip) = resolve_ip(cfg, name, Some(&selected.env_name))?;
    let (key_path, pubkey) =
        crate::provider_factory::managed_keypair_for_bridge(&selected.config, name)
            .context("vps-ssh: configured account SSH custody is unreadable or ambiguous")?;
    let interactive = std::io::stdin().is_terminal();
    if interactive {
        wake_for_pane(&selected, name, (key_path.clone(), pubkey))?;
    }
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
    if interactive {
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

    #[cfg(unix)]
    const WAKE_TOKEN_ENV: &str = "TG_TEST_FLY_WAKE_TOKEN";

    /// A worktree bound to a ready Fly sandbox (`auto_provision` left at its
    /// default, off) behind a fake Machines API, with a fake `ssh` on PATH.
    #[cfg(unix)]
    struct FlyFixture {
        _state: crate::testenv::IsolatedState,
        _bin: tempfile::TempDir,
        worktree: tempfile::TempDir,
        config: Config,
        machine: std::sync::Arc<std::sync::Mutex<String>>,
        hits: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[cfg(unix)]
    impl FlyFixture {
        const NAME: &'static str = "tg-fly-wake";

        fn new(machine: &str, ssh_exit: i32) -> Self {
            use std::os::unix::fs::PermissionsExt as _;

            let bin = tempfile::tempdir().unwrap();
            let ssh = bin.path().join("ssh");
            std::fs::write(
                &ssh,
                format!("#!/bin/sh\ncat >/dev/null\nexit {ssh_exit}\n"),
            )
            .unwrap();
            std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
            let path = format!(
                "{}:{}",
                bin.path().display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let state = crate::testenv::IsolatedState::with_env(&[
                ("PATH", &path),
                (WAKE_TOKEN_ENV, "test-token"),
            ]);

            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let mut config = config_with(&[("fly", "fly", WAKE_TOKEN_ENV)]);
            config.sandbox.default_env = "fly".into();
            let env = config.env.get_mut("fly").unwrap();
            env.placement = thegn_core::config::PlacementMode::Provider;
            env.provider.id = Self::NAME.into();
            env.provider.api_base = format!("http://{}", listener.local_addr().unwrap());
            assert!(!env.provider.auto_provision, "the default is off");

            let selected = select_candidate(&config, Self::NAME, Some("fly")).unwrap();
            let metadata = serde_json::json!({
                "managed-by": "thegn",
                "tg-ctl": selected.identity.controller(),
                "tg-account": selected.account.clone(),
            });
            let row = registry::ScopedRecord::new(
                selected.identity,
                registry::VpsRecord {
                    name: Self::NAME.into(),
                    provider: "fly".into(),
                    state: "ready".into(),
                    instance_id: "machine-1".into(),
                    ip: "192.0.2.10".into(),
                    created_at: 1,
                    intent_id: None,
                    owner: String::new(),
                    account: selected.account,
                    worktree: String::new(),
                },
            )
            .unwrap();
            registry::reserve_scoped_at(&registry::dir(), &row, 2).unwrap();

            let worktree = tempfile::tempdir().unwrap();
            let machine = std::sync::Arc::new(std::sync::Mutex::new(machine.to_string()));
            let hits = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let (served, seen) = (machine.clone(), hits.clone());
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    serve_fly(stream, &served, &seen, &metadata);
                }
            });
            Self {
                _state: state,
                _bin: bin,
                worktree,
                config,
                machine,
                hits,
            }
        }

        fn wake(&self) -> Result<()> {
            let selected = select_candidate(&self.config, Self::NAME, Some("fly"))?;
            let key =
                crate::provider_factory::managed_keypair_for_bridge(&selected.config, Self::NAME)?;
            wake_for_pane(&selected, Self::NAME, key)
        }

        fn starts(&self) -> usize {
            self.hits
                .lock()
                .unwrap()
                .iter()
                .filter(|hit| hit.starts_with("POST ") && hit.contains("/machine-1/start "))
                .count()
        }
    }

    /// Answer one Machines API request. A start leaves the machine `starting`
    /// for one status poll, so a caller that does not wait returns too early.
    #[cfg(unix)]
    fn serve_fly(
        stream: std::net::TcpStream,
        machine: &std::sync::Mutex<String>,
        hits: &std::sync::Mutex<Vec<String>>,
        metadata: &serde_json::Value,
    ) {
        use std::io::{BufRead as _, Read as _, Write as _};

        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut reader = std::io::BufReader::new(stream);
        let mut request = String::new();
        if reader.read_line(&mut request).unwrap_or(0) == 0 {
            return;
        }
        let mut body_len = 0;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                break;
            }
            if let Some((key, value)) = header.split_once(':')
                && key.eq_ignore_ascii_case("content-length")
            {
                body_len = value.trim().parse().unwrap_or(0);
            }
        }
        let mut body = vec![0_u8; body_len];
        reader.read_exact(&mut body).unwrap();

        let mut state = machine.lock().unwrap();
        let shown = state.clone();
        let path = request.split(' ').nth(1).unwrap_or_default();
        if request.starts_with("POST ") && path.ends_with("/machine-1/start") {
            *state = "starting".into();
        } else if path.ends_with("/machine-1") && shown == "starting" {
            *state = "started".into();
        }
        drop(state);
        let row = serde_json::json!({
            "id": "machine-1", "name": "x", "state": shown,
            "config": {"metadata": metadata}
        });
        let reply = if path.ends_with("/machines") {
            serde_json::json!([row])
        } else {
            row
        }
        .to_string();
        hits.lock().unwrap().push(request);
        let response = format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{reply}",
            reply.len()
        );
        reader.get_mut().write_all(response.as_bytes()).unwrap();
    }

    /// Regression (THE-4706): with `auto_provision` off, an attach to an
    /// already-provisioned worktree never started its parked Fly machine.
    #[cfg(unix)]
    #[test]
    fn pane_attach_wakes_a_parked_fly_machine_without_auto_provision() {
        let fixture = FlyFixture::new("stopped", 0);
        fixture.wake().unwrap();
        assert_eq!(*fixture.machine.lock().unwrap(), "started");
        assert_eq!(fixture.starts(), 1);

        // Already running: nothing more is started.
        fixture.wake().unwrap();
        assert_eq!(fixture.starts(), 1);
    }

    /// Regression (THE-4706): a stopped machine's failed marker read looked
    /// like a bare sandbox, so the eager pass provisioned (and started) it.
    #[cfg(unix)]
    #[test]
    fn eager_pass_leaves_a_background_worktrees_parked_fly_machine_alone() {
        let fixture = FlyFixture::new("stopped", 1);
        let worktree = fixture.worktree.path().to_string_lossy().into_owned();
        let eager = || crate::handlers::provision::eager_wants(&fixture.config, &worktree, false);
        assert!(!eager());
        assert_eq!(fixture.starts(), 0);
        assert!(
            !fixture.hits.lock().unwrap().is_empty(),
            "the state came from the Machines API"
        );

        // The same worktree with a running but bare machine is still eager work.
        *fixture.machine.lock().unwrap() = "started".into();
        assert!(eager());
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
