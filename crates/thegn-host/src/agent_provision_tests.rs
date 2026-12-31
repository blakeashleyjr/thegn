use super::{
    ProvisionOutcome, ProvisionedSandbox, auto_provision_sandbox,
    finish_provisioning_with_rollback, host_cache_substituter, nix_egress_hint,
    provision_guard_for_ensure_result, static_tunnel_refusal,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use thegn_core::config::{
    EnvProviderConfig, EnvProviderKind, SandboxEgress, SandboxProfile, VpnConfig, VpnProviderKind,
};
use thegn_core::envplan::{ProvisionStep, StepKind};
use thegn_core::sandbox::{RefusalClass, TUNNEL_ONLY_REFUSAL};

/// An x86_64 sandbox with only an ARM bridge gets no host cache: its tunnel
/// would never start, and the dead URL would make Nix mandatory.
#[test]
fn host_cache_needs_a_bridge_for_the_sandbox_cpu() {
    use thegn_core::envplan::{EnvRequirements, PlanOpts, plan};

    let dir = tempfile::tempdir().unwrap();
    let elf = |machine: u16| {
        let mut header = vec![0_u8; 64];
        header[..6].copy_from_slice(b"\x7fELF\x02\x01");
        header[18..20].copy_from_slice(&machine.to_le_bytes());
        header
    };
    let bridge_usable = || {
        crate::bridge_sup::bridge_for_sandbox_in(
            None,
            Some(dir.path()),
            "the-4707-host-cache",
            "box",
            || Ok((0, "<<THEGN_ARCH:x86_64:THEGN_ARCH>>\n".to_string())),
            |_| {},
        )
        .is_some()
    };
    let install_key = || {
        Ok(crate::nix_signing::InstallKey {
            secret: "unused".into(),
            public: "thegn-test:AAAA".into(),
        })
    };
    let req = EnvRequirements {
        nix_classic: true,
        ..Default::default()
    };
    let steps = |(host_cache_url, host_cache_key)| {
        let opts = PlanOpts {
            host_cache_url,
            host_cache_key,
            ..Default::default()
        };
        plan(&req, &opts).steps
    };
    let verifies_nix = |steps: &[ProvisionStep]| steps.iter().any(|step| step.id == "nix_verify");

    std::fs::write(dir.path().join("thegn-musl-arm64"), elf(0xb7)).unwrap();
    let options = host_cache_substituter(true, bridge_usable, || panic!("no key is needed"));
    assert_eq!(options, (None, None));
    let wrong_arch = steps(options);
    assert!(!format!("{wrong_arch:?}").contains("8484"));
    assert!(!verifies_nix(&wrong_arch));

    std::fs::write(dir.path().join("thegn-musl-amd64"), elf(0x3e)).unwrap();
    let options = host_cache_substituter(true, bridge_usable, install_key);
    assert_eq!(options.1.as_deref(), Some("thegn-test:AAAA"));
    let matching = steps(options);
    assert!(format!("{matching:?}").contains("http://127.0.0.1:8484"));
    assert!(verifies_nix(&matching));

    let off = host_cache_substituter(false, || panic!("not probed"), install_key);
    assert_eq!(off, (None, None));
}

#[test]
fn provision_guard_destroys_once_on_drop() {
    let calls = Arc::new(AtomicUsize::new(0));
    let destroyed_name = Arc::new(Mutex::new(None));
    let calls_for_destroy = Arc::clone(&calls);
    let name_for_destroy = Arc::clone(&destroyed_name);
    let guard = ProvisionedSandbox::new(
        "sandbox-created-here".to_string(),
        Box::new(move |name| {
            calls_for_destroy.fetch_add(1, Ordering::SeqCst);
            *name_for_destroy
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(name.to_string());
            Ok(())
        }),
    );

    drop(guard);

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *destroyed_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        Some("sandbox-created-here".to_string())
    );
}

#[test]
fn provision_guard_commit_never_destroys() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_destroy = Arc::clone(&calls);
    let guard = ProvisionedSandbox::new(
        "sandbox-created-here".to_string(),
        Box::new(move |_| {
            calls_for_destroy.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }),
    );

    guard.commit();

    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn provision_guard_destroy_failure_does_not_panic() {
    let guard = ProvisionedSandbox::new(
        "sandbox-created-here".to_string(),
        Box::new(|_| anyhow::bail!("destroy failed")),
    );

    drop(guard);
}

struct FailingSeedTransport;

impl crate::provider_git::SeedTransport for FailingSeedTransport {
    fn sh(&self, script: &str) -> anyhow::Result<(i32, String)> {
        if script.contains("TG-SEED-ERROR") {
            Ok((
                70,
                "TG-SEED-ERROR:clone\nCould not read missing-parent".to_string(),
            ))
        } else {
            Ok((0, String::new()))
        }
    }

    fn write(&self, _path: &str, _bytes: &[u8]) -> anyhow::Result<()> {
        Ok(())
    }

    fn label(&self) -> String {
        "seed failure test".to_string()
    }
}

#[test]
#[expect(clippy::disallowed_methods, reason = "test fixture command")]
fn failed_seed_destroys_the_sandbox_created_for_provisioning() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let root = tempfile::tempdir().unwrap();
    let worktree = root.path().join("worktree");
    std::fs::create_dir_all(&worktree).unwrap();
    let mut git = thegn_core::util::git_cmd(&worktree);
    git.args(["init", "-q", "-b", "lane"]);
    assert!(git.status().unwrap().success());
    let mut git = thegn_core::util::git_cmd(&worktree);
    git.args([
        "-c",
        "commit.gpgsign=false",
        "config",
        "user.name",
        "Seed Test",
    ]);
    assert!(git.status().unwrap().success());
    let mut git = thegn_core::util::git_cmd(&worktree);
    git.args([
        "-c",
        "commit.gpgsign=false",
        "config",
        "user.email",
        "seed@example.invalid",
    ]);
    assert!(git.status().unwrap().success());
    std::fs::write(worktree.join("seed.txt"), "seed\n").unwrap();
    let mut git = thegn_core::util::git_cmd(&worktree);
    git.args(["add", "seed.txt"]);
    assert!(git.status().unwrap().success());
    let mut git = thegn_core::util::git_cmd(&worktree);
    git.args(["-c", "commit.gpgsign=false", "commit", "-q", "-m", "seed"]);
    assert!(git.status().unwrap().success());

    let destroyed = Arc::new(AtomicUsize::new(0));
    let destroyed_name = Arc::new(Mutex::new(None));
    let on_destroy = Arc::clone(&destroyed);
    let on_destroy_name = Arc::clone(&destroyed_name);
    let result = {
        let _created = provision_guard_for_ensure_result(
            true,
            "fresh-sandbox".to_string(),
            Box::new(move |name| {
                on_destroy.fetch_add(1, Ordering::SeqCst);
                *on_destroy_name
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(name.to_string());
                Ok(())
            }),
        )
        .expect("a sandbox created by ensure_exists must receive a rollback guard");
        crate::provider_git::seed_from_bundle_with(
            &FailingSeedTransport,
            worktree.to_str().unwrap(),
            "/workspace",
            "lane",
        )
    };

    let error = result.expect_err("the forced seed failure must fail provisioning");
    assert!(format!("{error:#}").contains("TG-SEED-ERROR:clone"));
    assert_eq!(destroyed.load(Ordering::SeqCst), 1);
    assert_eq!(
        *destroyed_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        Some("fresh-sandbox".to_string())
    );
}

#[test]
fn provision_failure_rollback_destroys_the_new_sandbox_once() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_destroy = Arc::clone(&calls);
    let guard = provision_guard_for_ensure_result(
        true,
        "sandbox-created-here".to_string(),
        Box::new(move |name| {
            assert_eq!(name, "sandbox-created-here");
            calls_for_destroy.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }),
    )
    .expect("the sandbox was created by this attempt");

    let Err(error) =
        finish_provisioning_with_rollback(Err(anyhow::anyhow!("Install Nix failed")), Some(guard))
    else {
        panic!("failed provisioning remains an error");
    };

    assert!(format!("{error:#}").contains("was destroyed"));
    assert!(format!("{error:#}").contains("Install Nix failed"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// A provider whose listing is shared between provisioning runs.
struct ListedSandboxes(Arc<Mutex<Vec<String>>>);

impl crate::agent_teardown::SandboxOps for ListedSandboxes {
    fn destroy(&mut self, name: &str) -> Result<(), String> {
        self.0.lock().unwrap().retain(|listed| listed != name);
        Ok(())
    }

    fn inventory(&mut self) -> anyhow::Result<thegn_svc::provider::InventoryReport> {
        Ok(thegn_svc::provider::InventoryReport::from_ids(
            self.0.lock().unwrap().clone(),
        ))
    }
}

#[test]
fn rolled_back_workspace_failure_lets_a_second_run_create_a_new_sandbox() {
    use thegn_core::provision_journal::{
        self as journal, InitialAttempt, InitialPhase, InitialReplayAction,
    };

    let _state = thegn_core::testenv::IsolatedState::new();
    let listed = Arc::new(Mutex::new(Vec::<String>::new()));

    for run in 1..=2 {
        let mut attempt = journal::read_initial_result("tg-a")
            .unwrap()
            .unwrap_or_else(|| {
                InitialAttempt::create_intent("/wt/a", "dev", "tg-a", "sprites", "acct")
            });
        let on_provider = listed.lock().unwrap().first().cloned();
        assert_eq!(
            journal::initial_replay_action(&attempt, on_provider.as_deref()).unwrap(),
            InitialReplayAction::Create,
            "run {run} must create a sandbox"
        );
        listed.lock().unwrap().push("tg-a".to_string());
        attempt.object = Some("tg-a".to_string());
        attempt.advance(InitialPhase::Created);
        journal::write_initial("tg-a", &attempt).unwrap();

        let rollback_listed = Arc::clone(&listed);
        let guard = provision_guard_for_ensure_result(
            true,
            "tg-a".to_string(),
            Box::new(move |name| {
                crate::agent_teardown::destroy_and_clear_markers(
                    Some(&mut ListedSandboxes(rollback_listed)),
                    "sprites",
                    "/wt/a",
                    name,
                    &mut std::time::Instant::now,
                    &mut |_| {},
                )
                .map_err(anyhow::Error::msg)
            }),
        );
        let Err(error) = finish_provisioning_with_rollback(
            Err(anyhow::anyhow!("Prepare workspace failed")),
            guard,
        ) else {
            panic!("failed provisioning remains an error");
        };
        assert!(format!("{error:#}").contains("was destroyed"), "{error:#}");
        assert!(listed.lock().unwrap().is_empty());
        assert_eq!(journal::read_initial_result("tg-a").unwrap(), None);
    }
}

/// Record a created attempt for `tg-a` and return the guard that rolls it back.
fn created_attempt_with_guard(
    mut ops: impl crate::agent_teardown::SandboxOps + Send + 'static,
) -> (
    thegn_core::provision_journal::InitialAttempt,
    Option<ProvisionedSandbox>,
) {
    use thegn_core::provision_journal::{self as journal, InitialAttempt, InitialPhase};

    let mut attempt = InitialAttempt::create_intent("/wt/a", "dev", "tg-a", "sprites", "acct");
    attempt.object = Some("tg-a".to_string());
    attempt.advance(InitialPhase::Created);
    journal::write_initial("tg-a", &attempt).unwrap();
    let guard = provision_guard_for_ensure_result(
        true,
        "tg-a".to_string(),
        Box::new(move |name| {
            crate::agent_teardown::destroy_and_clear_markers(
                Some(&mut ops),
                "sprites",
                "/wt/a",
                name,
                &mut std::time::Instant::now,
                &mut |_| {},
            )
            .map_err(anyhow::Error::msg)
        }),
    );
    (attempt, guard)
}

/// A provider that refuses every destroy.
struct RefusesDestroy;

impl crate::agent_teardown::SandboxOps for RefusesDestroy {
    fn destroy(&mut self, _name: &str) -> Result<(), String> {
        Err("provider unavailable".to_string())
    }

    fn inventory(&mut self) -> anyhow::Result<thegn_svc::provider::InventoryReport> {
        panic!("a refused destroy is never confirmed")
    }
}

#[test]
fn failed_rollback_destroy_keeps_the_initial_attempt() {
    use thegn_core::provision_journal as journal;

    let _state = thegn_core::testenv::IsolatedState::new();
    let (attempt, guard) = created_attempt_with_guard(RefusesDestroy);
    let Err(error) =
        finish_provisioning_with_rollback(Err(anyhow::anyhow!("Prepare workspace failed")), guard)
    else {
        panic!("failed provisioning remains an error");
    };
    assert!(
        format!("{error:#}").contains("could not be destroyed"),
        "{error:#}"
    );
    assert_eq!(journal::read_initial_result("tg-a").unwrap(), Some(attempt));
}

#[test]
fn dropped_guard_clears_the_attempt_only_when_its_destroy_succeeds() {
    use thegn_core::provision_journal as journal;

    let _state = thegn_core::testenv::IsolatedState::new();
    let (attempt, guard) = created_attempt_with_guard(RefusesDestroy);
    drop(guard);
    assert_eq!(journal::read_initial_result("tg-a").unwrap(), Some(attempt));

    let listed = Arc::new(Mutex::new(vec!["tg-a".to_string()]));
    let (_, guard) = created_attempt_with_guard(ListedSandboxes(Arc::clone(&listed)));
    drop(guard);
    assert!(listed.lock().unwrap().is_empty());
    assert_eq!(journal::read_initial_result("tg-a").unwrap(), None);
}

/// What the fake Daytona API holds and what it was asked to do.
#[derive(Default)]
struct FakeDaytona {
    listed: Vec<String>,
    creates: usize,
    deletes: usize,
    refuse_delete: bool,
}

impl FakeDaytona {
    /// Answer one request: the status line's code and the JSON body.
    fn answer(&mut self, request_line: &str) -> (&'static str, String) {
        let row = |id: &String| {
            serde_json::json!({"id": id, "labels": {"thegn.name": "sbx-test"}}).to_string()
        };
        if request_line.starts_with("POST /sandbox ") {
            self.creates += 1;
            let id = format!("server-id-{}", self.creates);
            let body = row(&id);
            self.listed.push(id);
            ("200 OK", body)
        } else if request_line.starts_with("GET /sandbox ") {
            let rows: Vec<String> = self.listed.iter().map(row).collect();
            ("200 OK", format!("[{}]", rows.join(",")))
        } else if let Some(rest) = request_line.strip_prefix("DELETE /sandbox/") {
            self.deletes += 1;
            if self.refuse_delete {
                return ("500 Internal Server Error", String::new());
            }
            let id = rest.split(' ').next().unwrap_or_default();
            self.listed.retain(|listed| listed != id);
            ("200 OK", String::new())
        } else {
            ("404 Not Found", String::new())
        }
    }
}

/// Serve `state` on a loopback port until the test process ends.
fn serve_fake_daytona(state: Arc<Mutex<FakeDaytona>>) -> String {
    use std::io::{BufRead, BufReader, Read, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut reader = BufReader::new(stream.unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let mut length = 0_usize;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                let header = header.trim().to_ascii_lowercase();
                if header.is_empty() {
                    break;
                }
                if let Some(value) = header.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            reader.read_exact(&mut vec![0; length]).unwrap();
            let (status, body) = state.lock().unwrap().answer(&request_line);
            write!(
                reader.get_mut(),
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    base
}

/// Warm-on-open through the real provider client. The server-assigned id is not
/// the sandbox name, so the open fails right after the create is recorded.
#[test]
fn failed_warm_on_open_clears_the_attempt_only_when_its_rollback_succeeds() {
    use thegn_core::config::{Config, EnvConfig, PlacementMode};
    use thegn_core::provision_journal::{self as journal, InitialPhase};
    use thegn_core::store::WorkspaceStore;

    let _state = thegn_core::testenv::IsolatedState::with_env(&[(
        "TG_TEST_DAYTONA_WARM_TOKEN",
        "test-token",
    )]);
    let fake = Arc::new(Mutex::new(FakeDaytona::default()));
    let dir = tempfile::tempdir().unwrap();
    let worktree = dir.path().to_string_lossy().into_owned();
    thegn_core::db::Db::open()
        .unwrap()
        .put_worktree("app/wt", &worktree, &worktree, "main", None, None)
        .unwrap();
    let cfg = Config {
        env: [(
            "cloud".into(),
            EnvConfig {
                placement: PlacementMode::Provider,
                provider: EnvProviderConfig {
                    api_version: None,
                    provider: "daytona".into(),
                    api_base: serve_fake_daytona(Arc::clone(&fake)),
                    api_key_env: "TG_TEST_DAYTONA_WARM_TOKEN".into(),
                    auto_provision: true,
                    id: "sbx-test".into(),
                    ..EnvProviderConfig::default()
                },
                ..EnvConfig::default()
            },
        )]
        .into(),
        ..Config::default()
    };
    let open = || match auto_provision_sandbox(&cfg, "cloud", &worktree) {
        Ok(_) => panic!("the open must fail"),
        Err(error) => format!("{error:#}"),
    };

    for run in 1..=2 {
        let error = open();
        assert!(error.contains("cannot be addressed as sandbox"), "{error}");
        let fake = fake.lock().unwrap();
        assert_eq!((fake.creates, fake.deletes), (run, run));
        assert!(fake.listed.is_empty());
        assert_eq!(journal::read_initial_result("sbx-test").unwrap(), None);
    }

    fake.lock().unwrap().refuse_delete = true;
    let error = open();
    assert!(error.contains("cannot be addressed as sandbox"), "{error}");
    let kept = journal::read_initial_result("sbx-test")
        .unwrap()
        .expect("a failed rollback keeps the attempt");
    assert_eq!(kept.phase, InitialPhase::Created);
    let error = open();
    assert!(error.contains("provider object is unverified"), "{error}");
    assert_eq!(fake.lock().unwrap().creates, 3);
}

#[test]
fn successful_provisioning_keeps_the_new_sandbox() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_destroy = Arc::clone(&calls);
    let guard = provision_guard_for_ensure_result(
        true,
        "sandbox-created-here".to_string(),
        Box::new(move |_| {
            calls_for_destroy.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }),
    );

    finish_provisioning_with_rollback(Ok(ProvisionOutcome::ready(None)), guard)
        .expect("successful provisioning keeps the sandbox");

    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn nix_provisioning_under_vercel_deny_names_egress_keys_and_hosts() {
    let pc = EnvProviderConfig {
        api_version: None,
        provider: "vercel".into(),
        ..EnvProviderConfig::default()
    };
    let plan = [ProvisionStep {
        id: "nix".into(),
        label: "Install Nix".into(),
        kind: StepKind::Exec(String::new()),
    }];

    let hint = nix_egress_hint(EnvProviderKind::Vercel, &pc, &plan)
        .expect("deny egress blocks Nix network requirements");
    for expected in [
        "[env.<name>.provider]",
        "`egress`",
        "egress_allow",
        "nixos.org",
        "cache.nixos.org",
        "releases.nixos.org",
        "github.com",
    ] {
        assert!(hint.contains(expected), "missing {expected} in {hint}");
    }
}

#[test]
fn nix_provisioning_egress_hint_respects_allow_all_and_non_nix_plans() {
    let mut pc = EnvProviderConfig {
        api_version: None,
        provider: "vercel".into(),
        egress: SandboxEgress::AllowAll,
        ..EnvProviderConfig::default()
    };
    let plan = [ProvisionStep {
        id: "nix".into(),
        label: "Install Nix".into(),
        kind: StepKind::Exec(String::new()),
    }];
    assert!(nix_egress_hint(EnvProviderKind::Vercel, &pc, &plan).is_none());

    pc.egress = SandboxEgress::Deny;
    pc.egress_allow = vec![
        "nixos.org".into(),
        "cache.nixos.org".into(),
        "releases.nixos.org".into(),
        "github.com".into(),
    ];
    assert!(nix_egress_hint(EnvProviderKind::Vercel, &pc, &plan).is_none());

    pc.egress_allow.clear();
    let non_nix_plan = [ProvisionStep {
        id: "workspace".into(),
        label: "Prepare workspace".into(),
        kind: StepKind::Exec(String::new()),
    }];
    assert!(nix_egress_hint(EnvProviderKind::Vercel, &pc, &non_nix_plan).is_none());
}

#[test]
fn nix_egress_hint_matches_vercel_wildcard_semantics() {
    // `vercel::egress` sends `*.x` for strict subdomains only and adds the apex
    // explicitly for a bare `x`, so `*.nixos.org` alone leaves `nixos.org`
    // blocked (the hint is right), while bare `nixos.org` covers the subdomains.
    let plan = [ProvisionStep {
        id: "nix".into(),
        label: "Install Nix".into(),
        kind: StepKind::Exec(String::new()),
    }];
    let mut pc = EnvProviderConfig {
        api_version: None,
        provider: "vercel".into(),
        egress: SandboxEgress::Deny,
        egress_allow: vec!["*.nixos.org".into(), "github.com".into()],
        ..EnvProviderConfig::default()
    };
    assert!(nix_egress_hint(EnvProviderKind::Vercel, &pc, &plan).is_some());

    pc.egress_allow = vec!["nixos.org".into(), "github.com".into()];
    assert!(nix_egress_hint(EnvProviderKind::Vercel, &pc, &plan).is_none());

    pc.egress_allow = vec![
        "*.nixos.org".into(),
        "=nixos.org".into(),
        "github.com".into(),
    ];
    assert!(nix_egress_hint(EnvProviderKind::Vercel, &pc, &plan).is_none());
}

#[test]
fn provision_preexisting_sandbox_is_not_destroyed() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_destroy = Arc::clone(&calls);
    let guard = provision_guard_for_ensure_result(
        false,
        "sandbox-already-existed".to_string(),
        Box::new(move |_| {
            calls_for_destroy.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }),
    );

    assert!(guard.is_none());
    drop(guard);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn provision_static_tunnel_refusal_only_for_sealed_tunnel_provider_with_vpn() {
    let profiles = [
        SandboxProfile::Open,
        SandboxProfile::Hardened,
        SandboxProfile::Sealed,
        SandboxProfile::SealedTunnel,
    ];
    let vpn_providers = [VpnProviderKind::None, VpnProviderKind::Tailscale];

    for is_provider in [false, true] {
        for profile in profiles {
            for provider in vpn_providers {
                let vpn = VpnConfig {
                    provider,
                    ..VpnConfig::default()
                };
                let refusal = static_tunnel_refusal(is_provider, profile, &vpn, "provider:test");
                let expected = is_provider
                    && profile == SandboxProfile::SealedTunnel
                    && provider == VpnProviderKind::Tailscale;

                if expected {
                    match refusal {
                        Some(thegn_core::sandbox::EnterError::Refused(refusal)) => {
                            assert_eq!(refusal.class, RefusalClass::TunnelUnenforced);
                            assert_eq!(refusal.message, TUNNEL_ONLY_REFUSAL);
                        }
                        other => panic!("expected tunnel refusal, got {other:?}"),
                    }
                } else {
                    assert!(refusal.is_none());
                }
            }
        }
    }
}
