//! Per-installation signing key for host-parity Nix closure pushes (THE-427).

use anyhow::{Context, anyhow};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) struct InstallKey {
    pub(crate) secret: PathBuf,
    pub(crate) public: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InstallKeyStatus {
    Missing,
    Present { name: String },
    Invalid(String),
}

impl InstallKeyStatus {
    pub(crate) fn state(&self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Present { .. } => "present",
            Self::Invalid(_) => "invalid",
        }
    }

    pub(crate) fn name(&self) -> Option<&str> {
        match self {
            Self::Present { name } => Some(name),
            Self::Missing | Self::Invalid(_) => None,
        }
    }
}

pub(crate) const HOST_CACHE_SCOPE: &str = "installation-signed paths (no per-worktree manifest)";
pub(crate) const HOST_CACHE_SHARING_SCOPE: &str = "provider store and checkpoints";

/// Facts from the provider's pure environment plan that affect the host cache
/// signing boundary. `require_sigs` follows the same `host_cache_url` gate as
/// the `PlanOpts` assembled for provider provisioning; it is not a live Nix
/// probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HostCachePlanFacts {
    pub(crate) host_cache: bool,
    pub(crate) effective: bool,
    pub(crate) require_sigs: bool,
}

pub(crate) fn host_cache_plan_facts(
    host_cache: bool,
    bridge_present: bool,
    provider_supported: bool,
) -> HostCachePlanFacts {
    let effective = host_cache && bridge_present && provider_supported;
    HostCachePlanFacts {
        host_cache,
        effective,
        require_sigs: effective,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CacheSigningReport<'a> {
    pub(crate) signer: Option<&'a str>,
    pub(crate) signer_state: &'static str,
    pub(crate) scope: &'static str,
    pub(crate) closure_scope: &'static str,
    pub(crate) sharing_scope: &'static str,
    pub(crate) verification: &'static str,
    pub(crate) admission_state: &'static str,
    pub(crate) selected_store: &'static str,
    pub(crate) require_sigs: bool,
    pub(crate) require_sigs_explicit: bool,
}

/// Project installation-key state and pure provider-plan facts into doctor
/// fields. The disabled path deliberately reports no signer scope or signature
/// requirement, while an enabled cache remains signed-only and fail-closed.
pub(crate) fn cache_signing_report<'a>(
    status: &'a InstallKeyStatus,
    plan: HostCachePlanFacts,
) -> CacheSigningReport<'a> {
    CacheSigningReport {
        signer: if plan.host_cache { status.name() } else { None },
        signer_state: if plan.host_cache {
            status.state()
        } else {
            "unused"
        },
        scope: if plan.effective {
            HOST_CACHE_SCOPE
        } else {
            "disabled"
        },
        closure_scope: if plan.effective {
            HOST_CACHE_SCOPE
        } else {
            "disabled"
        },
        sharing_scope: if plan.effective {
            HOST_CACHE_SHARING_SCOPE
        } else {
            "disabled"
        },
        verification: match (plan.effective, status) {
            (false, _) => "Nix signatures required by default",
            (true, InstallKeyStatus::Present { .. }) => {
                "host cache serves installation-signed paths; Nix checks trusted signatures"
            }
            (true, InstallKeyStatus::Missing) => {
                "Nix signatures required; host-cache signer not provisioned"
            }
            (true, InstallKeyStatus::Invalid(_)) => {
                "Nix signatures required; invalid host-cache signer"
            }
        },
        admission_state: if !plan.host_cache {
            "disabled"
        } else if !plan.effective {
            "unavailable"
        } else if status.name().is_some() {
            "configured and admitted"
        } else {
            "configured but not admitted"
        },
        selected_store: "provider /nix/store",
        // The plan never writes require-sigs = false: explicit when the cache is effective, Nix's default otherwise.
        require_sigs: true,
        require_sigs_explicit: plan.host_cache && plan.require_sigs,
    }
}

pub(crate) fn ensure_install_key() -> anyhow::Result<InstallKey> {
    let config = thegn_core::config::Config::path();
    let dir = config
        .parent()
        .map(|parent| parent.join("nix-signing"))
        .context("config path has no parent for Nix signing key")?;
    load_or_create_in(&dir, generate_key, convert_secret_to_public)
}

pub(crate) fn install_key_status() -> InstallKeyStatus {
    let config = thegn_core::config::Config::path();
    let Some(parent) = config.parent() else {
        return InstallKeyStatus::Invalid(
            "config path has no parent for Nix signing key".to_string(),
        );
    };
    install_key_status_in(&parent.join("nix-signing"))
}

pub(crate) fn install_key_status_in(dir: &Path) -> InstallKeyStatus {
    let metadata = match std::fs::symlink_metadata(dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return InstallKeyStatus::Missing;
        }
        Err(error) => {
            return InstallKeyStatus::Invalid(format!("cannot inspect {}: {error}", dir.display()));
        }
    };
    if let Err(reason) = validate_signing_directory(
        &metadata,
        thegn_core::fsperm::owned_by_current_user(&metadata),
    ) {
        return InstallKeyStatus::Invalid(reason.to_string());
    }
    let _lock = match lock_install_key(dir) {
        Ok(lock) => lock,
        Err(error) => {
            return InstallKeyStatus::Invalid(format!("cannot lock signing key: {error}"));
        }
    };
    install_key_status_in_with_owner_check(dir, thegn_core::fsperm::owned_by_current_user)
}

fn install_key_status_in_with_owner_check(
    dir: &Path,
    owner_check: impl FnOnce(&std::fs::Metadata) -> bool,
) -> InstallKeyStatus {
    let metadata = match std::fs::symlink_metadata(dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return InstallKeyStatus::Missing;
        }
        Err(error) => {
            return InstallKeyStatus::Invalid(format!("cannot inspect {}: {error}", dir.display()));
        }
    };
    if let Err(reason) = validate_signing_directory(&metadata, owner_check(&metadata)) {
        return InstallKeyStatus::Invalid(reason.to_string());
    }

    let secret = dir.join("secret-key");
    let public = dir.join("public-key");
    match (
        std::fs::symlink_metadata(&secret).is_ok(),
        std::fs::symlink_metadata(&public).is_ok(),
    ) {
        (false, false) => InstallKeyStatus::Missing,
        (true, true) => match load_pair(&secret, &public) {
            Ok(key) => match install_key_name(&key) {
                Some(name) => InstallKeyStatus::Present { name },
                None => InstallKeyStatus::Invalid("public key has no thegn key name".to_string()),
            },
            Err(error) => InstallKeyStatus::Invalid(format!("{error:#}")),
        },
        (true, false) => match load_secret(&secret) {
            Ok(line) => match key_name(&line) {
                Some(name) => InstallKeyStatus::Present {
                    name: name.to_string(),
                },
                None => InstallKeyStatus::Invalid("secret key has no thegn key name".to_string()),
            },
            Err(error) => InstallKeyStatus::Invalid(format!("{error:#}")),
        },
        (false, true) => InstallKeyStatus::Invalid(
            "public key without its secret (generation stopped after publishing the public half; the next host-cache provision replaces the incomplete pair)".to_string(),
        ),
    }
}

fn validate_signing_directory(
    metadata: &std::fs::Metadata,
    owned_by_current_user: bool,
) -> Result<(), &'static str> {
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("signing directory is not a real directory");
    }
    if !owned_by_current_user {
        return Err("signing directory is owned by another user");
    }
    Ok(())
}

fn load_or_create_in(
    dir: &Path,
    mut generator: impl FnMut() -> anyhow::Result<(String, String)>,
    converter: impl Fn(&str) -> anyhow::Result<String>,
) -> anyhow::Result<InstallKey> {
    thegn_core::fsperm::ensure_private_dir(dir)
        .with_context(|| format!("prepare private Nix signing directory {}", dir.display()))?;
    let _lock = lock_install_key(dir)?;
    load_or_create_locked(dir, &mut generator, converter)
}

fn lock_install_key(dir: &Path) -> anyhow::Result<std::fs::File> {
    let path = dir.join("install.lock");
    let file = match thegn_core::fsperm::create_owner_only_exclusive(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            thegn_core::fsperm::open_regular_file_nofollow(&path)
                .with_context(|| format!("open Nix signing lock {}", path.display()))?
        }
        Err(error) => return Err(error).context("create Nix signing lock"),
    };
    let metadata = file.metadata().context("inspect Nix signing lock")?;
    anyhow::ensure!(
        thegn_core::fsperm::owned_by_current_user(&metadata),
        "Nix signing lock is not owned by the current user"
    );
    thegn_core::fsperm::ensure_single_link_regular_file(&metadata)
        .context("Nix signing lock has multiple hardlinks")?;
    file.lock().context("lock Nix signing key installation")?;
    Ok(file)
}

fn load_or_create_locked(
    dir: &Path,
    generator: &mut impl FnMut() -> anyhow::Result<(String, String)>,
    converter: impl Fn(&str) -> anyhow::Result<String>,
) -> anyhow::Result<InstallKey> {
    let secret = dir.join("secret-key");
    let public = dir.join("public-key");
    if secret.exists() {
        // The public half is derived data: an unreadable one (a crash while an
        // earlier restore was writing it) is rebuilt from the secret.
        if public.exists() && !public_key_is_damaged(&public)? {
            return load_pair(&secret, &public);
        }
        let key = load_secret(&secret)?;
        let public_line = converter(&key)?;
        validate_pair(&key, &public_line)?;
        thegn_core::fsperm::write_owner_only_atomic(&public, public_line.as_bytes())
            .with_context(|| format!("restore Nix signing public key {}", public.display()))?;
        return load_pair(&secret, &public);
    }
    if public.exists() {
        // A prior attempt may have stopped after publishing the public key,
        // possibly before its bytes were written (an empty or truncated
        // file). Refuse links and non-regular files, but replace any regular
        // leftover whatever its content with the pair produced below: it has
        // no secret, so it can never be loaded. The directory is private and
        // owner-validated above.
        let _existing_public = thegn_core::fsperm::open_regular_file_nofollow(&public)
            .with_context(|| {
                format!(
                    "open incomplete Nix signing public key {}",
                    public.display()
                )
            })?;
        std::fs::remove_file(&public).with_context(|| {
            format!(
                "remove incomplete Nix signing public key {}",
                public.display()
            )
        })?;
    }

    let (secret_line, public_line) = generator()?;
    validate_pair(&secret_line, &public_line)?;

    match thegn_core::fsperm::write_owner_only_new(&public, public_line.as_bytes()) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return load_pair(&secret, &public);
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("write Nix signing public key {}", public.display()));
        }
    }
    write_secret_atomic(&secret, secret_line.as_bytes())?;
    load_pair(&secret, &public)
}

fn write_secret_atomic(secret: &Path, contents: &[u8]) -> anyhow::Result<()> {
    let mut random = [0_u8; 8];
    getrandom::fill(&mut random).context("generate temporary Nix signing key name")?;
    let suffix = random
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let temporary =
        secret.with_file_name(format!("secret-key.tmp-{}-{suffix}", std::process::id()));
    let mut file =
        thegn_core::fsperm::create_owner_only_exclusive(&temporary).with_context(|| {
            format!(
                "create temporary Nix signing secret {}",
                temporary.display()
            )
        })?;
    if let Err(error) =
        std::io::Write::write_all(&mut file, contents).and_then(|()| file.sync_all())
    {
        std::fs::remove_file(&temporary).with_context(|| {
            format!(
                "remove incomplete temporary Nix signing secret {}",
                temporary.display()
            )
        })?;
        return Err(error).with_context(|| {
            format!("write temporary Nix signing secret {}", temporary.display())
        });
    }
    std::fs::rename(&temporary, secret)
        .with_context(|| format!("atomically install Nix signing secret {}", secret.display()))
}

fn validate_pair(secret: &str, public: &str) -> anyhow::Result<()> {
    if parse_public_key(secret).is_none() {
        return Err(anyhow!("Nix generated a malformed secret signing key"));
    }
    if parse_public_key(public).is_none() {
        return Err(anyhow!("Nix generated a malformed public signing key"));
    }
    if key_name(secret) != key_name(public) {
        return Err(anyhow!("Nix generated signing keys with different names"));
    }
    Ok(())
}

fn load_secret(secret: &Path) -> anyhow::Result<String> {
    let mut file = thegn_core::fsperm::open_regular_file_nofollow(secret)
        .with_context(|| format!("open Nix signing secret {}", secret.display()))?;
    let metadata = file.metadata()?;
    if !thegn_core::fsperm::owned_by_current_user(&metadata) {
        return Err(anyhow!(
            "Nix signing secret is not owned by the current user"
        ));
    }
    thegn_core::fsperm::ensure_single_link_regular_file(&metadata)
        .context("Nix signing secret has multiple hardlinks")?;
    if thegn_core::fsperm::mode_bits(secret)?.is_some_and(|mode| mode & 0o077 != 0) {
        return Err(anyhow!("Nix signing secret is group- or other-readable"));
    }
    let mut secret_line = String::new();
    file.read_to_string(&mut secret_line)?;
    let secret_line = secret_line.trim_end_matches(['\r', '\n']);
    if parse_public_key(secret_line).is_none() {
        return Err(anyhow!("Nix signing secret has an invalid key line"));
    }
    Ok(secret_line.to_string())
}

/// Whether the regular file at `public` holds no public key line at all.
/// Links and non-regular files are errors, so they are never replaced.
fn public_key_is_damaged(public: &Path) -> anyhow::Result<bool> {
    let mut contents = Vec::new();
    thegn_core::fsperm::open_regular_file_nofollow(public)
        .and_then(|mut file| file.read_to_end(&mut contents))
        .with_context(|| format!("read Nix signing public key {}", public.display()))?;
    Ok(std::str::from_utf8(&contents)
        .ok()
        .and_then(|line| parse_public_key(line.trim_end_matches(['\r', '\n'])))
        .is_none())
}

fn load_public(public: &Path) -> anyhow::Result<String> {
    let mut file = thegn_core::fsperm::open_regular_file_nofollow(public)
        .with_context(|| format!("open Nix signing public key {}", public.display()))?;
    let mut public_line = String::new();
    file.read_to_string(&mut public_line)?;
    let public_line = public_line.trim_end_matches(['\r', '\n']);
    if parse_public_key(public_line).is_none() {
        return Err(anyhow!("Nix signing public key has an invalid key line"));
    }
    Ok(public_line.to_string())
}

fn load_pair(secret: &Path, public: &Path) -> anyhow::Result<InstallKey> {
    let secret_line = load_secret(secret)?;
    let public_line = load_public(public)?;
    if key_name(&secret_line) != key_name(&public_line) {
        return Err(anyhow!(
            "Nix signing secret and public keys do not share a key name"
        ));
    }
    Ok(InstallKey {
        secret: secret.to_path_buf(),
        public: public_line,
    })
}

fn generate_key() -> anyhow::Result<(String, String)> {
    generate_key_with_deadline(Command::new("nix"), std::time::Duration::from_secs(5))
}

pub(crate) fn generate_key_with_deadline(
    mut command: Command,
    deadline: std::time::Duration,
) -> anyhow::Result<(String, String)> {
    let mut random = [0_u8; 8];
    getrandom::fill(&mut random).context("generate Nix signing key name")?;
    let suffix = random
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let name = format!("thegn-{suffix}-1");
    command.args([
        "--extra-experimental-features",
        "nix-command",
        "key",
        "generate-secret",
        "--key-name",
        &name,
    ]);
    let output = crate::bounded_git_probe::capture_capability(command, deadline, 16 * 1024)
        .context("run nix key generate-secret")?;
    if !output.status.success() {
        return Err(anyhow!(
            "nix key generate-secret failed: {}",
            stderr_tail(&output.stderr)
        ));
    }
    let secret = String::from_utf8(output.stdout).context("Nix secret key output is not UTF-8")?;
    let public = convert_secret_to_public_with_deadline(Command::new("nix"), &secret, deadline)?;
    Ok((secret.trim().to_string(), public.trim().to_string()))
}

fn convert_secret_to_public(secret: &str) -> anyhow::Result<String> {
    convert_secret_to_public_with_deadline(
        Command::new("nix"),
        secret,
        std::time::Duration::from_secs(5),
    )
}

pub(crate) fn convert_secret_to_public_with_deadline(
    mut command: Command,
    secret: &str,
    deadline: std::time::Duration,
) -> anyhow::Result<String> {
    command.args([
        "--extra-experimental-features",
        "nix-command",
        "key",
        "convert-secret-to-public",
    ]);
    let output = crate::bounded_git_probe::capture_capability_with_input(
        command,
        Some(secret.to_string()),
        deadline,
        16 * 1024,
    )
    .context("run nix key convert-secret-to-public")?;
    if !output.status.success() {
        return Err(anyhow!(
            "nix key convert-secret-to-public failed: {}",
            stderr_tail(&output.stderr)
        ));
    }
    String::from_utf8(output.stdout).context("Nix public key output is not UTF-8")
}

fn stderr_tail(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    text.lines()
        .rev()
        .take(6)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn sign_argv(secret: &Path, roots: &[String]) -> Vec<String> {
    let mut argv = vec![
        "--extra-experimental-features".into(),
        "nix-command".into(),
        "store".into(),
        "sign".into(),
        "--key-file".into(),
        secret.to_string_lossy().into_owned(),
        "--recursive".into(),
    ];
    argv.extend(roots.iter().cloned());
    argv
}

fn trusted_key_conf_line(public: &str) -> String {
    format!("extra-trusted-public-keys = {public}")
}

/// Append the trust line to the sandbox user's nix.conf once. A file whose last
/// line has no newline gets one first; otherwise both settings would merge into
/// one corrupt line.
pub(crate) fn trust_script(public: &str) -> String {
    let line = trusted_key_conf_line(public);
    let quoted = thegn_core::util::sh_quote(&line);
    format!(
        "mkdir -p \"$HOME/.config/nix\"\nconfig=\"$HOME/.config/nix/nix.conf\"\n[ -f \"$config\" ] || : > \"$config\"\ngrep -qxF -- {quoted} \"$config\" || {{\n  [ -z \"$(tail -c 1 \"$config\")\" ] || printf '\\n' >> \"$config\"\n  printf '%s\\n' {quoted} >> \"$config\"\n}}\n"
    )
}

fn parse_public_key(line: &str) -> Option<&str> {
    let (name, key) = line.split_once(':')?;
    let suffix = key_name_suffix(name)?;
    if suffix.len() != 16
        || !suffix
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return None;
    }
    let padding = key.bytes().rev().take_while(|byte| *byte == b'=').count();
    if key.is_empty()
        || !key.len().is_multiple_of(4)
        || padding > 2
        || !key[..key.len().saturating_sub(padding)]
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
    {
        return None;
    }
    Some(key)
}

fn key_name(line: &str) -> Option<&str> {
    let (name, _) = line.split_once(':')?;
    key_name_suffix(name).map(|_| name)
}

pub(crate) fn install_key_name(key: &InstallKey) -> Option<String> {
    key_name(&key.public).map(str::to_owned)
}

fn key_name_suffix(name: &str) -> Option<&str> {
    name.strip_prefix("thegn-")?.strip_suffix("-1")
}

#[cfg(test)]
mod tests {
    use super::{
        HostCachePlanFacts, InstallKey, InstallKeyStatus, cache_signing_report, install_key_name,
        install_key_status_in, install_key_status_in_with_owner_check, load_or_create_in,
        parse_public_key, sign_argv, trust_script, trusted_key_conf_line,
    };
    use std::path::Path;

    const SECRET: &str = "thegn-0123456789abcdef-1:c2VjcmV0";
    const PUBLIC: &str = "thegn-0123456789abcdef-1:cHVibGlj";

    #[test]
    fn cache_signing_report_covers_each_key_state_and_plan_switch() {
        let present = InstallKeyStatus::Present {
            name: "thegn-0123456789abcdef-1".to_string(),
        };
        let statuses = [
            present,
            InstallKeyStatus::Missing,
            InstallKeyStatus::Invalid("bad key".to_string()),
        ];
        for host_cache in [false, true] {
            let plan = HostCachePlanFacts {
                host_cache,
                effective: host_cache,
                require_sigs: host_cache,
            };
            for status in &statuses {
                let report = cache_signing_report(status, plan);
                assert_eq!(
                    report.scope,
                    if host_cache {
                        super::HOST_CACHE_SCOPE
                    } else {
                        "disabled"
                    }
                );
                assert!(report.require_sigs);
                assert_eq!(report.require_sigs_explicit, host_cache);
                assert_eq!(
                    report.signer_state,
                    if host_cache { status.state() } else { "unused" }
                );
                assert_eq!(report.signer, if host_cache { status.name() } else { None });
            }
        }
    }

    #[test]
    fn install_key_name_is_the_public_key_prefix() {
        let key = InstallKey {
            secret: Path::new("/private/secret-key").to_path_buf(),
            public: PUBLIC.to_string(),
        };
        assert_eq!(
            install_key_name(&key).as_deref(),
            Some("thegn-0123456789abcdef-1")
        );
    }

    fn private_dir(path: &Path) {
        thegn_core::fsperm::ensure_private_dir(path).unwrap();
    }

    fn write_pair(dir: &Path) {
        private_dir(dir);
        thegn_core::fsperm::write_owner_only_new(&dir.join("secret-key"), SECRET.as_bytes())
            .unwrap();
        thegn_core::fsperm::write_owner_only_new(&dir.join("public-key"), PUBLIC.as_bytes())
            .unwrap();
    }

    #[test]
    fn install_key_status_never_creates_the_signing_directory() {
        let state = thegn_core::testenv::IsolatedState::new();
        let dir = state.root().join("keys");
        assert_eq!(install_key_status_in(&dir), InstallKeyStatus::Missing);
        assert!(!dir.exists());
    }

    #[test]
    fn install_key_status_rejects_a_signing_directory_owned_by_another_user() {
        let state = thegn_core::testenv::IsolatedState::new();
        let dir = state.root().join("keys");
        write_pair(&dir);

        assert_eq!(
            install_key_status_in_with_owner_check(&dir, |_| false),
            InstallKeyStatus::Invalid("signing directory is owned by another user".to_string())
        );
    }

    #[test]
    fn install_key_status_names_an_existing_pair() {
        let state = thegn_core::testenv::IsolatedState::new();
        let dir = state.root().join("keys");
        write_pair(&dir);
        assert_eq!(
            install_key_status_in(&dir),
            InstallKeyStatus::Present {
                name: "thegn-0123456789abcdef-1".to_string()
            }
        );
    }

    #[test]
    fn install_key_status_names_a_secret_without_its_public_key_and_writes_nothing() {
        let state = thegn_core::testenv::IsolatedState::new();
        let dir = state.root().join("keys");
        private_dir(&dir);
        thegn_core::fsperm::write_owner_only_new(&dir.join("secret-key"), SECRET.as_bytes())
            .unwrap();
        assert_eq!(
            install_key_status_in(&dir),
            InstallKeyStatus::Present {
                name: "thegn-0123456789abcdef-1".to_string()
            }
        );
        assert!(!dir.join("public-key").exists());
    }

    #[test]
    fn install_key_status_reports_broken_keys_as_invalid() {
        let state = thegn_core::testenv::IsolatedState::new();
        let dir = state.root().join("keys");
        private_dir(&dir);
        thegn_core::fsperm::write_owner_only_new(&dir.join("public-key"), PUBLIC.as_bytes())
            .unwrap();
        match install_key_status_in(&dir) {
            InstallKeyStatus::Invalid(reason) => assert!(!reason.contains("cHVibGlj")),
            status => panic!("expected invalid signing key, got {status:?}"),
        }

        std::fs::remove_file(dir.join("public-key")).unwrap();
        write_pair(&dir);
        let secret = dir.join("secret-key");
        if cfg!(unix) {
            #[expect(
                clippy::disallowed_methods,
                reason = "make the secret fixture group-readable"
            )]
            fn chmod_group_readable(path: &Path) {
                let status = std::process::Command::new("chmod")
                    .arg("0640")
                    .arg(path)
                    .status()
                    .unwrap();
                assert!(status.success());
            }
            chmod_group_readable(&secret);
            match install_key_status_in(&dir) {
                InstallKeyStatus::Invalid(reason) => {
                    assert!(reason.contains("group- or other-readable"));
                    assert!(!reason.contains("c2VjcmV0"));
                }
                status => panic!("expected invalid signing key, got {status:?}"),
            }
        }
    }

    #[test]
    fn sign_argv_signs_recursively_with_the_key_file() {
        assert_eq!(
            sign_argv(
                Path::new("/private/secret-key"),
                &["/nix/store/a-foo".into()]
            ),
            vec![
                "--extra-experimental-features".to_string(),
                "nix-command".to_string(),
                "store".to_string(),
                "sign".to_string(),
                "--key-file".to_string(),
                "/private/secret-key".to_string(),
                "--recursive".to_string(),
                "/nix/store/a-foo".to_string(),
            ]
        );
    }

    #[test]
    fn trust_script_appends_the_key_once() {
        #[expect(
            clippy::disallowed_methods,
            reason = "exercise the generated shell trust script"
        )]
        fn run(script: &str) {
            let output = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let state = thegn_core::testenv::IsolatedState::new();
        let script = trust_script(PUBLIC);
        run(&script);
        run(&script);
        let contents = std::fs::read_to_string(state.root().join(".config/nix/nix.conf")).unwrap();
        assert_eq!(contents.lines().count(), 1);
        assert_eq!(contents.trim(), trusted_key_conf_line(PUBLIC));

        // Regression: an existing last line without a newline (a hand-written
        // or partially written nix.conf) must not absorb the trust line.
        let config = state.root().join(".config/nix/nix.conf");
        std::fs::write(&config, "experimental-features = nix-command").unwrap();
        run(&script);
        run(&script);
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            format!(
                "experimental-features = nix-command\n{}\n",
                trusted_key_conf_line(PUBLIC)
            )
        );
    }

    #[test]
    fn parse_public_key_rejects_malformed_lines() {
        for line in [
            "other-0123456789abcdef-1:cHVibGlj",
            "thegn-0123456789abcde-1:cHVibGlj",
            "thegn-0123456789abcdeg-1:cHVibGlj",
            "thegn-0123456789abcdef-2:cHVibGlj",
            "thegn-0123456789abcdef-1:",
            "thegn-0123456789abcdef-1:not base64",
            "thegn-0123456789abcdef-1:cHVibGlj:extra",
        ] {
            assert!(parse_public_key(line).is_none(), "accepted {line}");
        }
        assert_eq!(parse_public_key(PUBLIC), Some("cHVibGlj"));
    }

    #[test]
    fn existing_key_files_are_reused() {
        let state = thegn_core::testenv::IsolatedState::new();
        let dir = state.root().join("keys");
        write_pair(&dir);
        let actual = load_or_create_in(
            &dir,
            || panic!("existing key must be reused"),
            |_| panic!("existing public key must be reused"),
        )
        .unwrap();
        assert_eq!(actual.secret, dir.join("secret-key"));
        assert_eq!(actual.public, PUBLIC);
    }

    #[test]
    fn symlinked_secret_is_refused() {
        let state = thegn_core::testenv::IsolatedState::new();
        let dir = state.root().join("keys");
        write_pair(&dir);
        let secret = dir.join("secret-key");
        std::fs::remove_file(&secret).unwrap();
        let target = state.root().join("outside-secret");
        std::fs::write(&target, SECRET).unwrap();
        if cfg!(unix) {
            #[expect(
                clippy::disallowed_methods,
                reason = "create the symlink fixture with the platform tool"
            )]
            fn make_symlink(target: &Path, link: &Path) {
                let status = std::process::Command::new("ln")
                    .arg("-s")
                    .arg(target)
                    .arg(link)
                    .status()
                    .unwrap();
                assert!(status.success());
            }
            make_symlink(&target, &secret);
            assert!(
                load_or_create_in(
                    &dir,
                    || Ok((SECRET.into(), PUBLIC.into())),
                    |_| Ok(PUBLIC.into()),
                )
                .is_err()
            );
        }
    }

    #[test]
    fn group_readable_secret_is_refused() {
        let state = thegn_core::testenv::IsolatedState::new();
        let dir = state.root().join("keys");
        write_pair(&dir);
        let secret = dir.join("secret-key");
        if cfg!(unix) {
            #[expect(
                clippy::disallowed_methods,
                reason = "make the secret fixture group-readable"
            )]
            fn chmod_group_readable(path: &Path) {
                let status = std::process::Command::new("chmod")
                    .arg("0640")
                    .arg(path)
                    .status()
                    .unwrap();
                assert!(status.success());
            }
            chmod_group_readable(&secret);
            assert!(
                load_or_create_in(
                    &dir,
                    || Ok((SECRET.into(), PUBLIC.into())),
                    |_| Ok(PUBLIC.into()),
                )
                .is_err()
            );
        }
    }

    #[test]
    fn missing_key_is_generated_once_and_kept() {
        let state = thegn_core::testenv::IsolatedState::new();
        let dir = state.root().join("keys");
        let mut calls = 0;
        let first = load_or_create_in(
            &dir,
            || {
                calls += 1;
                Ok((SECRET.into(), PUBLIC.into()))
            },
            |_| Ok(PUBLIC.into()),
        )
        .unwrap();
        let second = load_or_create_in(
            &dir,
            || {
                calls += 1;
                Ok((SECRET.into(), PUBLIC.into()))
            },
            |_| Ok(PUBLIC.into()),
        )
        .unwrap();
        assert_eq!(calls, 1);
        assert_eq!(first.secret, second.secret);
        assert_eq!(first.public, second.public);
    }

    #[test]
    fn concurrent_key_creation_serializes_pair_inspection_and_publication() {
        let state = thegn_core::testenv::IsolatedState::new();
        let dir = state.root().join("keys");
        let first_dir = dir.clone();
        let (first_started_tx, first_started_rx) = std::sync::mpsc::channel();
        let (release_first_tx, release_first_rx) = std::sync::mpsc::channel();
        let first = std::thread::spawn(move || {
            load_or_create_in(
                &first_dir,
                || {
                    first_started_tx.send(()).unwrap();
                    release_first_rx.recv().unwrap();
                    Ok((SECRET.into(), PUBLIC.into()))
                },
                |_| Ok(PUBLIC.into()),
            )
        });
        first_started_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();

        let second_dir = dir.clone();
        let (second_thread_started_tx, second_thread_started_rx) = std::sync::mpsc::channel();
        let (second_generated_tx, second_generated_rx) = std::sync::mpsc::channel();
        let second = std::thread::spawn(move || {
            second_thread_started_tx.send(()).unwrap();
            load_or_create_in(
                &second_dir,
                || {
                    second_generated_tx.send(()).unwrap();
                    Ok((
                        "thegn-fedcba9876543210-1:c2VjcmV0".into(),
                        "thegn-fedcba9876543210-1:cHVibGlj".into(),
                    ))
                },
                |_| Ok(PUBLIC.into()),
            )
        });
        second_thread_started_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        let second_generated_early = second_generated_rx
            .recv_timeout(std::time::Duration::from_millis(50))
            .is_ok();
        release_first_tx.send(()).unwrap();
        let first_key = first.join().unwrap().unwrap();
        let second_key = second.join().unwrap().unwrap();

        assert!(
            !second_generated_early,
            "second generator passed the key lock"
        );
        assert_eq!(first_key.public, second_key.public);
        assert_eq!(
            std::fs::read_to_string(dir.join("secret-key")).unwrap(),
            SECRET
        );
    }

    /// Regression: an empty `public-key` left by a crash between its creation
    /// and its write (with no secret) used to fail every later provision.
    #[test]
    fn truncated_public_key_without_secret_is_replaced() {
        let state = thegn_core::testenv::IsolatedState::new();
        let dir = state.root().join("keys");
        private_dir(&dir);
        thegn_core::fsperm::write_owner_only_new(&dir.join("public-key"), b"").unwrap();
        let mut calls = 0;
        let actual = load_or_create_in(
            &dir,
            || {
                calls += 1;
                Ok((SECRET.into(), PUBLIC.into()))
            },
            |_| Ok(PUBLIC.into()),
        )
        .unwrap();
        assert_eq!(calls, 1);
        assert_eq!(actual.public, PUBLIC);
        assert_eq!(
            std::fs::read_to_string(dir.join("public-key")).unwrap(),
            PUBLIC
        );
    }

    /// Regression: a crash while restoring `public-key` beside a good secret
    /// left it empty or zero-filled, and every later provision failed on it.
    #[test]
    fn damaged_public_key_is_rederived_from_its_secret() {
        for damaged in [&b""[..], &[0_u8; 32][..], &[0xff_u8, 0xfe][..]] {
            let state = thegn_core::testenv::IsolatedState::new();
            let dir = state.root().join("keys");
            write_pair(&dir);
            let public = dir.join("public-key");
            std::fs::write(&public, damaged).unwrap();
            let actual = load_or_create_in(
                &dir,
                || panic!("a valid existing secret must not be regenerated"),
                |secret| {
                    assert_eq!(secret, SECRET);
                    Ok(PUBLIC.into())
                },
            )
            .unwrap();
            assert_eq!(actual.public, PUBLIC);
            assert_eq!(std::fs::read_to_string(&public).unwrap(), PUBLIC);
        }
    }

    /// Only an unreadable public half is rebuilt: one that names another key
    /// is still refused, and left as it was.
    #[test]
    fn mismatched_public_key_is_still_refused() {
        let state = thegn_core::testenv::IsolatedState::new();
        let dir = state.root().join("keys");
        write_pair(&dir);
        let other = "thegn-fedcba9876543210-1:cHVibGlj";
        std::fs::write(dir.join("public-key"), other).unwrap();
        let result = load_or_create_in(
            &dir,
            || panic!("a valid existing secret must not be regenerated"),
            |_| panic!("a readable public key must not be rederived"),
        );
        assert!(result.is_err());
        assert_eq!(
            std::fs::read_to_string(dir.join("public-key")).unwrap(),
            other
        );
    }

    #[test]
    fn missing_public_key_is_rederived_or_named() {
        let state = thegn_core::testenv::IsolatedState::new();
        let dir = state.root().join("keys");
        private_dir(&dir);
        thegn_core::fsperm::write_owner_only_new(&dir.join("secret-key"), SECRET.as_bytes())
            .unwrap();
        let actual = load_or_create_in(
            &dir,
            || panic!("a valid existing secret must not be regenerated"),
            |secret| {
                assert_eq!(secret, SECRET);
                Ok(PUBLIC.into())
            },
        )
        .unwrap();
        assert_eq!(actual.public, PUBLIC);
        assert_eq!(
            std::fs::read_to_string(dir.join("public-key")).unwrap(),
            PUBLIC
        );
    }
}
