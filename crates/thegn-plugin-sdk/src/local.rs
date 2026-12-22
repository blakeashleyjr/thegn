use anyhow::{Context, Result, bail};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// Injectable so plugins can test credentials without a desktop secret service.
/// No plaintext file fallback is provided.
pub trait CredentialStore {
    /// Loads the secret for `account`.
    ///
    /// # Errors
    ///
    /// Fails when the secret is absent or the credential store is unavailable.
    fn load(&self, account: &str) -> Result<String>;
    /// Stores `secret` for `account`, replacing any previous value.
    ///
    /// # Errors
    ///
    /// Fails when the store is unavailable or refuses the write.
    fn save(&self, account: &str, secret: &str) -> Result<()>;
    /// Deletes the secret for `account`; deleting an absent secret succeeds.
    ///
    /// # Errors
    ///
    /// Fails when the store is unavailable or refuses the deletion.
    fn remove(&self, account: &str) -> Result<()>;
}
/// OS credential store namespaced by a service name.
#[derive(Debug, Clone)]
pub struct OsCredentialStore {
    service: String,
}
impl OsCredentialStore {
    /// Creates a store whose entries are grouped under `service`.
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
        }
    }
    /// Loads a secret, returning `None` when no matching entry exists.
    ///
    /// # Errors
    ///
    /// Fails when the account or service is invalid or the store is unavailable.
    pub fn load_optional(&self, account: &str) -> Result<Option<String>> {
        match self.entry(account)?.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => bail!("credential store unavailable; reconnect this account"),
        }
    }
    fn entry(&self, account: &str) -> Result<keyring::Entry> {
        if self.service.is_empty() || account.is_empty() {
            bail!("credential namespace is empty");
        }
        Ok(keyring::Entry::new(&self.service, account)?)
    }
}
impl CredentialStore for OsCredentialStore {
    fn load(&self, account: &str) -> Result<String> {
        self.entry(account)?
            .get_password()
            .map_err(|_| anyhow::anyhow!("credential store unavailable; reconnect this account"))
    }
    fn save(&self, account: &str, secret: &str) -> Result<()> {
        self.entry(account)?
            .set_password(secret)
            .map_err(|_| anyhow::anyhow!("cannot save credentials in the OS credential store"))
    }
    fn remove(&self, account: &str) -> Result<()> {
        match self.entry(account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => bail!("cannot remove stored credentials"),
        }
    }
}

/// Opens validated authorization URLs in the user's browser.
pub trait Browser {
    /// Opens an HTTPS URL in the user's browser.
    ///
    /// # Errors
    ///
    /// Fails when the URL is refused (including URLs with embedded
    /// credentials) or no browser could be started.
    fn open(&self, url: &url::Url) -> Result<()>;
}
/// The platform's URL opener. It accepts only HTTPS URLs with a host.
#[derive(Debug, Clone, Copy, Default)]
pub struct OsBrowser;
fn report_browser_diagnostic(message: &str) {
    match writeln!(std::io::stderr().lock(), "{message}") {
        Ok(()) | Err(_) => {}
    }
}
fn report_browser_wait_with(
    result: std::io::Result<std::process::ExitStatus>,
    mut diagnostic: impl FnMut(&str) -> std::io::Result<()>,
) {
    if let Err(error) = result {
        let message = format!("could not reap authorization browser process: {error}");
        match diagnostic(&message) {
            Ok(()) | Err(_) => {}
        }
    }
}
fn report_browser_wait(result: std::io::Result<std::process::ExitStatus>) {
    report_browser_wait_with(result, |message| {
        writeln!(std::io::stderr().lock(), "{message}")
    });
}
fn start_browser_reaper(
    spawn: impl FnOnce(Box<dyn FnOnce() + Send + 'static>) -> std::io::Result<()>,
) -> std::io::Result<std::sync::mpsc::SyncSender<Option<std::process::Child>>> {
    let (reaper_tx, reaper_rx) = std::sync::mpsc::sync_channel::<Option<std::process::Child>>(1);
    spawn(Box::new(move || {
        if let Ok(Some(mut child)) = reaper_rx.recv() {
            report_browser_wait(child.wait());
        }
    }))?;
    Ok(reaper_tx)
}
fn start_browser_with(
    launch: impl FnOnce() -> std::io::Result<std::process::Child>,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send + 'static>) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let reaper_tx = start_browser_reaper(spawn)?;
    let child = launch()?;
    if let Err(error) = reaper_tx.send(Some(child)) {
        if let Some(mut child) = error.0 {
            if let Err(kill_error) = child.kill() {
                report_browser_diagnostic(&format!(
                    "could not stop opener without a reaper: {kill_error}"
                ));
            }
            report_browser_wait(child.wait());
        }
        return Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "authorization browser reaper stopped before receiving the opener",
        ));
    }
    Ok(())
}
impl Browser for OsBrowser {
    fn open(&self, url: &url::Url) -> Result<()> {
        if url.scheme() != "https"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            bail!("browser helper requires an HTTPS URL without embedded credentials");
        }
        let mut command = crate::platform::opener()
            .ok_or_else(|| anyhow::anyhow!("no browser opener on this platform"))?;
        start_browser_with(
            || {
                command
                    .arg(url.as_str())
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .map_err(|_| std::io::Error::other("cannot open authorization browser"))
            },
            |task| {
                drop(thegn_core::thread_name::try_spawn_named(
                    "thegn-sdk-reap",
                    task,
                )?);
                Ok(())
            },
        )
        .context("cannot start authorization browser")?;
        Ok(())
    }
}

/// Plugin-owned private data, rooted at a host-assigned directory. Filenames
/// are single components; this is intentionally not a general filesystem API.
#[derive(Debug)]
pub struct PrivateState {
    dir: thegn_core::fsperm::PrivateDir,
}
impl PrivateState {
    /// Opens the directory assigned by the host in `THEGN_PLUGIN_STATE_DIR`.
    ///
    /// # Errors
    ///
    /// Fails when the variable is unset or the directory cannot be opened
    /// privately.
    pub fn from_host() -> Result<Self> {
        // Keep this literal aligned with the host contract without depending on
        // thegn-svc, which is deliberately outside the plugin SDK dependency set.
        let root = std::env::var_os("THEGN_PLUGIN_STATE_DIR")
            .ok_or_else(|| anyhow::anyhow!("host omitted plugin state directory"))?;
        Self::new(PathBuf::from(root))
    }
    /// Opens `root` as an owner-only directory, creating it when missing.
    ///
    /// # Errors
    ///
    /// Fails when `root` is invalid or cannot be created or opened privately.
    pub fn new(root: PathBuf) -> Result<Self> {
        if !root.is_absolute() {
            bail!("plugin state directory must be absolute");
        }
        let name = root
            .file_name()
            .context("plugin state directory must have a file name")?;
        let anchor = root
            .parent()
            .context("plugin state directory must have a parent")?;
        if !anchor.exists() {
            thegn_core::fsperm::ensure_private_dir(anchor)
                .context("create plugin state directory anchor")?;
        }
        let dir = thegn_core::fsperm::ensure_private_dir_beneath(anchor, Path::new(name))
            .context("create private plugin state directory")?;
        Ok(Self { dir })
    }
    /// Returns the directory path for diagnostics.
    pub fn root(&self) -> &Path {
        self.dir.path()
    }
    fn check_name(name: &str) -> Result<()> {
        let stem = name
            .split('.')
            .next()
            .unwrap_or("")
            .trim_end_matches([' ', '.'])
            .to_ascii_uppercase();
        let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || matches!(stem.as_str(), "CONIN$" | "CONOUT$")
            || (stem.starts_with("COM") || stem.starts_with("LPT"))
                && matches!(
                    &stem[3..],
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                );
        if reserved
            || name.ends_with([' ', '.'])
            || name.is_empty()
            || name.len() > 128
            || name == "."
            || name == ".."
            || name.chars().any(|c| {
                c == '/'
                    || c == '\\'
                    || c == ':'
                    || matches!(c, '<' | '>' | '"' | '|' | '?' | '*')
                    || c.is_control()
            })
            || name
                .get(..".secret.tmp-".len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(".secret.tmp-"))
            || name
                .get(..".thegn-tmp-".len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(".thegn-tmp-"))
        {
            bail!("invalid private-state filename");
        }
        Ok(())
    }
    /// Reads `name`, returning `None` when the file does not exist.
    ///
    /// # Errors
    ///
    /// Fails for an invalid name, non-regular file, oversized file, or I/O error.
    pub fn read(&self, name: &str, limit: usize) -> Result<Option<Vec<u8>>> {
        Self::check_name(name)?;
        let file = match self.dir.open_regular_nofollow(name) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.take(limit.saturating_add(1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > limit {
            bail!("private-state file exceeds size limit");
        }
        Ok(Some(bytes))
    }
    /// Atomically replaces `name` with `bytes`, using owner-only permissions.
    ///
    /// # Errors
    ///
    /// Fails for an oversized value, invalid name, non-regular file, or I/O error.
    pub fn write(&self, name: &str, bytes: &[u8], limit: usize) -> Result<()> {
        if bytes.len() > limit {
            bail!("private-state value exceeds size limit");
        }
        Self::check_name(name)?;
        // Atomic publish renames over the leaf. Check first so it cannot silently
        // replace a planted symlink or a directory where the old path API refused.
        match self.dir.open_regular_nofollow(name) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        self.dir.write_owner_only_atomic(name, bytes)?;
        Ok(())
    }
    /// Keep a stable lock file for the lifetime of the process. Never unlink a
    /// locked file: another process could otherwise lock a replacement inode.
    ///
    /// # Errors
    ///
    /// Fails for an invalid name, when the lock file cannot be opened, or when
    /// another process already holds the lease.
    pub fn lease(&self, name: &str) -> Result<ProcessLease> {
        Self::check_name(name)?;
        let file = self.dir.open_or_create_regular_nofollow(name)?;
        file.try_lock()
            .map_err(|_| anyhow::anyhow!("another plugin process is using this state directory"))?;
        Ok(ProcessLease { _file: file })
    }
}

/// Exclusive lease on a [`PrivateState`] file, held until dropped.
#[derive(Debug)]
pub struct ProcessLease {
    _file: std::fs::File,
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn private_state() -> (tempfile::TempDir, PrivateState) {
        let temp = tempdir().unwrap();
        let root = temp.path().join("state");
        (temp, PrivateState::new(root).unwrap())
    }

    #[test]
    fn private_state_bounds_paths_and_content() {
        let (_temp, state) = private_state();
        let root = state.root().to_path_buf();
        assert!(state.write("../escape", b"bad", 16).is_err());
        assert!(state.write("cache", b"oversized", 3).is_err());
        state.write("cache", b"one", 16).unwrap();
        state.write("cache", b"two", 16).unwrap();
        assert_eq!(state.read("cache", 3).unwrap().unwrap(), b"two");
        assert!(state.read("cache", 2).is_err());
        if let Some(mode) = thegn_core::fsperm::mode_bits(&root.join("cache")).unwrap() {
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn private_state_filenames_are_portable_and_cannot_escape_on_windows() {
        let (_temp, state) = private_state();
        for name in [
            "C:outside",
            "cache:stream",
            "CON",
            "nul.txt",
            "COM1",
            "LPT9.log",
            "CONIN$",
            "CONOUT$.txt",
            "cache.",
            "cache ",
            "cache<name",
            "cache>name",
            "cache\"name",
            "cache|name",
            "cache?name",
            "cache*name",
            ".secret.tmp-1-2-3",
            ".SECRET.TMP-1-2-3",
            ".thegn-tmp-1-2-3",
            ".THEGN-TMP-1-2-3",
        ] {
            assert!(state.read(name, 100).is_err());
            assert!(state.write(name, b"value", 100).is_err());
            assert!(state.lease(name).is_err());
        }
        assert!(std::fs::read_dir(state.root()).unwrap().next().is_none());
    }

    #[test]
    fn process_lease_excludes_a_second_owner_then_releases() {
        let (_temp, state) = private_state();
        let lease = state.lease("plugin.lock").unwrap();
        assert!(state.lease("plugin.lock").is_err());
        drop(lease);
        assert!(state.lease("plugin.lock").is_ok());
    }

    #[test]
    fn private_state_rejects_symlinks_without_touching_the_target() {
        let (_temp, state) = private_state();
        let root = state.root().to_path_buf();
        let target = root.join("target");
        let file_link = root.join("cache");
        std::fs::write(&target, b"original").unwrap();
        if thegn_core::fsperm::create_symlink(&target, &file_link, false).is_err() {
            // Some Windows environments do not grant symlink creation privileges.
            return;
        }
        assert!(state.read("cache", 100).is_err());
        assert!(state.write("cache", b"changed", 100).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"original");

        let root_link = root.with_extension("link");
        if thegn_core::fsperm::create_symlink(&root, &root_link, true).is_err() {
            // Keep the already-exercised leaf-link assertions portable.
            return;
        }
        assert!(PrivateState::new(root_link).is_err());
    }

    #[test]
    fn private_state_tightens_an_existing_root() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("state");
        std::fs::create_dir(&root).unwrap();
        if thegn_core::fsperm::set_mode_for_test(&root, 0o755).is_err() {
            return;
        }

        let _state = PrivateState::new(root.clone()).unwrap();
        assert_eq!(
            thegn_core::fsperm::mode_bits(&root).unwrap().unwrap() & 0o777,
            0o700
        );
    }

    #[test]
    fn private_state_root_without_a_file_name_returns_an_error() {
        let Err(error) = PrivateState::new(PathBuf::from("/")) else {
            panic!("root directory was accepted as plugin state")
        };
        let message = format!("{error:#}");
        assert!(message.contains("plugin state directory must have a file name"));
    }

    #[test]
    fn private_state_write_refuses_a_directory_in_the_way() {
        let (_temp, state) = private_state();
        let blocked = state.root().join("blocked");
        std::fs::create_dir(&blocked).unwrap();
        let error = state.write("blocked", b"value", 100).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("regular file")
                || message.contains("no-follow regular-file opening is unavailable"),
            "directory leaf should be refused by the no-follow regular-file check: {message}"
        );
        assert!(std::fs::metadata(blocked).unwrap().is_dir());
    }

    #[test]
    fn browser_rejects_unsafe_urls_before_spawning() {
        for url in [
            "file:///etc/passwd",
            "http://example.com",
            "https://user:secret@example.com",
        ] {
            assert!(OsBrowser.open(&url::Url::parse(url).unwrap()).is_err());
        }
    }

    #[test]
    fn browser_reaper_spawn_failure_is_returned() {
        let launched = std::cell::Cell::new(false);
        let result = start_browser_with(
            || {
                launched.set(true);
                Err(std::io::Error::other("opener should not launch"))
            },
            |_| Err(std::io::Error::other("thread limit")),
        );
        assert!(result.is_err());
        assert!(!launched.get());
    }

    #[test]
    fn browser_wait_failure_is_logged_without_panicking() {
        let result = std::panic::catch_unwind(|| {
            report_browser_wait_with(Err(std::io::Error::other("ECHILD")), |_| {
                Err(std::io::Error::other("stderr is closed"))
            });
        });
        assert!(result.is_ok());
    }
}
