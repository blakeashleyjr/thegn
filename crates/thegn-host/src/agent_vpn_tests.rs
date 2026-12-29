use super::*;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use thegn_core::config::{VpnMode, VpnOnError, VpnProviderKind};
use thegn_svc::vpn::{Attachment, DnsConfig, OciRuntime, Requirements, SidecarPlan, VpnProvider};

#[derive(Clone, Default)]
struct Calls {
    ups: Arc<Mutex<Vec<String>>>,
    readies: Arc<Mutex<Vec<String>>>,
    downs: Arc<Mutex<Vec<String>>>,
    removals: Arc<Mutex<Vec<String>>>,
}

struct FakeProvider {
    calls: Calls,
    ready_fails: bool,
    ready_context: bool,
    up_fails: bool,
    up_drift: bool,
}

impl VpnProvider for FakeProvider {
    fn kind(&self) -> &'static str {
        "test"
    }

    fn requirements(&self) -> Requirements {
        Requirements::default()
    }

    fn dns(&self) -> DnsConfig {
        DnsConfig::default()
    }

    fn sidecar_plan(&self, _container: &str) -> anyhow::Result<SidecarPlan> {
        anyhow::bail!("not used by the fake provider")
    }

    fn up(&self, _rt: &OciRuntime, container: &str) -> anyhow::Result<Attachment> {
        self.calls.ups.lock().unwrap().push(container.to_string());
        if self.up_drift {
            return Err(anyhow::Error::new(thegn_svc::vpn::VpnSidecarDrift {
                sidecar: container.into(),
                found: None,
            }));
        }
        if self.up_fails {
            anyhow::bail!("partial bring-up failure")
        }
        Ok(Attachment::default())
    }

    fn ready(&self, _rt: &OciRuntime, container: &str, _timeout: Duration) -> anyhow::Result<()> {
        self.calls
            .readies
            .lock()
            .unwrap()
            .push(container.to_string());
        if self.ready_fails {
            if self.ready_context {
                return Err(
                    anyhow::anyhow!("readiness timeout").context("underlying probe failure")
                );
            }
            anyhow::bail!("readiness timeout")
        }
        Ok(())
    }

    fn down(&self, _rt: &OciRuntime, container: &str) -> anyhow::Result<()> {
        self.calls.downs.lock().unwrap().push(container.to_string());
        Ok(())
    }
}

fn vpn_spec(on_error: VpnOnError) -> thegn_core::sandbox::SandboxSpec {
    let vpn_config = thegn_core::config::VpnConfig {
        provider: VpnProviderKind::Tailscale,
        mode: VpnMode::Sidecar,
        on_error,
        ..Default::default()
    };
    let vpn = thegn_core::sandbox::build_vpn_spec(
        &vpn_config,
        "tg-test-wt",
        thegn_core::config::SandboxProfile::Hardened,
    )
    .expect("enabled VPN config resolves");
    thegn_core::sandbox::SandboxSpec {
        backend: thegn_core::sandbox::Backend::Podman,
        image: Some("test:latest".into()),
        worktree: std::path::PathBuf::from("/repo/wt"),
        file_access: thegn_core::config::FileAccess::Worktree,
        name: "tg-test-wt".into(),
        vpn: Some(vpn),
        ..thegn_core::sandbox::SandboxSpec::default()
    }
}

fn fake(ready_fails: bool) -> FakeProvider {
    FakeProvider {
        calls: Calls::default(),
        ready_fails,
        ready_context: false,
        up_fails: false,
        up_drift: false,
    }
}

#[test]
fn in_container_warn_keeps_vpn_capability_request() {
    let mut spec = vpn_spec(VpnOnError::Warn);
    spec.vpn.as_mut().unwrap().mode = VpnMode::InContainer;

    attach_vpn(&mut spec).unwrap();

    assert!(spec.vpn.is_some());
}

#[test]
fn in_container_launch_failure_does_not_roll_back_sidecar() {
    let mut spec = vpn_spec(VpnOnError::Warn);
    spec.vpn.as_mut().unwrap().mode = VpnMode::InContainer;
    let provider = fake(false);
    let calls = provider.calls.clone();
    let rt = OciRuntime::new(vec!["fake-runtime".into()]);

    let result: anyhow::Result<()> = run_with_vpn_rollback_using(
        &mut spec,
        &provider,
        &rt,
        |_spec| anyhow::bail!("ensure failed"),
        record_removal(&calls),
    );

    assert!(result.is_err());
    assert!(calls.downs.lock().unwrap().is_empty());
    assert!(calls.removals.lock().unwrap().is_empty());
}

#[test]
fn bring_up_failure_rolls_back_partial_sidecar() {
    let mut spec = vpn_spec(VpnOnError::Warn);
    let mut provider = fake(false);
    provider.up_fails = true;
    let calls = provider.calls.clone();
    let sidecar = thegn_core::sandbox::vpn_sidecar_name(&spec.name);
    let rt = OciRuntime::new(vec!["fake-runtime".into()]);

    attach_vpn_with(&mut spec, &provider, &rt, record_removal(&calls)).unwrap();

    assert!(spec.vpn.is_none());
    assert_eq!(*calls.ups.lock().unwrap(), vec![sidecar.clone()]);
    assert!(calls.readies.lock().unwrap().is_empty());
    assert_eq!(*calls.downs.lock().unwrap(), vec![sidecar.clone()]);
    assert_eq!(*calls.removals.lock().unwrap(), vec![sidecar]);
}

fn record_removal(calls: &Calls) -> impl FnOnce(&OciRuntime, &str) -> anyhow::Result<()> + '_ {
    move |_rt, sidecar| {
        calls.removals.lock().unwrap().push(sidecar.to_string());
        Ok(())
    }
}

#[test]
fn readiness_failure_tears_down_exact_sidecar_under_fail_policy() {
    let mut spec = vpn_spec(VpnOnError::Fail);
    let provider = fake(true);
    let calls = provider.calls.clone();
    let sidecar = thegn_core::sandbox::vpn_sidecar_name(&spec.name);
    let rt = OciRuntime::new(vec!["fake-runtime".into()]);

    assert!(attach_vpn_with(&mut spec, &provider, &rt, record_removal(&calls)).is_err());
    assert_eq!(*calls.ups.lock().unwrap(), vec![sidecar.clone()]);
    assert_eq!(*calls.readies.lock().unwrap(), vec![sidecar.clone()]);
    assert_eq!(*calls.downs.lock().unwrap(), vec![sidecar.clone()]);
    assert_eq!(*calls.removals.lock().unwrap(), vec![sidecar]);
}

#[test]
fn readiness_failure_preserves_cause_and_tears_down_sidecar() {
    let mut spec = vpn_spec(VpnOnError::Fail);
    let mut provider = fake(true);
    provider.ready_context = true;
    let calls = provider.calls.clone();
    let sidecar = thegn_core::sandbox::vpn_sidecar_name(&spec.name);
    let rt = OciRuntime::new(vec!["fake-runtime".into()]);

    let error = attach_vpn_with(&mut spec, &provider, &rt, record_removal(&calls))
        .expect_err("readiness failure aborts launch under fail policy");

    let message = format!("{error:#}");
    assert!(message.contains("underlying probe failure"), "{message}");
    assert_eq!(*calls.ups.lock().unwrap(), vec![sidecar.clone()]);
    assert_eq!(*calls.readies.lock().unwrap(), vec![sidecar.clone()]);
    assert_eq!(*calls.downs.lock().unwrap(), vec![sidecar.clone()]);
    assert_eq!(*calls.removals.lock().unwrap(), vec![sidecar]);
}

#[test]
fn readiness_failure_warn_clears_vpn_after_teardown() {
    let mut spec = vpn_spec(VpnOnError::Warn);
    let provider = fake(true);
    let calls = provider.calls.clone();
    let sidecar = thegn_core::sandbox::vpn_sidecar_name(&spec.name);
    let rt = OciRuntime::new(vec!["fake-runtime".into()]);

    attach_vpn_with(&mut spec, &provider, &rt, record_removal(&calls)).unwrap();
    assert!(spec.vpn.is_none());
    assert_eq!(*calls.ups.lock().unwrap(), vec![sidecar.clone()]);
    assert_eq!(*calls.readies.lock().unwrap(), vec![sidecar.clone()]);
    assert_eq!(*calls.downs.lock().unwrap(), vec![sidecar.clone()]);
    assert_eq!(*calls.removals.lock().unwrap(), vec![sidecar]);
}

#[test]
fn later_launch_failure_tears_down_attached_sidecar() {
    let mut spec = vpn_spec(VpnOnError::Fail);
    let provider = fake(false);
    let calls = provider.calls.clone();
    let sidecar = thegn_core::sandbox::vpn_sidecar_name(&spec.name);
    let rt = OciRuntime::new(vec!["fake-runtime".into()]);
    attach_vpn_with(&mut spec, &provider, &rt, record_removal(&calls)).unwrap();

    let result: anyhow::Result<()> = run_with_vpn_rollback_using(
        &mut spec,
        &provider,
        &rt,
        |_spec| anyhow::bail!("ensure failed"),
        record_removal(&calls),
    );

    assert!(result.is_err());
    assert_eq!(*calls.ups.lock().unwrap(), vec![sidecar.clone()]);
    assert_eq!(*calls.readies.lock().unwrap(), vec![sidecar.clone()]);
    assert_eq!(*calls.downs.lock().unwrap(), vec![sidecar.clone()]);
    assert_eq!(*calls.removals.lock().unwrap(), vec![sidecar]);
}

#[test]
fn tunnel_only_refusal_precedes_launch_effects() {
    let mut spec = vpn_spec(VpnOnError::Fail);
    spec.vpn.as_mut().unwrap().tunnel_only = true;
    let mut effects = 0;

    let result = admit_final_sandbox_spec_then(&mut spec, |_| {
        effects += 1;
        Ok(())
    });

    assert!(result.is_err());
    assert_eq!(effects, 0);
    let error = result.unwrap_err();
    let refusal = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<thegn_core::sandbox::EnterError>());
    assert!(matches!(
        refusal,
        Some(thegn_core::sandbox::EnterError::Refused(refusal))
            if refusal.class == thegn_core::sandbox::RefusalClass::TunnelUnenforced
    ));
}

#[test]
fn vpn_teardown_uses_the_config_profile_container_name() {
    let path = "/wt/vpn-profile";
    let work = thegn_core::sandbox::container_name_for_path_with_profile(
        std::path::Path::new(path),
        Some("work"),
    );
    assert_eq!(vpn_teardown_container_name(path, "work"), work);
    assert_eq!(vpn_teardown_container_name(path, " work "), work);
    assert_ne!(
        vpn_teardown_container_name(path, "work"),
        thegn_core::sandbox::container_name_for_path_with_profile(std::path::Path::new(path), None,)
    );
}

#[test]
fn drifted_sidecar_is_refused_and_not_rolled_back() {
    let mut spec = vpn_spec(VpnOnError::Fail);
    let mut provider = fake(false);
    provider.up_drift = true;
    let calls = provider.calls.clone();
    let sidecar = thegn_core::sandbox::vpn_sidecar_name(&spec.name);
    let rt = OciRuntime::new(vec!["unused-runtime".into()]);

    let result = attach_vpn_with(&mut spec, &provider, &rt, record_removal(&calls));

    assert!(result.is_err());
    assert_eq!(*calls.ups.lock().unwrap(), vec![sidecar]);
    assert!(result.as_ref().err().is_some_and(|error| {
        let message = error.to_string();
        message.starts_with("vpn: sidecar ") && message.contains("different tunnel configuration")
    }));
    assert!(calls.downs.lock().unwrap().is_empty());
    assert!(calls.removals.lock().unwrap().is_empty());
}
