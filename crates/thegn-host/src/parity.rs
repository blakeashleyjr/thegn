//! Local→remote worktree parity, extracted from `agent.rs` (pinned by the
//! keep-god-files-flat guidance): bring a provider sandbox's clone to full parity with
//! the LOCAL worktree by capturing the artifact triple on the host and
//! replaying it in the sandbox. The script text lives in
//! [`thegn_core::syncstate`] so the hibernator's reverse capture shares it.

use std::path::Path;

use anyhow::Context;
use sha2::{Digest, Sha256};
use thegn_core::db::Db;
use thegn_core::store::WorkspaceStore;
use thegn_core::syncstate::{
    CheckoutState, ReplayStage, manifest_for_bytes as manifest_for_artifacts,
};

use crate::agent::block_on_provider;

const DEGRADED_SCOPE: &str = "parity_degraded";

/// `ui_state` scope holding the one retry a failed copy is allowed, keyed by
/// worktree. The row is deleted when the retry is spent, so its absence next to
/// a [`DEGRADED_SCOPE`] row means "show it, but never touch the sandbox again".
const RETRY_SCOPE: &str = "parity_retry";

/// How long the read-only checkout check may take on an open.
const CHECKOUT_CHECK_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30); // mechanism: bounds a read-only remote probe

/// Largest single parity artifact (bundle, patch or untracked tar) accepted by
/// the provider file API. Sprites limits a file write to 256 MiB, so parity
/// refuses larger artifacts before loading them into memory.
const MAX_UPLOAD_ARTIFACT_BYTES: u64 = 256 * 1024 * 1024;

fn ensure_artifact_fits(name: &str, len: u64, cap: u64) -> anyhow::Result<()> {
    anyhow::ensure!(
        len <= cap,
        "local parity capture refused: the {name} artifact is {} MiB, over the {} MiB upload cap; commit, push, ignore or remove the large files and re-open the worktree",
        len.div_ceil(1024 * 1024),
        cap / (1024 * 1024)
    );
    Ok(())
}

/// Read a captured artifact file for upload, refusing it before any allocation
/// when it is larger than `cap`.
fn read_artifact_capped(name: &str, path: &Path, cap: u64) -> anyhow::Result<Vec<u8>> {
    use std::io::Read as _;

    let file =
        std::fs::File::open(path).with_context(|| format!("could not open the {name} artifact"))?;
    let len = file.metadata()?.len();
    ensure_artifact_fits(name, len, cap)?;
    let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    // Bound the read too: the file may grow after its size was checked.
    file.take(cap.saturating_add(1)).read_to_end(&mut bytes)?;
    ensure_artifact_fits(name, bytes.len() as u64, cap)?;
    Ok(bytes)
}

/// Stream an untracked file into the fingerprint without loading it whole:
/// the outer hash takes the file's byte count and its own SHA-256.
fn hash_untracked_file(hasher: &mut Sha256, path: &Path) -> std::io::Result<()> {
    use std::io::Read as _;

    let mut file = std::fs::File::open(path)?;
    let mut content = Sha256::new();
    let mut buf = vec![0_u8; 64 * 1024];
    let mut len: u64 = 0;
    loop {
        let read = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        content.update(&buf[..read]);
        len = len.saturating_add(read as u64);
    }
    hasher.update(len.to_le_bytes());
    hasher.update(content.finalize());
    Ok(())
}

/// Write `git diff` directly to disk, enforcing the upload cap before the
/// patch is loaded into memory.
#[expect(clippy::disallowed_methods, reason = "off-loop provisioning path")]
fn write_tracked_diff(wt: &Path, base: &str, path: &Path, cap: u64) -> anyhow::Result<u64> {
    use std::process::Stdio;
    use thegn_core::util::git_cmd;

    let output = std::fs::File::create(path)?;
    let status = git_cmd(wt)
        .args(["diff", base, "--binary"])
        .stdout(Stdio::from(output))
        .status()?;
    anyhow::ensure!(status.success(), "git diff failed during parity capture");
    let len = std::fs::metadata(path)?.len();
    ensure_artifact_fits("patch", len, cap)?;
    Ok(len)
}

fn hash_file(path: &Path) -> anyhow::Result<String> {
    use std::io::Read as _;

    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let read = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        hasher.update(&buf[..read]);
    }
    Ok(lower_hex(&hasher.finalize()))
}

/// The tree to diff the worktree against: `HEAD`, or the empty tree when the
/// branch is unborn (no commits yet), so staged files still ride the patch.
#[expect(clippy::disallowed_methods, reason = "off-loop provisioning path")]
fn diff_base(wt: &Path, head: Option<&str>) -> anyhow::Result<String> {
    if head.is_some() {
        return Ok("HEAD".to_string());
    }
    let output = thegn_core::util::git_cmd(wt)
        .args(["hash-object", "-t", "tree", "--stdin"])
        .stdin(std::process::Stdio::null())
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "git could not name the empty tree for an unborn HEAD"
    );
    let tree = String::from_utf8_lossy(&output.stdout).trim().to_string();
    anyhow::ensure!(!tree.is_empty(), "git named an empty empty-tree id");
    Ok(tree)
}

/// Which parts of the local worktree [`apply_local_parity_mode`] carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParityMode<'a> {
    /// The origin-clone transport: unpushed commits ride a thin bundle (its
    /// prerequisites are the remote-tracking tips the clone already has), plus
    /// the patch and the untracked tar.
    Full,
    /// The bundle-seed transport: the sandbox was seeded with the branch tip
    /// itself, so only the uncommitted patch and the untracked tar are carried.
    /// A thin bundle would be wrong here: a bundle-seeded repository has no
    /// remote-tracking refs to satisfy its prerequisites.
    WorkingTreeOnly,
    /// A later retry onto a checkout still at the given commit (`None` when it
    /// is unborn). The host may have committed, pushed or fetched since, so the
    /// commits are measured from the sandbox's own `HEAD`, not from the host's
    /// remote-tracking refs: the replay always ends at the host's `HEAD`.
    Onto(Option<&'a str>),
}

/// What `git bundle create <file> HEAD …` must exclude for `mode`, or `None`
/// when there are no commits to carry.
#[expect(clippy::disallowed_methods, reason = "off-loop provisioning path")]
fn bundle_exclusions(
    wt: &Path,
    host_head: Option<&str>,
    mode: ParityMode<'_>,
) -> anyhow::Result<Option<Vec<String>>> {
    use thegn_core::util::git_cmd;

    let not_on_remotes = || vec!["--not".to_string(), "--remotes".to_string()];
    let has_commits = |exclude: &[String]| -> anyhow::Result<bool> {
        let output = git_cmd(wt)
            .args(["rev-list", "--max-count=1", "HEAD"])
            .args(exclude)
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "git rev-list failed during parity capture"
        );
        Ok(!output.stdout.is_empty())
    };
    let Some(host_head) = host_head else {
        // An unborn HEAD has no commits to carry (and `rev-list HEAD` would fail).
        anyhow::ensure!(
            !matches!(mode, ParityMode::Onto(Some(_))),
            "the local branch has no commits but the sandbox checkout does"
        );
        return Ok(None);
    };
    match mode {
        ParityMode::WorkingTreeOnly => Ok(None),
        ParityMode::Full => {
            let exclude = not_on_remotes();
            Ok(has_commits(&exclude)?.then_some(exclude))
        }
        ParityMode::Onto(None) => Ok(Some(Vec::new())),
        ParityMode::Onto(Some(base)) if base == host_head => Ok(None),
        ParityMode::Onto(Some(base)) => {
            let known = git_cmd(wt)
                .args(["cat-file", "-e", &format!("{base}^{{commit}}")])
                .output()?
                .status
                .success();
            let exclude = if known {
                vec!["--not".to_string(), base.to_string()]
            } else {
                not_on_remotes()
            };
            // An empty bundle cannot move the sandbox to the host's HEAD, and a
            // patch taken against another commit must not be applied.
            anyhow::ensure!(
                has_commits(&exclude)?,
                "the sandbox checkout is on a different commit than the local branch and no commits can be carried to it"
            );
            Ok(Some(exclude))
        }
    }
}

fn record_outcome_in(db: &Db, worktree: &str, result: &anyhow::Result<()>) {
    // A new outcome replaces any retry left by an earlier one.
    let stored = db.del_ui_state(RETRY_SCOPE, worktree).and(match result {
        Ok(()) => db.del_ui_state(DEGRADED_SCOPE, worktree),
        Err(error) => db.set_ui_state(
            DEGRADED_SCOPE,
            worktree,
            &format!("{}; {}", failure_summary(error), failure_note(error)),
        ),
    });
    if let Err(error) = stored {
        tracing::warn!(
            target: "thegn::parity",
            %error,
            worktree,
            "could not record the parity outcome"
        );
    }
}

pub(crate) fn record_outcome(worktree: &str, result: &anyhow::Result<()>) {
    match Db::open() {
        Ok(db) => record_outcome_in(&db, worktree, result),
        Err(error) => tracing::warn!(
            target: "thegn::parity",
            %error,
            worktree,
            "could not record the parity outcome"
        ),
    }
}

pub(crate) fn degraded_note(db: &Db, worktree: &str) -> anyhow::Result<Option<String>> {
    db.get_ui_state(DEGRADED_SCOPE, worktree)
}

/// The line shown while a worktree's local commits and edits are missing from
/// its sandbox; `None` once a copy succeeded (or none ever failed).
pub(crate) fn uncopied_message(db: &Db, worktree: &str) -> Option<String> {
    match degraded_note(db, worktree) {
        Ok(note) => note.map(|note| format!("{UNCOPIED}: {note}")),
        Err(error) => Some(unreadable_message(&error)),
    }
}

/// [`uncopied_message`] from this instance's state database.
pub(crate) fn current_uncopied_message(worktree: &str) -> Option<String> {
    match Db::open() {
        Ok(db) => uncopied_message(&db, worktree),
        Err(error) => Some(unreadable_message(&error)),
    }
}

fn unreadable_message(error: &anyhow::Error) -> String {
    format!("could not read whether local changes were copied: {error:#}")
}

/// The user-facing name of the state, shared by `env status` and the panel.
pub(crate) const UNCOPIED: &str = "local changes were not copied";

/// The sandbox checkout a failed copy left behind, saved so the next open can
/// tell whether anyone has touched it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct RetryRecord {
    sandbox: String,
    checkout: CheckoutState,
}

/// Remote operations a copy needs. Implemented by a managed provider and, in
/// tests, by a local shell.
pub(crate) trait ParityTransport {
    /// Run `script` in the sandbox; returns `(exit code, combined output)`.
    fn sh(
        &self,
        script: &str,
        deadline: Option<std::time::Duration>,
    ) -> anyhow::Result<(i32, String)>;
    fn write_private(&self, path: &str, bytes: &[u8]) -> anyhow::Result<()>;
    fn read(&self, path: &str) -> anyhow::Result<Vec<u8>>;
}

pub(crate) struct ProviderParity<'a> {
    pub(crate) provider: &'a thegn_svc::provider::Provider,
    pub(crate) id: &'a str,
    pub(crate) exec_env: &'a [(String, String)],
}

impl ParityTransport for ProviderParity<'_> {
    fn sh(
        &self,
        script: &str,
        deadline: Option<std::time::Duration>,
    ) -> anyhow::Result<(i32, String)> {
        let argv = ["/bin/sh".to_string(), "-lc".to_string(), script.to_string()];
        block_on_provider(|| async {
            let exec = self.provider.run_exec(self.id, &argv, None, self.exec_env);
            match deadline {
                Some(limit) => tokio::time::timeout(limit, exec)
                    .await
                    .map_err(|_| anyhow::anyhow!("exec timed out after {}s", limit.as_secs()))?,
                None => exec.await,
            }
        })
    }

    fn write_private(&self, path: &str, bytes: &[u8]) -> anyhow::Result<()> {
        block_on_provider(|| async { self.provider.write_private(self.id, path, bytes).await })
    }

    fn read(&self, path: &str) -> anyhow::Result<Vec<u8>> {
        block_on_provider(|| async { self.provider.read(self.id, path).await })
    }
}

/// The checkout at `workdir`, or `None` when its working tree has changes.
fn checkout_state(
    transport: &dyn ParityTransport,
    workdir: &str,
) -> anyhow::Result<Option<CheckoutState>> {
    let script = thegn_core::syncstate::checkout_state_script(workdir);
    let (code, output) = transport.sh(&script, Some(CHECKOUT_CHECK_DEADLINE))?;
    anyhow::ensure!(
        code == 0,
        "the sandbox checkout could not be read (exit {code}): {}",
        output_tail(&output)
    );
    thegn_core::syncstate::parse_checkout_state(&output).map_err(anyhow::Error::msg)
}

/// After a failed copy, remember the checkout it left so the next open may
/// retry once. A checkout that is already dirty or cannot be read is not
/// remembered: it stays visible and is never retried.
fn arm_retry_in(
    db: &Db,
    transport: &dyn ParityTransport,
    sandbox: &str,
    worktree: &str,
    workdir: &str,
) -> anyhow::Result<bool> {
    let Some(checkout) = checkout_state(transport, workdir)? else {
        return Ok(false);
    };
    let record = serde_json::to_string(&RetryRecord {
        sandbox: sandbox.to_string(),
        checkout,
    })?;
    db.set_ui_state(RETRY_SCOPE, worktree, &record)?;
    Ok(true)
}

pub(crate) fn arm_retry(
    transport: &dyn ParityTransport,
    sandbox: &str,
    worktree: &str,
    workdir: &str,
) {
    let armed = Db::open().and_then(|db| arm_retry_in(&db, transport, sandbox, worktree, workdir));
    match armed {
        Ok(true) => {}
        Ok(false) => tracing::info!(
            target: "thegn::parity",
            worktree,
            "the sandbox checkout has changes; the local copy will not be retried"
        ),
        Err(error) => tracing::warn!(
            target: "thegn::parity",
            %error,
            worktree,
            "could not remember the sandbox checkout; the local copy will not be retried"
        ),
    }
}

/// What [`retry_on_open`] did.
#[derive(Debug)]
pub(crate) enum RetryOutcome {
    /// No failed copy is waiting for a retry in this sandbox.
    NotPending,
    /// The sandbox could not be checked; the retry is kept for a later open.
    Unchecked(anyhow::Error),
    /// The sandbox changed since provisioning, so nothing was written to it.
    Changed,
    Copied,
    Failed(anyhow::Error),
}

fn retry_on_open_in(
    db: &Db,
    transport: &dyn ParityTransport,
    sandbox: &str,
    worktree: &str,
    workdir: &str,
) -> anyhow::Result<RetryOutcome> {
    let Some(raw) = db.get_ui_state(RETRY_SCOPE, worktree)? else {
        return Ok(RetryOutcome::NotPending);
    };
    let record: RetryRecord =
        serde_json::from_str(&raw).context("the saved parity retry is malformed")?;
    if record.sandbox != sandbox {
        return Ok(RetryOutcome::NotPending);
    }
    let current = match checkout_state(transport, workdir) {
        Ok(current) => current,
        Err(error) => return Ok(RetryOutcome::Unchecked(error)),
    };
    // Spend the retry before writing anything, so an interrupted one is never
    // repeated over a half-written checkout.
    if !db.del_ui_state_if(RETRY_SCOPE, worktree, &raw)? {
        return Ok(RetryOutcome::NotPending);
    }
    if current.as_ref() != Some(&record.checkout) {
        return Ok(RetryOutcome::Changed);
    }
    let result = copy_local_state(
        transport,
        worktree,
        workdir,
        ParityMode::Onto(record.checkout.head.as_deref()),
        Some(&record.checkout),
    );
    if let Err(error) = &result
        && error
            .downcast_ref::<ReplayFailure>()
            .is_some_and(|failure| failure.stage == ReplayStage::Changed)
    {
        // Changed between the check and the replay: keep the original note.
        return Ok(RetryOutcome::Changed);
    }
    record_outcome_in(db, worktree, &result);
    Ok(match result {
        Ok(()) => RetryOutcome::Copied,
        Err(error) => RetryOutcome::Failed(error),
    })
}

/// Opening an already provisioned sandbox: retry a failed copy of local changes
/// once, only while its checkout is clean and where provisioning left it. Never
/// fatal; the outcome is reported and the saved state says what is left.
// off-loop: provisioning path — reached only via spawn_blocking / the pool thread / CLI.
pub(crate) fn retry_on_open(
    transport: &dyn ParityTransport,
    sandbox: &str,
    worktree: &str,
    workdir: &str,
) {
    let outcome =
        Db::open().and_then(|db| retry_on_open_in(&db, transport, sandbox, worktree, workdir));
    match outcome {
        Ok(RetryOutcome::NotPending) => {}
        Ok(RetryOutcome::Copied) => {
            thegn_core::msg::info("local changes copied into the sandbox on retry");
        }
        Ok(RetryOutcome::Changed) => thegn_core::msg::warn(&format!(
            "{UNCOPIED}: the sandbox changed since it was provisioned, so nothing was overwritten"
        )),
        Ok(RetryOutcome::Failed(error)) => {
            thegn_core::msg::warn(&provisioning_warning(&error));
        }
        Ok(RetryOutcome::Unchecked(error)) => thegn_core::msg::warn(&format!(
            "{UNCOPIED}: the sandbox could not be checked ({error:#}); the next open tries again"
        )),
        Err(error) => tracing::warn!(
            target: "thegn::parity",
            %error,
            worktree,
            "could not read the saved parity retry"
        ),
    }
}

pub(crate) fn autonomous_refusal(
    autonomous: bool,
    worktree: &str,
    marker: &anyhow::Result<Option<String>>,
) -> Option<String> {
    if !autonomous {
        return None;
    }
    match marker {
        Ok(Some(note)) => Some(format!(
            "local parity for {worktree} failed earlier ({note}); autonomous agents are refused on this worktree until its local changes are copied (the next open retries once if the sandbox is unchanged; otherwise re-create its sandbox)"
        )),
        Err(error) => Some(format!(
            "the parity state of {worktree} could not be read ({error}); refusing an autonomous launch"
        )),
        Ok(None) => None,
    }
}

fn lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    bytes
        .iter()
        .flat_map(|byte| {
            [
                HEX[(byte >> 4) as usize] as char,
                HEX[(byte & 0x0f) as usize] as char,
            ]
        })
        .collect()
}

pub(crate) fn random_staging_dir() -> anyhow::Result<String> {
    let mut random = [0_u8; 16];
    getrandom::fill(&mut random)?;
    Ok(format!("/tmp/tg-parity-{}", lower_hex(&random)))
}

fn nonempty(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|metadata| metadata.len() > 0)
        .unwrap_or(false)
}

fn private_capture_dir() -> anyhow::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("tg-parity-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    Ok(builder.tempdir()?)
}

fn output_tail(output: &str) -> &str {
    const MAX_BYTES: usize = 2 * 1024;
    let mut start = output.len().saturating_sub(MAX_BYTES);
    while !output.is_char_boundary(start) {
        start += 1;
    }
    &output[start..]
}

fn verify_uploaded_artifact(
    name: &str,
    expected: &thegn_core::syncstate::CaptureArtifact,
    uploaded: &[u8],
) -> anyhow::Result<()> {
    anyhow::ensure!(
        expected.name == name,
        "local parity manifest order mismatch for {name}"
    );
    anyhow::ensure!(
        expected.bytes == uploaded.len() as u64
            && expected.sha256 == lower_hex(&Sha256::digest(uploaded)),
        "uploaded local parity artifact {name} does not match its capture manifest"
    );
    Ok(())
}

#[derive(Debug)]
struct ReplayFailure {
    stage: thegn_core::syncstate::ReplayStage,
    detail: String,
    sprites_exec_404: bool,
}

impl std::fmt::Display for ReplayFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "local parity replay failed at {}: {}",
            self.stage, self.detail
        )
    }
}

impl std::error::Error for ReplayFailure {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WorktreeFingerprint {
    head: Option<String>,
    status_sha256: String,
    tracked_sha256: String,
    untracked_sha256: String,
}

#[derive(Debug)]
struct CaptureIncoherent {
    attempts: usize,
}

impl std::fmt::Display for CaptureIncoherent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "local parity capture failed: the worktree changed while it was captured ({} attempts); nothing was uploaded",
            self.attempts
        )
    }
}

impl std::error::Error for CaptureIncoherent {}

struct Capture {
    host_head: Option<String>,
    has_bundle: bool,
    has_patch: bool,
    has_tar: bool,
    artifacts: Vec<(String, Vec<u8>)>,
}

#[expect(clippy::disallowed_methods, reason = "off-loop provisioning path")]
fn fingerprint(wt: &Path) -> anyhow::Result<WorktreeFingerprint> {
    use thegn_core::util::git_cmd;

    let head = git_cmd(wt)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|head| !head.is_empty());
    let status = git_cmd(wt)
        .args(["status", "--porcelain=v2", "-z", "--untracked-files=all"])
        .output()?;
    anyhow::ensure!(
        status.status.success(),
        "git status failed while fingerprinting worktree"
    );
    let base = diff_base(wt, head.as_deref())?;
    let tracked_file = tempfile::NamedTempFile::new()?;
    let tracked_path = tracked_file.path();
    write_tracked_diff(wt, &base, tracked_path, MAX_UPLOAD_ARTIFACT_BYTES)?;
    let untracked = git_cmd(wt)
        .args(["ls-files", "--others", "--exclude-standard", "-z"])
        .output()?;
    anyhow::ensure!(
        untracked.status.success(),
        "git ls-files failed while fingerprinting worktree"
    );
    let mut untracked_hasher = Sha256::new();
    for path_bytes in untracked
        .stdout
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
    {
        hash_untracked_path(&mut untracked_hasher, wt, path_bytes)?;
    }
    Ok(WorktreeFingerprint {
        head,
        status_sha256: lower_hex(&Sha256::digest(status.stdout)),
        tracked_sha256: hash_file(tracked_path)?,
        untracked_sha256: lower_hex(&untracked_hasher.finalize()),
    })
}

/// Hashes one explicit untracked path. Git lists ordinary directory contents as
/// separate paths, so each directory member is hashed without traversing it.
fn hash_untracked_path(hasher: &mut Sha256, wt: &Path, path_bytes: &[u8]) -> anyhow::Result<()> {
    let relative_buf = crate::platform::path_from_git_bytes(path_bytes)
        .context("non-UTF-8 untracked path while fingerprinting worktree")?;
    let relative = relative_buf.as_path();
    let full_path = wt.join(relative);
    let metadata = std::fs::symlink_metadata(&full_path).with_context(|| {
        format!(
            "could not inspect untracked path {:?} while fingerprinting",
            relative
        )
    })?;
    hasher.update((path_bytes.len() as u64).to_le_bytes());
    hasher.update(path_bytes);
    // tar preserves these mode bits, so they are part of the captured
    // untracked generation even though porcelain status does not show
    // mode changes for untracked files.
    if let Some(mode) = crate::platform::archived_mode_bits(&metadata) {
        hasher.update(mode.to_le_bytes());
    }
    if metadata.file_type().is_symlink() {
        hasher.update(b"symlink\0");
        let target = std::fs::read_link(&full_path)
            .with_context(|| format!("could not read untracked symlink {:?}", relative))?;
        let target_bytes = crate::platform::os_str_hash_bytes(target.as_os_str());
        hasher.update((target_bytes.len() as u64).to_le_bytes());
        hasher.update(&*target_bytes);
    } else if metadata.is_file() {
        hasher.update(b"file\0");
        hash_untracked_file(hasher, &full_path)
            .with_context(|| format!("could not read untracked file {:?}", relative))?;
    } else if metadata.is_dir() {
        anyhow::ensure!(
            !full_path.join(".git").exists(),
            "untracked nested repositories are not supported by parity capture"
        );
        hasher.update(b"dir\0");
    } else {
        anyhow::bail!("unsupported untracked file type at {relative:?}");
    }
    Ok(())
}

fn reject_nested_repositories(wt: &Path, paths: &[u8]) -> anyhow::Result<()> {
    for path_bytes in paths
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
    {
        let relative = crate::platform::path_from_git_bytes(path_bytes)
            .context("non-UTF-8 untracked path during parity capture")?;
        let full_path = wt.join(relative);
        if full_path.is_dir() && full_path.join(".git").exists() {
            anyhow::bail!("untracked nested repositories are not supported by parity capture");
        }
    }
    Ok(())
}

fn capture_coherent<F, C, T>(mut probe: F, mut capture: C) -> anyhow::Result<T>
where
    F: FnMut() -> anyhow::Result<WorktreeFingerprint>,
    C: FnMut() -> anyhow::Result<T>,
{
    for attempt in 0..2 {
        let before = probe()?;
        let value = capture()?;
        let after = probe()?;
        if before == after {
            return Ok(value);
        }
        if attempt == 1 {
            return Err(anyhow::Error::new(CaptureIncoherent { attempts: 2 }));
        }
    }
    unreachable!("capture loop returns after at most two attempts")
}

fn capture(wt: &Path, tmp: &Path, mode: ParityMode<'_>) -> anyhow::Result<Capture> {
    capture_capped(wt, tmp, mode, MAX_UPLOAD_ARTIFACT_BYTES)
}

#[expect(clippy::disallowed_methods, reason = "off-loop provisioning path")]
fn capture_capped(
    wt: &Path,
    tmp: &Path,
    mode: ParityMode<'_>,
    cap: u64,
) -> anyhow::Result<Capture> {
    use thegn_core::util::git_cmd;

    let host_head = git_cmd(wt)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|head| !head.is_empty());
    let bundle_file = tempfile::Builder::new()
        .prefix("bundle-")
        .suffix(".bundle")
        .tempfile_in(tmp)?;
    let tar_file = tempfile::Builder::new()
        .prefix("untracked-")
        .suffix(".tar")
        .tempfile_in(tmp)?;
    let list_file = tempfile::Builder::new()
        .prefix("untracked-")
        .suffix(".list")
        .tempfile_in(tmp)?;

    // 1. Unpushed commits -> a thin bundle (prerequisites = the remote-tracking
    //    tips the sandbox clone already has). An empty bundle (nothing unpushed)
    //    exits non-zero; treat that as "no commits to carry". The bundle-seed
    //    transport skips this: the sandbox already has the branch tip.
    let exclusions = bundle_exclusions(wt, host_head.as_deref(), mode)?;
    let has_bundle = if let Some(exclude) = &exclusions {
        let output = git_cmd(wt)
            .args(["bundle", "create"])
            .arg(bundle_file.path())
            .arg("HEAD")
            .args(exclude)
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "git bundle failed during parity capture"
        );
        anyhow::ensure!(
            nonempty(bundle_file.path()),
            "git bundle produced an empty artifact"
        );
        true
    } else {
        false
    };
    // 2. Uncommitted tracked changes (staged + unstaged vs HEAD), incl. deletions.
    //    An unborn HEAD diffs against the empty tree instead.
    let base = diff_base(wt, host_head.as_deref())?;
    let patch_file = tempfile::Builder::new()
        .prefix("patch-")
        .suffix(".diff")
        .tempfile_in(tmp)?;
    let patch_len = write_tracked_diff(wt, &base, patch_file.path(), cap)?;
    let patch = (patch_len > 0)
        .then(|| read_artifact_capped("patch", patch_file.path(), cap))
        .transpose()?;
    // 3. Untracked, non-ignored files -> a tar (paths relative to the worktree).
    let untracked_output = git_cmd(wt)
        .args(["ls-files", "--others", "--exclude-standard", "-z"])
        .output()?;
    anyhow::ensure!(
        untracked_output.status.success(),
        "git ls-files failed during parity capture"
    );
    reject_nested_repositories(wt, &untracked_output.stdout)?;
    let untracked = (!untracked_output.stdout.is_empty()).then_some(untracked_output.stdout);
    let has_tar = if let Some(list) = &untracked {
        std::fs::write(list_file.path(), list)?;
        let status = std::process::Command::new("tar")
            .arg("-C")
            .arg(wt)
            .arg("--null")
            .arg("--no-recursion")
            .arg("--files-from")
            .arg(list_file.path())
            .arg("-cf")
            .arg(tar_file.path())
            .status()?;
        anyhow::ensure!(status.success(), "tar failed during parity capture");
        anyhow::ensure!(nonempty(tar_file.path()), "tar produced an empty artifact");
        true
    } else {
        false
    };
    let mut artifacts = Vec::new();
    if has_bundle {
        artifacts.push((
            "bundle".to_string(),
            read_artifact_capped("bundle", bundle_file.path(), cap)?,
        ));
    }
    if let Some(patch_bytes) = patch {
        artifacts.push(("patch".to_string(), patch_bytes));
    }
    if has_tar {
        artifacts.push((
            "tar".to_string(),
            read_artifact_capped("tar", tar_file.path(), cap)?,
        ));
    }
    Ok(Capture {
        host_head,
        has_bundle,
        has_patch: patch_len > 0,
        has_tar,
        artifacts,
    })
}

pub(crate) fn failure_note(error: &anyhow::Error) -> &'static str {
    match error
        .downcast_ref::<ReplayFailure>()
        .map(|failure| failure.stage)
    {
        Some(ReplayStage::Checkout | ReplayStage::ArtifactValidation | ReplayStage::Fetch)
        | None => "the sandbox keeps the origin checkout",
        Some(ReplayStage::Reset | ReplayStage::Patch | ReplayStage::Extraction) => {
            "the sandbox checkout may be partly overlaid; re-create the sandbox before trusting it"
        }
        Some(ReplayStage::Cleanup) => {
            "parity was applied but its staged artifacts were left in the sandbox"
        }
        Some(ReplayStage::Changed) => {
            "the sandbox changed since it was provisioned; nothing was overwritten"
        }
        Some(ReplayStage::Exec) => "the sandbox checkout state is unknown",
    }
}

/// Preserve the typed Sprites handshake cause through parity's replay wrapper.
pub(crate) fn sprites_exec_404(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ReplayFailure>()
        .is_some_and(|failure| failure.sprites_exec_404)
}

fn failure_summary(error: &anyhow::Error) -> &'static str {
    match error
        .downcast_ref::<ReplayFailure>()
        .map(|failure| failure.stage)
    {
        Some(ReplayStage::ArtifactValidation) => "parity staging failed",
        Some(ReplayStage::Checkout) => "parity checkout validation failed",
        Some(ReplayStage::Fetch) => "parity artifact validation failed",
        Some(ReplayStage::Reset) => "parity reset failed",
        Some(ReplayStage::Patch) => "parity patch application failed",
        Some(ReplayStage::Extraction) => "parity archive extraction failed",
        Some(ReplayStage::Cleanup) => "parity artifact cleanup failed",
        Some(ReplayStage::Changed) => "parity checkout changed",
        Some(ReplayStage::Exec) => "parity replay failed",
        None => "parity capture or upload failed",
    }
}

/// The provisioning warning for a failed best-effort parity step. Formats the
/// whole cause chain (`{:#}`) so an upload failure shows its reason.
pub(crate) fn provisioning_warning(error: &anyhow::Error) -> String {
    format!(
        "local parity: {error:#}; {}; autonomous agents are held on this worktree until parity succeeds.",
        failure_note(error)
    )
}

/// Bring the sandbox clone to full parity with the LOCAL worktree at `wt_host`:
/// replay unpushed commits (a thin `git bundle … HEAD --not --remotes`), restore
/// uncommitted tracked changes (`git diff HEAD --binary`), and lay down untracked
/// non-ignored files (a tar). Host git reads use the GIT_*-scrubbed `git_cmd`
/// wrapper; the three artifacts are written into the sandbox `/tmp` and a single
/// replay script applies them in `workdir`. Replay failures are surfaced and
/// leave sandbox artifacts in place for diagnosis. Staged checkout promotion
/// remains deferred.
// off-loop: provisioning path — reached only via spawn_blocking / the pool thread / CLI.
pub(crate) fn apply_local_parity(
    provider: &thegn_svc::provider::Provider,
    id: &str,
    wt_host: &str,
    workdir: &str,
    exec_env: &[(String, String)],
) -> anyhow::Result<()> {
    apply_local_parity_mode(provider, id, wt_host, workdir, exec_env, ParityMode::Full)
}

/// [`apply_local_parity`] with an explicit [`ParityMode`]: a bundle-seeded
/// sandbox passes [`ParityMode::WorkingTreeOnly`].
// off-loop: provisioning path — reached only via spawn_blocking / the pool thread / CLI.
pub(crate) fn apply_local_parity_mode(
    provider: &thegn_svc::provider::Provider,
    id: &str,
    wt_host: &str,
    workdir: &str,
    exec_env: &[(String, String)],
    mode: ParityMode<'_>,
) -> anyhow::Result<()> {
    let transport = ProviderParity {
        provider,
        id,
        exec_env,
    };
    copy_local_state(&transport, wt_host, workdir, mode, None)
}

/// Capture `wt_host` and replay it at `workdir` through `transport`. With
/// `expected`, the replay refuses a checkout that is no longer clean and on
/// that commit.
fn copy_local_state(
    transport: &dyn ParityTransport,
    wt_host: &str,
    workdir: &str,
    mode: ParityMode<'_>,
    expected: Option<&CheckoutState>,
) -> anyhow::Result<()> {
    use thegn_core::syncstate::{replay_script_verified, stage_dir_script, staged_artifact_path};
    let wt = Path::new(wt_host);
    if !wt.join(".git").exists() {
        // No git metadata (a bare directory) — nothing to mirror.
        return Ok(());
    }
    let tmp = private_capture_dir()?;
    let captured = capture_coherent(|| fingerprint(wt), || capture(wt, tmp.path(), mode))?;
    if !captured.has_bundle && !captured.has_patch && !captured.has_tar {
        // Clean working tree with nothing unpushed — the origin clone is parity.
        return Ok(());
    }

    let dir = random_staging_dir()?;
    let create_script = stage_dir_script(&dir);
    let (code, output) = transport.sh(&create_script, None).map_err(|error| {
        anyhow::Error::new(ReplayFailure {
            stage: ReplayStage::ArtifactValidation,
            sprites_exec_404: thegn_svc::provider::is_sprites_exec_handshake_status(&error, 404),
            detail: format!(
                "staging directory {dir} could not be created privately: {}",
                output_tail(&error.to_string())
            ),
        })
    })?;
    if code != 0 {
        return Err(anyhow::Error::new(ReplayFailure {
            stage: ReplayStage::ArtifactValidation,
            sprites_exec_404: false,
            detail: format!(
                "staging directory {dir} could not be created privately: {}",
                output_tail(&output)
            ),
        }));
    }

    let manifest = manifest_for_artifacts(&captured.artifacts);
    for ((name, bytes), expected) in captured.artifacts.iter().zip(&manifest) {
        let dst = staged_artifact_path(&dir, name);
        transport
            .write_private(&dst, bytes)
            .with_context(|| format!("private upload to staging directory {dir} failed"))?;
        let uploaded = transport
            .read(&dst)
            .with_context(|| format!("read-back from staging directory {dir} failed"))?;
        verify_uploaded_artifact(name, expected, &uploaded)
            .with_context(|| format!("verification in staging directory {dir} failed"))?;
    }

    // Replay over the clone, in the workdir. Failed stages preserve remote artifacts.
    let script = replay_script_verified(
        workdir,
        &dir,
        &manifest,
        captured
            .host_head
            .as_deref()
            .filter(|_| captured.has_bundle),
        captured.has_patch,
        captured.has_tar,
        "local parity applied",
    );
    let script = match expected {
        Some(expected) => thegn_core::syncstate::guard_replay(workdir, expected, &script),
        None => script,
    };
    let (code, output) = transport.sh(&script, None).map_err(|e| {
        let error_detail = e.to_string();
        anyhow::Error::new(ReplayFailure {
            stage: ReplayStage::Exec,
            sprites_exec_404: thegn_svc::provider::is_sprites_exec_handshake_status(&e, 404),
            detail: format!(
                "{}; uploaded artifacts retained in {dir}",
                output_tail(&error_detail)
            ),
        })
    })?;
    if code != 0 {
        return Err(anyhow::Error::new(ReplayFailure {
            stage: ReplayStage::from_marker(&output).unwrap_or(ReplayStage::Exec),
            sprites_exec_404: false,
            detail: format!(
                "{}{}; uploaded artifacts retained in {dir}",
                ReplayStage::from_marker(&output)
                    .and_then(|_| {
                        output
                            .lines()
                            .find(|line| line.trim().starts_with("TG-PARITY-ERROR:"))
                    })
                    .map(|line| format!("{line}\n"))
                    .unwrap_or_default(),
                output_tail(&output)
            ),
        }));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        CaptureIncoherent, ReplayFailure, ReplayStage, WorktreeFingerprint, autonomous_refusal,
        capture, capture_coherent, degraded_note, failure_note, fingerprint,
        manifest_for_artifacts, nonempty, private_capture_dir, random_staging_dir,
        record_outcome_in, verify_uploaded_artifact,
    };
    use anyhow::Context as _;
    use thegn_core::db::Db;

    #[test]
    fn degraded_marker_round_trip() {
        let db = Db::open_memory().expect("in-memory db");
        let failed = Err(anyhow::anyhow!("boom"));
        record_outcome_in(&db, "/wt/a", &failed);
        let note = degraded_note(&db, "/wt/a")
            .expect("read marker")
            .expect("failed parity is marked");
        // The stored marker names the failed stage, not the raw error text.
        assert!(
            note.contains("parity capture or upload failed"),
            "got {note}"
        );
        assert!(!note.contains("boom"), "got {note}");
        assert!(
            degraded_note(&db, "/wt/b")
                .expect("read other worktree")
                .is_none()
        );

        record_outcome_in(&db, "/wt/a", &Ok(()));
        assert!(
            degraded_note(&db, "/wt/a")
                .expect("read cleared marker")
                .is_none()
        );
    }

    #[test]
    fn degraded_marker_redacts_transport_urls_and_remote_diagnostics() {
        let db = Db::open_memory().expect("in-memory db");
        let failed: anyhow::Result<()> = Err(anyhow::anyhow!(
            "request to https://sprites.example.invalid/fs/write?token=secret failed; remote: .env contents"
        ))
        .context("upload to staging directory /tmp/tg-parity-x failed");
        record_outcome_in(&db, "/wt/c", &failed);
        let note = degraded_note(&db, "/wt/c")
            .expect("read marker")
            .expect("failed parity is marked");
        assert!(
            note.contains("parity capture or upload failed"),
            "got {note}"
        );
        assert!(note.contains("origin checkout"), "got {note}");
        assert!(!note.contains("sprites.example.invalid"), "got {note}");
        assert!(!note.contains("token=secret"), "got {note}");
        assert!(!note.contains(".env contents"), "got {note}");
        assert!(
            note.len() < 200,
            "bounded note length {}, {note}",
            note.len()
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture invokes git to exercise worktree fingerprinting"
    )]
    fn capture_refuses_an_untracked_nested_repository() {
        let repo = tempfile::tempdir().unwrap();
        let run_git = |dir: &std::path::Path, args: &[&str]| {
            thegn_core::util::git_cmd(dir)
                .arg("-c")
                .arg("commit.gpgsign=false")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .output()
                .unwrap()
        };
        assert!(run_git(repo.path(), &["init", "-q"]).status.success());
        assert!(
            run_git(repo.path(), &["config", "user.name", "Parity Test"])
                .status
                .success()
        );
        assert!(
            run_git(
                repo.path(),
                &["config", "user.email", "parity@example.invalid"]
            )
            .status
            .success()
        );
        std::fs::write(repo.path().join("tracked.txt"), "one\n").unwrap();
        assert!(
            run_git(repo.path(), &["add", "tracked.txt"])
                .status
                .success()
        );
        assert!(
            run_git(repo.path(), &["commit", "-m", "initial"])
                .status
                .success()
        );

        // `git ls-files --others` reports this as the single entry `nested/`.
        let nested = repo.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        assert!(run_git(&nested, &["init", "-q"]).status.success());
        std::fs::write(nested.join("inner.txt"), "one\n").unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let error = match capture(repo.path(), tmp.path(), super::ParityMode::Full) {
            Ok(_) => panic!("capture must reject an untracked nested repository"),
            Err(error) => error,
        };
        assert!(
            error
                .to_string()
                .contains("nested repositories are not supported"),
            "got {error}"
        );
    }

    #[test]
    fn degraded_autonomous_refusal_table() {
        let worktree = "/wt/p";
        let clear = Ok(None);
        let marked = Ok(Some("n".to_owned()));
        let unreadable = Err(anyhow::anyhow!("database unavailable"));

        for autonomous in [false, true] {
            for (marker, refused) in [(&clear, false), (&marked, true), (&unreadable, true)] {
                let refusal = autonomous_refusal(autonomous, worktree, marker);
                assert_eq!(
                    refusal.is_some(),
                    autonomous && refused,
                    "autonomous={autonomous}, marker={marker:?}"
                );
                match (autonomous, marker) {
                    (true, Ok(Some(note))) => {
                        let reason = refusal.expect("degraded marker refuses");
                        assert!(reason.contains(worktree), "got {reason}");
                        assert!(reason.contains(note), "got {reason}");
                    }
                    (true, Err(_)) => {
                        let reason = refusal.expect("unreadable marker refuses");
                        assert!(reason.contains(worktree), "got {reason}");
                    }
                    (false, _) | (true, Ok(None)) => {}
                }
            }
        }
    }

    fn fingerprint_value(head: &str, digest: &str) -> WorktreeFingerprint {
        WorktreeFingerprint {
            head: Some(head.to_string()),
            status_sha256: digest.to_string(),
            tracked_sha256: digest.to_string(),
            untracked_sha256: digest.to_string(),
        }
    }

    #[test]
    fn capture_retries_once_then_succeeds_when_the_second_pass_is_stable() {
        let sequence = [
            fingerprint_value("a", "1"),
            fingerprint_value("b", "2"),
            fingerprint_value("c", "3"),
            fingerprint_value("c", "3"),
        ];
        let mut retry_probe_count = 0;
        let mut retry_capture_count = 0;
        let captured = capture_coherent(
            || {
                let value = sequence[retry_probe_count].clone();
                retry_probe_count += 1;
                Ok(value)
            },
            || {
                retry_capture_count += 1;
                Ok(retry_capture_count)
            },
        )
        .unwrap();
        assert_eq!(retry_probe_count, 4);
        assert_eq!(retry_capture_count, 2);
        assert_eq!(captured, 2);
    }

    #[test]
    fn capture_fails_typed_after_two_incoherent_passes() {
        let sequence = [
            fingerprint_value("a", "1"),
            fingerprint_value("b", "2"),
            fingerprint_value("c", "3"),
            fingerprint_value("d", "4"),
        ];
        let mut failure_probe_count = 0;
        let mut failure_capture_count = 0;
        let result = capture_coherent(
            || {
                let value = sequence[failure_probe_count].clone();
                failure_probe_count += 1;
                Ok(value)
            },
            || {
                failure_capture_count += 1;
                Ok(failure_capture_count)
            },
        );
        assert!(
            matches!(result, Err(error) if error.downcast_ref::<CaptureIncoherent>().is_some())
        );
        assert_eq!(failure_probe_count, 4);
        assert_eq!(failure_capture_count, 2);
    }

    #[test]
    fn stable_worktree_captures_once() {
        let stable = fingerprint_value("same-head", "same-status");
        let mut stable_probe_count = 0;
        let mut stable_capture_count = 0;
        let captured = capture_coherent(
            || {
                stable_probe_count += 1;
                Ok(stable.clone())
            },
            || {
                stable_capture_count += 1;
                Ok("captured")
            },
        )
        .unwrap();
        assert_eq!(stable_probe_count, 2);
        assert_eq!(stable_capture_count, 1);
        assert_eq!(captured, "captured");
    }

    #[test]
    fn failure_note_never_claims_origin_after_a_mutating_stage() {
        let expected = [
            (ReplayStage::Exec, "the sandbox checkout state is unknown"),
            (
                ReplayStage::Checkout,
                "the sandbox keeps the origin checkout",
            ),
            (
                ReplayStage::ArtifactValidation,
                "the sandbox keeps the origin checkout",
            ),
            (ReplayStage::Fetch, "the sandbox keeps the origin checkout"),
            (
                ReplayStage::Reset,
                "the sandbox checkout may be partly overlaid; re-create the sandbox before trusting it",
            ),
            (
                ReplayStage::Patch,
                "the sandbox checkout may be partly overlaid; re-create the sandbox before trusting it",
            ),
            (
                ReplayStage::Extraction,
                "the sandbox checkout may be partly overlaid; re-create the sandbox before trusting it",
            ),
            (
                ReplayStage::Cleanup,
                "parity was applied but its staged artifacts were left in the sandbox",
            ),
        ];
        for (stage, expected_note) in expected {
            let error = anyhow::Error::new(ReplayFailure {
                stage,
                detail: "fixture".to_string(),
                sprites_exec_404: false,
            });
            assert_eq!(failure_note(&error), expected_note, "stage {stage:?}");
        }
        assert_eq!(
            failure_note(&anyhow::anyhow!("upload failed")),
            "the sandbox keeps the origin checkout"
        );
    }

    #[test]
    fn uploaded_artifact_must_match_its_capture_manifest() {
        let bytes = b"private parity artifact";
        let manifest = manifest_for_artifacts(&[("patch".to_string(), bytes.to_vec())]);
        assert!(verify_uploaded_artifact("patch", &manifest[0], bytes).is_ok());
        let same_length_mismatch = b"PRIVATE parity artifact";
        assert_eq!(same_length_mismatch.len(), bytes.len());
        assert!(
            verify_uploaded_artifact("patch", &manifest[0], same_length_mismatch).is_err(),
            "same-length content changes must fail the digest check"
        );
        assert!(verify_uploaded_artifact("tar", &manifest[0], bytes).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn host_capture_directory_is_owner_only_when_created() {
        use std::os::unix::fs::PermissionsExt;

        let directory = private_capture_dir().unwrap();
        let mode = std::fs::metadata(directory.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture invokes git to exercise worktree fingerprinting"
    )]
    fn fingerprint_changes_when_an_untracked_file_appears() {
        let repo = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            thegn_core::util::git_cmd(repo.path())
                .arg("-c")
                .arg("commit.gpgsign=false")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .output()
                .unwrap()
        };
        assert!(run_git(&["init", "-q"]).status.success());
        assert!(
            run_git(&["config", "user.name", "Parity Test"])
                .status
                .success()
        );
        assert!(
            run_git(&["config", "user.email", "parity@example.invalid"])
                .status
                .success()
        );
        std::fs::write(repo.path().join("tracked.txt"), "one\n").unwrap();
        assert!(run_git(&["add", "tracked.txt"]).status.success());
        assert!(run_git(&["commit", "-m", "initial"]).status.success());

        let before = fingerprint(repo.path()).unwrap();
        std::fs::write(repo.path().join("untracked.txt"), "new\n").unwrap();
        let after = fingerprint(repo.path()).unwrap();
        assert_ne!(before, after);
        assert_eq!(before.head, after.head);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture invokes git to exercise worktree fingerprinting"
    )]
    fn fingerprint_changes_when_file_bytes_change_without_a_status_change() {
        let repo = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            thegn_core::util::git_cmd(repo.path())
                .arg("-c")
                .arg("commit.gpgsign=false")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .output()
                .unwrap()
        };
        assert!(run_git(&["init", "-q"]).status.success());
        assert!(
            run_git(&["config", "user.name", "Parity Test"])
                .status
                .success()
        );
        assert!(
            run_git(&["config", "user.email", "parity@example.invalid"])
                .status
                .success()
        );
        std::fs::write(repo.path().join("tracked.txt"), "one\n").unwrap();
        assert!(run_git(&["add", "tracked.txt"]).status.success());
        assert!(run_git(&["commit", "-m", "initial"]).status.success());

        // Dirty the file first: the first edit changes the status, so the
        // second edit is the one that changes bytes while the status stays put.
        std::fs::write(repo.path().join("tracked.txt"), "dirty one\n").unwrap();
        let tracked_before = fingerprint(repo.path()).unwrap();
        std::fs::write(repo.path().join("tracked.txt"), "dirty two\n").unwrap();
        let tracked_after = fingerprint(repo.path()).unwrap();
        assert_eq!(tracked_before.status_sha256, tracked_after.status_sha256);
        assert_ne!(tracked_before.tracked_sha256, tracked_after.tracked_sha256);

        std::fs::write(repo.path().join("untracked.txt"), "one\n").unwrap();
        let untracked_before = fingerprint(repo.path()).unwrap();
        std::fs::write(repo.path().join("untracked.txt"), "two\n").unwrap();
        let untracked_after = fingerprint(repo.path()).unwrap();
        assert_eq!(
            untracked_before.status_sha256,
            untracked_after.status_sha256
        );
        assert_ne!(
            untracked_before.untracked_sha256,
            untracked_after.untracked_sha256
        );
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture invokes git to exercise worktree fingerprinting"
    )]
    fn fingerprint_changes_when_untracked_file_mode_changes_without_a_status_change() {
        use std::os::unix::fs::PermissionsExt;

        let repo = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            thegn_core::util::git_cmd(repo.path())
                .arg("-c")
                .arg("commit.gpgsign=false")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .output()
                .unwrap()
        };
        assert!(run_git(&["init", "-q"]).status.success());
        assert!(
            run_git(&["config", "user.name", "Parity Test"])
                .status
                .success()
        );
        assert!(
            run_git(&["config", "user.email", "parity@example.invalid"])
                .status
                .success()
        );
        std::fs::write(repo.path().join("tracked.txt"), "tracked\n").unwrap();
        assert!(run_git(&["add", "tracked.txt"]).status.success());
        assert!(run_git(&["commit", "-m", "initial"]).status.success());

        let untracked = repo.path().join("untracked.sh");
        std::fs::write(&untracked, "#!/bin/sh\n").unwrap();
        let before = fingerprint(repo.path()).unwrap();
        std::fs::set_permissions(&untracked, std::fs::Permissions::from_mode(0o755)).unwrap();
        let after = fingerprint(repo.path()).unwrap();

        assert_eq!(before.status_sha256, after.status_sha256);
        assert_ne!(before.untracked_sha256, after.untracked_sha256);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture invokes git to exercise bundle path metadata"
    )]
    fn bundle_path_metadata_sees_git_atomic_replace() {
        let repo = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            thegn_core::util::git_cmd(repo.path())
                .arg("-c")
                .arg("commit.gpgsign=false")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .output()
                .unwrap()
        };
        assert!(run_git(&["init", "-q"]).status.success());
        assert!(
            run_git(&["config", "user.name", "Parity Test"])
                .status
                .success()
        );
        assert!(
            run_git(&["config", "user.email", "parity@example.invalid"])
                .status
                .success()
        );
        std::fs::write(repo.path().join("tracked.txt"), "one\n").unwrap();
        assert!(run_git(&["add", "tracked.txt"]).status.success());
        assert!(run_git(&["commit", "-m", "initial"]).status.success());

        let bundle = tempfile::Builder::new()
            .suffix(".bundle")
            .tempfile_in(repo.path())
            .unwrap();
        assert!(
            run_git(&[
                "bundle",
                "create",
                bundle.path().to_str().unwrap(),
                "HEAD",
                "--not",
                "--remotes"
            ])
            .status
            .success()
        );
        assert!(nonempty(bundle.path()));
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture invokes git to exercise the parity capture modes"
    )]
    fn working_tree_only_capture_skips_the_commit_bundle() {
        use super::{ParityMode, capture};
        let repo = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            thegn_core::util::git_cmd(repo.path())
                .arg("-c")
                .arg("commit.gpgsign=false")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .output()
                .unwrap()
        };
        assert!(run_git(&["init", "-q"]).status.success());
        assert!(
            run_git(&["config", "user.name", "Parity Test"])
                .status
                .success()
        );
        assert!(
            run_git(&["config", "user.email", "parity@example.invalid"])
                .status
                .success()
        );
        std::fs::write(repo.path().join("tracked.txt"), "one\n").unwrap();
        assert!(run_git(&["add", "tracked.txt"]).status.success());
        assert!(run_git(&["commit", "-m", "initial"]).status.success());
        std::fs::write(repo.path().join("tracked.txt"), "two\n").unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let full = capture(repo.path(), tmp.path(), ParityMode::Full).unwrap();
        assert!(full.has_bundle, "an unpushed commit rides the thin bundle");
        assert!(full.has_patch);

        let seeded = capture(repo.path(), tmp.path(), ParityMode::WorkingTreeOnly).unwrap();
        assert!(!seeded.has_bundle, "a bundle-seeded sandbox has the tip");
        assert!(seeded.has_patch, "the patch still rides");
        assert!(seeded.artifacts.iter().all(|(name, _)| name != "bundle"));
    }

    #[test]
    fn provisioning_warning_keeps_the_cause_chain() {
        let error = anyhow::anyhow!("connection reset by peer")
            .context("upload to staging directory /tmp/tg-parity-x failed");
        let warning = super::provisioning_warning(&error);
        assert!(
            warning.contains("upload to staging directory /tmp/tg-parity-x failed"),
            "got {warning}"
        );
        assert!(
            warning.contains("connection reset by peer"),
            "the cause is dropped: {warning}"
        );
    }

    #[test]
    fn oversized_artifacts_are_refused_before_upload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.tar");
        std::fs::write(&path, vec![7_u8; 4096]).unwrap();
        let error = super::read_artifact_capped("tar", &path, 1024).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("tar artifact"), "got {message}");
        assert!(message.contains("upload cap"), "got {message}");
        assert_eq!(
            super::read_artifact_capped("tar", &path, 4096)
                .unwrap()
                .len(),
            4096
        );
        assert!(super::ensure_artifact_fits("patch", 2, 1).is_err());
        assert!(
            super::ensure_artifact_fits(
                "bundle",
                256 * 1024 * 1024 + 1,
                super::MAX_UPLOAD_ARTIFACT_BYTES
            )
            .is_err(),
            "reject before allocating an artifact above Sprites' 256 MiB write limit"
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture invokes git to exercise the parity capture size cap"
    )]
    fn capture_refuses_an_untracked_tar_over_the_cap() {
        use super::{ParityMode, capture_capped};
        let repo = tempfile::tempdir().unwrap();
        assert!(
            thegn_core::util::git_cmd(repo.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["init", "-q"])
                .output()
                .unwrap()
                .status
                .success()
        );
        std::fs::write(repo.path().join("large.bin"), vec![1_u8; 64 * 1024]).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let error = capture_capped(repo.path(), tmp.path(), ParityMode::Full, 16 * 1024)
            .err()
            .expect("an untracked tar over the cap is refused");
        assert!(
            format!("{error:#}").contains("tar artifact"),
            "got {error:#}"
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture invokes git to exercise the tracked patch capture cap"
    )]
    fn capture_refuses_an_oversized_tracked_patch_before_loading_it() {
        use super::{ParityMode, capture_capped};
        let repo = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            thegn_core::util::git_cmd(repo.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .output()
                .unwrap()
        };
        assert!(run_git(&["init", "-q"]).status.success());
        assert!(
            run_git(&["config", "user.name", "Parity Test"])
                .status
                .success()
        );
        assert!(
            run_git(&["config", "user.email", "parity@example.invalid"])
                .status
                .success()
        );
        std::fs::write(repo.path().join("tracked.txt"), "initial\n").unwrap();
        assert!(run_git(&["add", "tracked.txt"]).status.success());
        assert!(run_git(&["commit", "-m", "initial"]).status.success());
        std::fs::write(repo.path().join("tracked.txt"), vec![b'x'; 64 * 1024]).unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let error = capture_capped(repo.path(), tmp.path(), ParityMode::Full, 1024)
            .err()
            .expect("an oversized tracked patch is refused");
        let message = format!("{error:#}");
        assert!(message.contains("patch artifact"), "got {message}");
        assert!(message.contains("upload cap"), "got {message}");
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture invokes git to exercise parity on an unborn HEAD"
    )]
    fn unborn_head_fingerprints_and_captures_staged_and_untracked_files() {
        use super::{ParityMode, capture};
        let repo = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            thegn_core::util::git_cmd(repo.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .output()
                .unwrap()
        };
        assert!(run_git(&["init", "-q"]).status.success());
        std::fs::write(repo.path().join("staged.txt"), "staged\n").unwrap();
        assert!(run_git(&["add", "staged.txt"]).status.success());
        std::fs::write(repo.path().join("untracked.txt"), "loose\n").unwrap();

        let print = fingerprint(repo.path()).expect("an unborn HEAD fingerprints");
        assert_eq!(print.head, None);

        let tmp = tempfile::tempdir().unwrap();
        for mode in [ParityMode::Full, ParityMode::WorkingTreeOnly] {
            let captured = capture(repo.path(), tmp.path(), mode).expect("an unborn HEAD captures");
            assert_eq!(captured.host_head, None);
            assert!(!captured.has_bundle, "no commits to bundle");
            let patch = String::from_utf8(
                captured
                    .artifacts
                    .iter()
                    .find(|(name, _)| name == "patch")
                    .expect("staged file rides the patch")
                    .1
                    .clone(),
            )
            .unwrap();
            assert!(patch.contains("staged.txt"), "got {patch}");
            assert!(captured.has_tar, "the untracked file rides the tar");
        }
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture invokes git to verify parity replay into an empty checkout"
    )]
    fn unborn_head_replay_restores_staged_and_untracked_contents() {
        use super::ParityMode;
        use thegn_core::syncstate::{manifest_for_bytes, replay_script_verified};

        let host = tempfile::tempdir().unwrap();
        let run_git = |cwd: &std::path::Path, args: &[&str]| {
            thegn_core::util::git_cmd(cwd)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .output()
                .unwrap()
        };
        assert!(run_git(host.path(), &["init", "-q"]).status.success());
        assert!(std::fs::write(host.path().join("staged.txt"), "staged contents\n").is_ok());
        assert!(
            run_git(host.path(), &["add", "staged.txt"])
                .status
                .success()
        );
        assert!(std::fs::write(host.path().join("loose.txt"), "untracked contents\n").is_ok());

        let tmp = tempfile::tempdir().unwrap();
        let captured = super::capture(host.path(), tmp.path(), ParityMode::Full).unwrap();
        let stage = tmp.path().join("stage");
        std::fs::create_dir(&stage).unwrap();
        for (name, bytes) in &captured.artifacts {
            std::fs::write(stage.join(name), bytes).unwrap();
        }
        let manifest = manifest_for_bytes(&captured.artifacts);

        let empty = tempfile::tempdir().unwrap();
        assert!(run_git(empty.path(), &["init", "-q"]).status.success());
        let script = replay_script_verified(
            empty.path().to_str().unwrap(),
            stage.to_str().unwrap(),
            &manifest,
            None,
            captured.has_patch,
            captured.has_tar,
            "replayed",
        );
        let output = std::process::Command::new("sh")
            .args(["-lc", &script])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "replay failed: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(
            std::fs::read_to_string(empty.path().join("staged.txt")).unwrap(),
            "staged contents\n"
        );
        assert_eq!(
            std::fs::read_to_string(empty.path().join("loose.txt")).unwrap(),
            "untracked contents\n"
        );
        assert!(!stage.exists(), "replay removes its staged artifacts");
    }

    #[test]
    fn untracked_file_hash_streams_content_and_length() {
        use sha2::{Digest, Sha256};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        let digest = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            let mut hasher = Sha256::new();
            super::hash_untracked_file(&mut hasher, &path).unwrap();
            hasher.finalize()
        };
        assert_eq!(digest(b"same"), digest(b"same"));
        assert_ne!(digest(b"same"), digest(b"diff"));
        assert_ne!(digest(b""), digest(b"\0"));
    }

    #[test]
    fn replay_failure_marker_identifies_its_typed_stage() {
        use super::{ReplayStage, ReplayStage::Patch};
        assert_eq!(
            ReplayStage::from_marker("TG-PARITY-ERROR:patch\n"),
            Some(Patch)
        );
        assert_eq!(ReplayStage::from_marker("unrelated output"), None);
    }

    #[test]
    fn output_tail_is_bounded_on_a_character_boundary() {
        let output = format!("{}🦀{}", "a".repeat(2047), "b".repeat(2045));
        let tail = super::output_tail(&output);
        assert!(tail.len() <= 2 * 1024);
        assert!(tail.starts_with('b'));
    }

    #[test]
    fn staging_dirs_are_random_and_never_the_fixed_stem() {
        let first = random_staging_dir().unwrap();
        let second = random_staging_dir().unwrap();
        for dir in [&first, &second] {
            let suffix = dir.strip_prefix("/tmp/tg-parity-").unwrap();
            assert_eq!(suffix.len(), 32);
            assert!(
                suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            );
            assert_ne!(dir.as_str(), "/tmp/tg-parity");
        }
        assert_ne!(first, second);
    }

    #[test]
    fn manifest_digests_match_uploaded_bytes() {
        use sha2::{Digest, Sha256};

        let artifacts = vec![
            ("patch".to_string(), b"patch bytes".to_vec()),
            ("tar".to_string(), b"tar bytes".to_vec()),
        ];
        let manifest = manifest_for_artifacts(&artifacts);
        assert_eq!(manifest.len(), artifacts.len());
        for ((name, bytes), entry) in artifacts.iter().zip(manifest) {
            assert_eq!(&entry.name, name);
            assert_eq!(entry.bytes, bytes.len() as u64);
            let expected = thegn_core::util::hex_lower(Sha256::digest(bytes));
            assert_eq!(entry.sha256, expected);
        }
    }

    /// A host worktree and its "sandbox" clone, both real repositories, with the
    /// sandbox reached through a local shell.
    struct Sandbox {
        root: tempfile::TempDir,
        fail_writes: std::cell::Cell<bool>,
        fail_exec: std::cell::Cell<bool>,
        writes: std::cell::Cell<usize>,
        /// Run in the sandbox just before the first staged write.
        on_write: std::cell::RefCell<Option<Box<dyn Fn()>>>,
    }

    impl super::ParityTransport for Sandbox {
        #[expect(clippy::disallowed_methods, reason = "test shell transport")]
        fn sh(
            &self,
            script: &str,
            _deadline: Option<std::time::Duration>,
        ) -> anyhow::Result<(i32, String)> {
            anyhow::ensure!(!self.fail_exec.get(), "exec refused");
            let mut command = std::process::Command::new("/bin/sh");
            command.arg("-c").arg(script);
            for var in thegn_core::util::GIT_ENV_VARS {
                command.env_remove(var);
            }
            let output = command.env("GIT_CONFIG_GLOBAL", "/dev/null").output()?;
            Ok((
                output.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&output.stdout).into_owned(),
            ))
        }

        fn write_private(&self, path: &str, bytes: &[u8]) -> anyhow::Result<()> {
            anyhow::ensure!(!self.fail_writes.get(), "upload refused");
            if let Some(hook) = self.on_write.borrow_mut().take() {
                hook();
            }
            self.writes.set(self.writes.get() + 1);
            Ok(std::fs::write(path, bytes)?)
        }

        fn read(&self, path: &str) -> anyhow::Result<Vec<u8>> {
            Ok(std::fs::read(path)?)
        }
    }

    #[expect(clippy::disallowed_methods, reason = "test fixture commands")]
    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let output = thegn_core::util::git_cmd(dir)
            .args(["-c", "user.email=t@example.com", "-c", "user.name=t"])
            .args(["-c", "commit.gpgsign=false"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    impl Sandbox {
        /// The host is one unpushed commit, one edit and one untracked file
        /// ahead of `origin`; the sandbox is a clean clone of `origin`.
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let origin = root.path().join("origin");
            std::fs::create_dir(&origin).unwrap();
            git(&origin, &["init", "-q", "-b", "main"]);
            std::fs::write(origin.join("tracked.txt"), "base\n").unwrap();
            git(&origin, &["add", "."]);
            git(&origin, &["commit", "-qm", "base"]);
            git(root.path(), &["clone", "-q", "origin", "host"]);
            git(root.path(), &["clone", "-q", "origin", "sandbox"]);
            let host = root.path().join("host");
            std::fs::write(host.join("committed.txt"), "committed\n").unwrap();
            git(&host, &["add", "."]);
            git(&host, &["commit", "-qm", "local"]);
            std::fs::write(host.join("tracked.txt"), "edited\n").unwrap();
            std::fs::write(host.join("untracked.txt"), "untracked\n").unwrap();
            Self {
                root,
                fail_writes: std::cell::Cell::new(false),
                fail_exec: std::cell::Cell::new(false),
                writes: std::cell::Cell::new(0),
                on_write: std::cell::RefCell::new(None),
            }
        }

        fn host(&self) -> std::path::PathBuf {
            self.root.path().join("host")
        }

        fn sandbox(&self) -> std::path::PathBuf {
            self.root.path().join("sandbox")
        }

        fn worktree(&self) -> String {
            self.host().to_string_lossy().into_owned()
        }

        fn workdir(&self) -> String {
            self.sandbox().to_string_lossy().into_owned()
        }

        /// The provisioning step: copy, record, and arm the retry on failure.
        fn provision(&self, db: &Db) -> anyhow::Result<()> {
            let result = super::copy_local_state(
                self,
                &self.worktree(),
                &self.workdir(),
                super::ParityMode::Full,
                None,
            );
            record_outcome_in(db, &self.worktree(), &result);
            if result.is_err() {
                super::arm_retry_in(db, self, "sb", &self.worktree(), &self.workdir()).unwrap();
            }
            result
        }

        fn provision_failing(&self, db: &Db) {
            self.fail_writes.set(true);
            self.provision(db).unwrap_err();
            self.fail_writes.set(false);
        }

        fn open(&self, db: &Db) -> super::RetryOutcome {
            super::retry_on_open_in(db, self, "sb", &self.worktree(), &self.workdir()).unwrap()
        }

        fn shown(&self, db: &Db) -> Option<String> {
            super::uncopied_message(db, &self.worktree())
        }

        fn assert_matches_host(&self) {
            assert_eq!(
                git(&self.sandbox(), &["rev-parse", "HEAD"]),
                git(&self.host(), &["rev-parse", "HEAD"])
            );
            for name in ["tracked.txt", "committed.txt", "untracked.txt"] {
                assert_eq!(
                    std::fs::read_to_string(self.sandbox().join(name)).unwrap(),
                    std::fs::read_to_string(self.host().join(name)).unwrap(),
                    "{name}"
                );
            }
        }

        fn no_saved_state(&self, db: &Db) -> bool {
            use thegn_core::store::WorkspaceStore as _;
            [super::DEGRADED_SCOPE, super::RETRY_SCOPE]
                .iter()
                .all(|scope| db.get_ui_state(scope, &self.worktree()).unwrap().is_none())
        }
    }

    #[test]
    fn a_failed_copy_is_retried_after_a_restart_and_clears_the_state() {
        let sandbox = Sandbox::new();
        let path = sandbox.root.path().join("state.db");
        {
            let db = Db::open_at(&path).unwrap();
            sandbox.provision_failing(&db);
        }
        let db = Db::open_at(&path).unwrap();
        let shown = sandbox.shown(&db).expect("visible after a restart");
        assert!(
            shown.starts_with("local changes were not copied"),
            "{shown}"
        );

        let outcome = sandbox.open(&db);
        assert!(
            matches!(outcome, super::RetryOutcome::Copied),
            "{outcome:?}"
        );
        sandbox.assert_matches_host();
        assert!(sandbox.no_saved_state(&db));
        assert!(matches!(sandbox.open(&db), super::RetryOutcome::NotPending));
    }

    #[test]
    fn a_successful_copy_leaves_no_state_behind() {
        let sandbox = Sandbox::new();
        let db = Db::open_memory().unwrap();
        sandbox.provision(&db).unwrap();
        sandbox.assert_matches_host();
        assert!(sandbox.no_saved_state(&db));

        // A later clean provision also drops the leftovers of a failed one.
        let sandbox = Sandbox::new();
        sandbox.provision_failing(&db);
        assert!(!sandbox.no_saved_state(&db));
        sandbox.provision(&db).unwrap();
        assert!(sandbox.no_saved_state(&db));
    }

    #[test]
    fn a_changed_sandbox_is_never_overwritten() {
        type Change = fn(&std::path::Path);
        let changes: [(&str, Change); 4] = [
            ("untracked file", |dir| {
                std::fs::write(dir.join("untracked.txt"), "sandbox work\n").unwrap();
            }),
            ("edit", |dir| {
                std::fs::write(dir.join("tracked.txt"), "sandbox work\n").unwrap();
            }),
            ("commit", |dir| {
                std::fs::write(dir.join("tracked.txt"), "sandbox work\n").unwrap();
                git(dir, &["commit", "-qam", "sandbox work"]);
            }),
            ("branch switch", |dir| {
                git(dir, &["checkout", "-q", "-b", "sandbox-work"]);
            }),
        ];
        let snapshot = |dir: &std::path::Path| {
            (
                git(dir, &["rev-parse", "HEAD"]),
                git(dir, &["symbolic-ref", "HEAD"]),
                git(dir, &["status", "--porcelain", "-uall"]),
                std::fs::read_to_string(dir.join("tracked.txt")).unwrap(),
                std::fs::read_to_string(dir.join("untracked.txt")).ok(),
            )
        };
        for (what, change) in changes {
            // Changed before the open: nothing is even uploaded.
            let sandbox = Sandbox::new();
            let db = Db::open_memory().unwrap();
            sandbox.provision_failing(&db);
            change(&sandbox.sandbox());
            let before = snapshot(&sandbox.sandbox());
            for _ in 0..2 {
                let outcome = sandbox.open(&db);
                assert!(
                    matches!(
                        outcome,
                        super::RetryOutcome::Changed | super::RetryOutcome::NotPending
                    ),
                    "{what}: {outcome:?}"
                );
            }
            assert_eq!(sandbox.writes.get(), 0, "{what}");
            assert_eq!(snapshot(&sandbox.sandbox()), before, "{what}");
            assert!(sandbox.shown(&db).is_some(), "{what}");

            // Changed while the retry was uploading: the replay itself refuses.
            let sandbox = Sandbox::new();
            sandbox.provision_failing(&db);
            let dir = sandbox.sandbox();
            *sandbox.on_write.borrow_mut() = Some(Box::new(move || change(&dir)));
            let outcome = sandbox.open(&db);
            assert!(
                matches!(outcome, super::RetryOutcome::Changed),
                "{what}: {outcome:?}"
            );
            assert!(sandbox.writes.get() > 0, "{what}");
            let after = snapshot(&sandbox.sandbox());
            let expected = Sandbox::new();
            change(&expected.sandbox());
            assert_eq!(after.2, snapshot(&expected.sandbox()).2, "{what}");
            assert_eq!(after.3, snapshot(&expected.sandbox()).3, "{what}");
            assert!(!sandbox.sandbox().join("committed.txt").exists(), "{what}");
            assert!(sandbox.shown(&db).is_some(), "{what}");
        }
    }

    #[test]
    fn a_failed_retry_is_not_repeated_but_an_unreachable_sandbox_keeps_it() {
        let sandbox = Sandbox::new();
        let db = Db::open_memory().unwrap();
        sandbox.provision_failing(&db);

        sandbox.fail_exec.set(true);
        assert!(matches!(
            sandbox.open(&db),
            super::RetryOutcome::Unchecked(_)
        ));
        sandbox.fail_exec.set(false);

        sandbox.fail_writes.set(true);
        assert!(matches!(sandbox.open(&db), super::RetryOutcome::Failed(_)));
        sandbox.fail_writes.set(false);
        assert!(matches!(sandbox.open(&db), super::RetryOutcome::NotPending));
        assert!(sandbox.shown(&db).is_some());
        assert!(!sandbox.sandbox().join("committed.txt").exists());
    }

    #[test]
    fn a_checkout_left_dirty_by_the_failure_is_never_armed() {
        let sandbox = Sandbox::new();
        let db = Db::open_memory().unwrap();
        std::fs::write(sandbox.sandbox().join("half.txt"), "half\n").unwrap();
        sandbox.provision_failing(&db);
        assert!(matches!(sandbox.open(&db), super::RetryOutcome::NotPending));
        assert!(sandbox.shown(&db).is_some());
    }

    #[test]
    fn a_retry_carries_commits_the_host_made_and_pushed_since() {
        let sandbox = Sandbox::new();
        let db = Db::open_memory().unwrap();
        sandbox.provision_failing(&db);
        // Now on the host's remote-tracking refs, but not in the sandbox.
        git(&sandbox.host(), &["commit", "-qam", "later"]);
        git(
            &sandbox.host(),
            &["push", "-q", "origin", "HEAD:refs/heads/pushed"],
        );
        std::fs::write(sandbox.host().join("tracked.txt"), "edited again\n").unwrap();
        let outcome = sandbox.open(&db);
        assert!(
            matches!(outcome, super::RetryOutcome::Copied),
            "{outcome:?}"
        );
        sandbox.assert_matches_host();
    }

    #[test]
    fn a_retry_belongs_to_the_sandbox_that_failed() {
        let sandbox = Sandbox::new();
        let db = Db::open_memory().unwrap();
        sandbox.provision_failing(&db);
        let outcome = super::retry_on_open_in(
            &db,
            &sandbox,
            "other",
            &sandbox.worktree(),
            &sandbox.workdir(),
        )
        .unwrap();
        assert!(matches!(outcome, super::RetryOutcome::NotPending));
        assert_eq!(sandbox.writes.get(), 0);
    }
}
