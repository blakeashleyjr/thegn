use super::{
    ProvisionOutcome, ProvisionedSandbox, finish_provisioning_with_rollback, nix_egress_hint,
    provision_guard_for_ensure_result, static_tunnel_refusal,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use thegn_core::config::{
    EnvProviderConfig, EnvProviderKind, SandboxEgress, SandboxProfile, VpnConfig, VpnProviderKind,
};
use thegn_core::envplan::{ProvisionStep, StepKind};
use thegn_core::sandbox::{RefusalClass, TUNNEL_ONLY_REFUSAL};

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

    let error =
        finish_provisioning_with_rollback(Err(anyhow::anyhow!("Install Nix failed")), Some(guard))
            .expect_err("failed provisioning remains an error");

    assert!(format!("{error:#}").contains("was destroyed"));
    assert!(format!("{error:#}").contains("Install Nix failed"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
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
