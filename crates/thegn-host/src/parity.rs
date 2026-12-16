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
use thegn_core::syncstate::{ReplayStage, manifest_for_bytes as manifest_for_artifacts};

use crate::agent::block_on_provider;

const DEGRADED_SCOPE: &str = "parity_degraded";

/// Which parts of the local worktree [`apply_local_parity_mode`] carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParityMode {
    /// The origin-clone transport: unpushed commits ride a thin bundle (its
    /// prerequisites are the remote-tracking tips the clone already has), plus
    /// the patch and the untracked tar.
    Full,
    /// The bundle-seed transport: the sandbox was seeded with the branch tip
    /// itself, so only the uncommitted patch and the untracked tar are carried.
    /// A thin bundle would be wrong here: a bundle-seeded repository has no
    /// remote-tracking refs to satisfy its prerequisites.
    WorkingTreeOnly,
}

impl ParityMode {
    fn carries_commits(self) -> bool {
        matches!(self, ParityMode::Full)
    }
}

fn record_outcome_in(db: &Db, worktree: &str, result: &anyhow::Result<()>) {
    let stored = match result {
        Ok(()) => db.del_ui_state(DEGRADED_SCOPE, worktree),
        Err(error) => db.set_ui_state(
            DEGRADED_SCOPE,
            worktree,
            &format!("{}; {}", failure_summary(error), failure_note(error)),
        ),
    };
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
            "local parity for {worktree} failed earlier ({note}); autonomous agents are refused on this worktree until a later provision applies parity cleanly (re-open the worktree after fixing it, or re-create its sandbox)"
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
    patch: Option<Vec<u8>>,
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
    let tracked = git_cmd(wt).args(["diff", "HEAD", "--binary"]).output()?;
    anyhow::ensure!(
        tracked.status.success(),
        "git diff failed while fingerprinting worktree"
    );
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
        tracked_sha256: lower_hex(&Sha256::digest(tracked.stdout)),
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
        let bytes = std::fs::read(&full_path)
            .with_context(|| format!("could not read untracked file {:?}", relative))?;
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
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

#[expect(clippy::disallowed_methods, reason = "off-loop provisioning path")]
fn capture(wt: &Path, tmp: &Path, mode: ParityMode) -> anyhow::Result<Capture> {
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
    let unpushed = if mode.carries_commits() {
        let output = git_cmd(wt)
            .args(["rev-list", "HEAD", "--not", "--remotes"])
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "git rev-list failed during parity capture"
        );
        !output.stdout.is_empty()
    } else {
        false
    };
    let has_bundle = if unpushed {
        let output = git_cmd(wt)
            .args(["bundle", "create"])
            .arg(bundle_file.path())
            .args(["HEAD", "--not", "--remotes"])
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
    let patch_output = git_cmd(wt).args(["diff", "HEAD", "--binary"]).output()?;
    anyhow::ensure!(
        patch_output.status.success(),
        "git diff failed during parity capture"
    );
    let patch = (!patch_output.stdout.is_empty()).then_some(patch_output.stdout);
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
        artifacts.push(("bundle".to_string(), std::fs::read(bundle_file.path())?));
    }
    if let Some(patch_bytes) = &patch {
        artifacts.push(("patch".to_string(), patch_bytes.clone()));
    }
    if has_tar {
        artifacts.push(("tar".to_string(), std::fs::read(tar_file.path())?));
    }
    Ok(Capture {
        host_head,
        has_bundle,
        patch,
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
        Some(ReplayStage::Exec) => "parity replay failed",
        None => "parity capture or upload failed",
    }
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
    mode: ParityMode,
) -> anyhow::Result<()> {
    use thegn_core::syncstate::{replay_script_verified, stage_dir_script, staged_artifact_path};
    let wt = Path::new(wt_host);
    if !wt.join(".git").exists() {
        // No git metadata (a bare directory) — nothing to mirror.
        return Ok(());
    }
    let tmp = private_capture_dir()?;
    let captured = capture_coherent(|| fingerprint(wt), || capture(wt, tmp.path(), mode))?;
    if !captured.has_bundle && captured.patch.is_none() && !captured.has_tar {
        // Clean working tree with nothing unpushed — the origin clone is parity.
        return Ok(());
    }

    let dir = random_staging_dir()?;
    let create_script = stage_dir_script(&dir);
    let create_argv = vec!["/bin/sh".to_string(), "-lc".to_string(), create_script];
    let (code, output) =
        block_on_provider(|| async { provider.run_exec(id, &create_argv, None, exec_env).await })
            .map_err(|error| {
            anyhow::Error::new(ReplayFailure {
                stage: ReplayStage::ArtifactValidation,
                sprites_exec_404: thegn_svc::provider::is_sprites_exec_handshake_status(
                    &error, 404,
                ),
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
        block_on_provider(|| async { provider.write_private(id, &dst, bytes).await })
            .with_context(|| format!("private upload to staging directory {dir} failed"))?;
        let uploaded = block_on_provider(|| async { provider.read(id, &dst).await })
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
        captured.patch.is_some(),
        captured.has_tar,
        "local parity applied",
    );
    let argv = vec!["/bin/sh".to_string(), "-lc".to_string(), script];
    let (code, output) =
        block_on_provider(|| async { provider.run_exec(id, &argv, None, exec_env).await })
            .map_err(|e| {
                let error_detail = e.to_string();
                anyhow::Error::new(ReplayFailure {
                    stage: ReplayStage::Exec,
                    sprites_exec_404: thegn_svc::provider::is_sprites_exec_handshake_status(
                        &e, 404,
                    ),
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
        assert!(full.patch.is_some());

        let seeded = capture(repo.path(), tmp.path(), ParityMode::WorkingTreeOnly).unwrap();
        assert!(!seeded.has_bundle, "a bundle-seeded sandbox has the tip");
        assert!(seeded.patch.is_some(), "the patch still rides");
        assert!(seeded.artifacts.iter().all(|(name, _)| name != "bundle"));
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
}
