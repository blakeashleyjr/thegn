//! Live end-to-end test against the **real** Hetzner / DigitalOcean APIs.
//! `#[ignore]` so it never runs in CI: it needs a vendor token + network and it
//! creates + destroys a throwaway instance (real cloud spend, a few pennies).
//!
//!   HCLOUD_TOKEN=…        cargo test -p thegn-svc --test vps_live -- --ignored --nocapture live_hetzner
//!   DIGITALOCEAN_TOKEN=…  cargo test -p thegn-svc --test vps_live -- --ignored --nocapture live_digitalocean
//! Add THEGN_VPS_LIVE_EVIDENCE=/path/to/evidence.jsonl and a safe
//! THEGN_VPS_LIVE_ACCOUNT_LABEL to retain a private, credential-free record.
//!
//! This is the ground-truth check the replay mocks (`vps_mock`, `vps_do_mock`)
//! are modeled on. It drives the FULL path the worktree-open lifecycle uses:
//! create → the box boots with our injected key → sshd reachable → a command
//! runs over the ssh shim → list shows it (tag/label-scoped) → destroy → list
//! shows it gone → the ledger under $XDG_STATE/thegn/vps is clean.
#![allow(clippy::disallowed_macros)]

use std::path::Path;
use std::process::Command;
use std::{fs::OpenOptions, io::Write, time::Instant};

use thegn_svc::provider::{ProviderFiles, RemoteProvider};
use thegn_svc::vps::{VpsKind, VpsProvider, VpsSpec, controller, registry};

fn scoped_key(provider: &VpsProvider) -> registry::ScopedKey {
    let spec = provider.spec();
    let authority = match spec.kind {
        VpsKind::Hetzner => thegn_svc::vps::hetzner::DEFAULT_API_BASE,
        VpsKind::DigitalOcean => thegn_svc::vps::digitalocean::DEFAULT_API_BASE,
    };
    registry::ScopedKey::new(
        spec.kind.as_str(),
        &thegn_svc::provider::authority_key(authority).unwrap(),
        &provider.account().unwrap(),
        &controller::controller_id().unwrap(),
        &spec.name,
    )
    .unwrap()
}

#[derive(serde::Serialize)]
struct LifecycleEvidence<'a> {
    schema_version: u8,
    provider: &'a str,
    account_label: &'a str,
    region: &'a str,
    size: &'a str,
    image: &'a str,
    thegn_version: &'static str,
    verified_at_unix_secs: u64,
    create_ms: u128,
    teardown_ms: u128,
    lifecycle_ms: u128,
    outcome: &'static str,
}

/// Append one credential-free JSONL record when the operator opts in. The
/// label is restricted to a short identifier and checked against the active
/// provider token. Create the file privately on Unix.
fn retain_evidence(evidence: &LifecycleEvidence<'_>) -> anyhow::Result<()> {
    let Ok(path) = std::env::var("THEGN_VPS_LIVE_EVIDENCE") else {
        return Ok(());
    };
    retain_evidence_to(Path::new(&path), evidence)
}

fn validate_account_label(label: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        label.len() <= 64
            && !label.is_empty()
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
        "THEGN_VPS_LIVE_ACCOUNT_LABEL must be a 1–64 character identifier (letters, digits, '.', '_' or '-')"
    );
    Ok(())
}

fn validate_account_label_for_token(label: &str, token: &str) -> anyhow::Result<()> {
    validate_account_label(label)?;
    anyhow::ensure!(
        !token.is_empty() && !label.contains(token),
        "THEGN_VPS_LIVE_ACCOUNT_LABEL must not contain the provider token"
    );
    Ok(())
}

fn retain_evidence_to(path: &Path, evidence: &LifecycleEvidence<'_>) -> anyhow::Result<()> {
    validate_account_label(evidence.account_label)?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    if let Some(parent) = parent {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    serde_json::to_writer(&mut file, evidence)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    #[cfg(unix)]
    std::fs::File::open(parent.unwrap_or_else(|| Path::new(".")))?.sync_all()?;
    eprintln!("live lifecycle evidence appended (credential-free fields only)");
    Ok(())
}

fn effective_shape(kind: VpsKind) -> (&'static str, &'static str, &'static str) {
    match kind {
        VpsKind::Hetzner => (
            thegn_svc::vps::hetzner::DEFAULT_LOCATION,
            thegn_svc::vps::hetzner::DEFAULT_SERVER_TYPE,
            thegn_svc::vps::hetzner::DEFAULT_IMAGE,
        ),
        VpsKind::DigitalOcean => (
            thegn_svc::vps::digitalocean::DEFAULT_REGION,
            thegn_svc::vps::digitalocean::DEFAULT_SIZE,
            thegn_svc::vps::digitalocean::DEFAULT_IMAGE,
        ),
    }
}

/// Generate an ephemeral ed25519 keypair in `dir`; return `(key_path, pubkey)`.
fn ephemeral_key(dir: &Path) -> (std::path::PathBuf, String) {
    let key = dir.join("id_ed25519");
    let out = Command::new("ssh-keygen")
        .args(["-t", "ed25519", "-N", "", "-C", "thegn-live-test", "-f"])
        .arg(&key)
        .output()
        .expect("ssh-keygen");
    assert!(out.status.success(), "ssh-keygen failed: {out:?}");
    let pubkey = std::fs::read_to_string(key.with_extension("pub"))
        .expect("read pubkey")
        .trim()
        .to_string();
    (key, pubkey)
}

fn run_lifecycle(kind: VpsKind, token_env: &str) {
    let Ok(token) = std::env::var(token_env) else {
        eprintln!("{token_env} unset — skipping {kind:?} live test");
        return;
    };
    if std::env::var_os("THEGN_VPS_LIVE_EVIDENCE").is_some() {
        let account_label = std::env::var("THEGN_VPS_LIVE_ACCOUNT_LABEL")
            .expect("THEGN_VPS_LIVE_ACCOUNT_LABEL is required when evidence output is enabled");
        validate_account_label_for_token(&account_label, &token)
            .expect("invalid live evidence account label");
    }
    // Isolate the registry so the test never touches a real thegn state dir.
    let tmp = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("THEGN_DIR", tmp.path()) };

    let (key_path, pubkey) = ephemeral_key(tmp.path());
    let name = format!("tg-live-{}-{}", kind.as_str(), std::process::id());
    let spec = VpsSpec {
        kind,
        api_base: String::new(),
        token,
        name: name.clone(),
        region: String::new(),
        size: String::new(),
        image: String::new(),
        max_instances: 3,
        max_lifetime_secs: 0,
        key_path,
        pubkey,
        skip_ready_wait: false,
    };
    let prov = VpsProvider::new(spec).with_credential_ref(token_env);
    let key = scoped_key(&prov);
    let rt = tokio::runtime::Runtime::new().unwrap();

    rt.block_on(async {
        // From here on the instance MUST be destroyed — success or failure.
        eprintln!("[{name}] creating (this boots a real VM + waits for sshd)…");
        let lifecycle_started = Instant::now();
        let create_started = Instant::now();
        let created = prov.create().await;
        let create_ms = create_started.elapsed().as_millis();
        // Always attempt teardown, even if a later assertion fails.
        let result = async {
            let _handle = created?;
            eprintln!("[{name}] created");

            // The ledger is finalized to `ready` with the vendor id + IP.
            let rec = registry::read_scoped_at(&registry::dir(), &key)?
                .ok_or_else(|| anyhow::anyhow!("scoped ledger record missing after create"))?
                .record;
            anyhow::ensure!(
                rec.state == "ready",
                "ledger was not finalized: state={}",
                rec.state
            );
            anyhow::ensure!(!rec.instance_id.is_empty(), "vendor id was not recorded");
            anyhow::ensure!(!rec.ip.is_empty(), "public IP was not recorded");
            eprintln!("[{name}] ledger finalized (provider id and IP recorded; values withheld)");

            // list() is server-side scoped to thegn-managed instances.
            let names = prov.list().await?;
            anyhow::ensure!(
                names.contains(&name),
                "provider list does not contain {name}: {names:?}"
            );

            // The real proof: run a command over the ssh shim (our injected key).
            let (code, out) = prov
                .run_exec(&name, &["echo".into(), "tg-live-ok".into()], None, &[])
                .await?;
            anyhow::ensure!(code == 0, "remote echo exited {code}; out={out}");
            anyhow::ensure!(out.contains("tg-live-ok"), "remote echo output: {out}");
            eprintln!("[{name}] exec over ssh OK");

            // Exercise the provider's files capability on the same live host.
            let remote_path = format!("/tmp/thegn-live-files-{}", std::process::id());
            let payload = b"tg-live-files-ok";
            ProviderFiles::write(&prov, &name, &remote_path, payload).await?;
            let read_back = ProviderFiles::read(&prov, &name, &remote_path).await?;
            anyhow::ensure!(
                read_back == payload,
                "live ProviderFiles round trip differed"
            );
            ProviderFiles::delete(&prov, &name, &remote_path).await?;
            anyhow::ensure!(
                ProviderFiles::read(&prov, &name, &remote_path)
                    .await
                    .is_err(),
                "live ProviderFiles delete left the remote file behind"
            );
            eprintln!("[{name}] ProviderFiles write/read/delete OK");
            anyhow::Ok(())
        }
        .await;

        eprintln!("[{name}] destroying…");
        let teardown_started = Instant::now();
        // Collect every teardown observation before asserting. In particular,
        // still make the idempotent second destroy attempt if the first call or
        // its verification fails; this test creates a billable public VM and a
        // failed assertion must not be what leaves it behind.
        let first_destroy = prov.destroy(&name).await;
        let names_after_first = prov.list().await;
        let second_destroy = prov.destroy(&name).await;
        let names_after_second = prov.list().await;
        let ledger_after =
            registry::read_scoped_at(&registry::dir(), &key).expect("read scoped ledger");

        first_destroy.expect("destroy");
        second_destroy.expect("idempotent destroy");
        assert!(ledger_after.is_none(), "ledger cleared on destroy");
        let names_after_first = names_after_first.expect("list after destroy");
        assert!(
            !names_after_first.contains(&name),
            "instance remains after destroy: {names_after_first:?}"
        );
        let names_after_second = names_after_second.expect("list after idempotent destroy");
        assert!(
            !names_after_second.contains(&name),
            "instance returned after idempotent destroy: {names_after_second:?}"
        );

        result.expect("lifecycle assertions");
        let teardown_ms = teardown_started.elapsed().as_millis();
        let (region, size, image) = effective_shape(kind);
        let account_label = std::env::var("THEGN_VPS_LIVE_ACCOUNT_LABEL").unwrap_or_default();
        retain_evidence(&LifecycleEvidence {
            schema_version: 1,
            provider: kind.as_str(),
            account_label: &account_label,
            region,
            size,
            image,
            thegn_version: env!("CARGO_PKG_VERSION"),
            verified_at_unix_secs: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock before Unix epoch")
                .as_secs(),
            create_ms,
            teardown_ms,
            lifecycle_ms: lifecycle_started.elapsed().as_millis(),
            outcome: "lifecycle_verified",
        })
        .expect("retain sanitized lifecycle evidence");
        eprintln!("[{name}] ✓ full lifecycle verified");
    });
}

#[test]
#[ignore = "live: needs HCLOUD_TOKEN, network, creates a real VPS"]
fn live_hetzner_lifecycle() {
    run_lifecycle(VpsKind::Hetzner, "HCLOUD_TOKEN");
}

#[test]
#[ignore = "live: needs DIGITALOCEAN_TOKEN, network, creates a real droplet"]
fn live_digitalocean_lifecycle() {
    run_lifecycle(VpsKind::DigitalOcean, "DIGITALOCEAN_TOKEN");
}

#[cfg(test)]
mod evidence_tests {
    use super::*;

    #[test]
    fn evidence_is_credential_free_and_uses_effective_hetzner_defaults() {
        let (region, size, image) = effective_shape(VpsKind::Hetzner);
        let evidence = LifecycleEvidence {
            schema_version: 1,
            provider: "hetzner",
            account_label: "test-account",
            region,
            size,
            image,
            thegn_version: "test-version",
            verified_at_unix_secs: 1,
            create_ms: 2,
            teardown_ms: 3,
            lifecycle_ms: 5,
            outcome: "lifecycle_verified",
        };
        let encoded = serde_json::to_string(&evidence).unwrap();
        assert!(encoded.contains("\"region\":\"fsn1\""));
        assert!(encoded.contains("\"image\":\"ubuntu-24.04\""));
        assert!(!encoded.contains("HCLOUD_TOKEN"));
        assert!(!encoded.contains("secret"));
    }

    #[test]
    fn evidence_account_labels_reject_token_like_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("evidence.jsonl");
        let evidence = LifecycleEvidence {
            schema_version: 1,
            provider: "hetzner",
            account_label: "token value with spaces",
            region: "fsn1",
            size: "cx23",
            image: "ubuntu-24.04",
            thegn_version: "test-version",
            verified_at_unix_secs: 1,
            create_ms: 2,
            teardown_ms: 3,
            lifecycle_ms: 5,
            outcome: "lifecycle_verified",
        };
        assert!(validate_account_label(evidence.account_label).is_err());
        assert!(validate_account_label_for_token("secret", "secret").is_err());
        assert!(retain_evidence_to(&path, &evidence).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn evidence_is_durably_appended_as_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/evidence.jsonl");
        let evidence = LifecycleEvidence {
            schema_version: 1,
            provider: "hetzner",
            account_label: "test-account",
            region: "fsn1",
            size: "cx23",
            image: "ubuntu-24.04",
            thegn_version: "test-version",
            verified_at_unix_secs: 1,
            create_ms: 2,
            teardown_ms: 3,
            lifecycle_ms: 5,
            outcome: "lifecycle_verified",
        };
        retain_evidence_to(&path, &evidence).unwrap();
        retain_evidence_to(&path, &evidence).unwrap();
        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(contents.lines().count(), 2);
        let row: serde_json::Value =
            serde_json::from_str(contents.lines().next().unwrap()).unwrap();
        assert_eq!(row["account_label"], "test-account");
        assert_eq!(row["outcome"], "lifecycle_verified");
        assert!(!contents.contains("secret"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn evidence_refuses_symlink_targets() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.jsonl");
        std::fs::write(&target, b"leave this alone\n").unwrap();
        let link = dir.path().join("evidence.jsonl");
        symlink(&target, &link).unwrap();
        let evidence = LifecycleEvidence {
            schema_version: 1,
            provider: "hetzner",
            account_label: "test-account",
            region: "fsn1",
            size: "cx23",
            image: "ubuntu-24.04",
            thegn_version: "test-version",
            verified_at_unix_secs: 1,
            create_ms: 2,
            teardown_ms: 3,
            lifecycle_ms: 5,
            outcome: "lifecycle_verified",
        };
        assert!(retain_evidence_to(&link, &evidence).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"leave this alone\n");
    }
}
