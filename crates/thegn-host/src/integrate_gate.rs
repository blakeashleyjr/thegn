//! Verified local gate workspace preparation (THE-597).
//!
//! No implicit checkout repair or global Git pruning. A refused/stale gate is
//! retained for explicit operator inspection. Pins/rechecks are not a lease
//! against arbitrary concurrent same-UID filesystem mutation.

#[cfg(test)]
use super::gate_base_for_repo;
use super::{GateErrorClass, GatePhase, GateVerdict, gate_base, tail};
use crate::gate_sandbox::GateExec;
use crate::platform::gate_path::{Directory, Lock, Regular, read_regular};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use thegn_core::config::MergeQueueConfig;
use thegn_core::{gate, util};

#[cfg(test)]
#[path = "integrate_gate_tests.rs"]
mod tests;

// Unknown child wait ownership poisons all further attempts in this process,
// including throwaway workspaces. Already admitted concurrent work is not a
// global transaction and is not cancelled by this flag.
static MATERIALIZATION_POISONED: AtomicBool = AtomicBool::new(false);
type WaitChild = fn(&mut std::process::Child) -> std::io::Result<std::process::ExitStatus>;

#[expect(
    clippy::disallowed_methods,
    reason = "gate preparation runs on its background worker; retain writing lease until wait completes"
)]
fn wait_materialization_child(
    child: &mut std::process::Child,
) -> std::io::Result<std::process::ExitStatus> {
    child.wait()
}

fn materialization_available(poisoned: &AtomicBool) -> Result<()> {
    ensure!(
        !poisoned.load(Ordering::Acquire),
        "gate materialization wait ownership unknown; restart and inspect retained state"
    );
    Ok(())
}

struct FreshIndex {
    parent: Directory,
    path: PathBuf,
    file: Option<Regular>,
}

impl FreshIndex {
    fn new(parent: &Directory) -> Result<Self> {
        parent.verify()?;
        let temporary = tempfile::Builder::new()
            .prefix("materialize-")
            .tempdir_in(parent.path())?;
        let directory = Directory::open(temporary.path(), Some(temporary.path()))?;
        let path = directory.path().join("index");
        ensure!(
            !path.try_exists()?,
            "private materialization index unexpectedly exists"
        );
        // Git may create index/lock files. Never recursively remove uncertain
        // state on an error, especially when a child's wait state is unknown.
        let path = temporary.keep().join("index");
        Ok(Self {
            parent: directory,
            path,
            file: None,
        })
    }

    fn verify(&self) -> Result<()> {
        self.parent.verify()?;
        if let Some(file) = &self.file {
            file.verify()?;
        }
        Ok(())
    }

    fn cleanup(self) -> Result<()> {
        self.verify()?;
        self.file
            .context("private materialization index unavailable")?
            .remove_verified()?;
        self.parent.verify()?;
        std::fs::remove_dir(self.parent.path())
            .context("private materialization directory is not empty; retained")?;
        Ok(())
    }
}

struct Checkout {
    worktree: Directory,
    admin: Directory,
    gitfile: String,
    backlink: String,
    commondir: String,
}

fn path_line(value: &str) -> Result<&str> {
    let line = value.strip_suffix('\n').unwrap_or(value);
    ensure!(
        !line.is_empty() && !line.contains(['\n', '\r', '\0']),
        "unsupported Git identity path"
    );
    Ok(line)
}

fn resolve_path(base: &Path, value: &str) -> Result<PathBuf> {
    // Parse the supplied value BEFORE joining it to the physically pinned base.
    // Collapsing a supplied `normal/..` would skip a possible symlink that Git
    // itself follows, proving a different directory from the one Git will use.
    let value = path_line(value)?;
    let absolute = Path::new(value).is_absolute();
    let raw = if absolute {
        value
            .strip_prefix('/')
            .context("unsupported absolute Git identity path")?
    } else {
        value
    };
    ensure!(
        !raw.split('/').any(|part| part.is_empty() || part == "."),
        "noncanonical Git identity path refused"
    );
    let mut result = if absolute {
        PathBuf::from("/")
    } else {
        base.to_path_buf()
    };
    let mut supplied_normal = false;
    for part in Path::new(raw).components() {
        match part {
            Component::Normal(_) => {
                supplied_normal = true;
                result.push(part.as_os_str());
            }
            Component::ParentDir => {
                ensure!(
                    !absolute && !supplied_normal,
                    "parent traversal after a Git path component is refused"
                );
                ensure!(result.pop(), "invalid Git identity parent");
            }
            _ => anyhow::bail!("unsupported Git identity path"),
        }
    }
    ensure!(result.is_absolute(), "Git identity path is not absolute");
    Ok(result)
}

fn gitfile_path(worktree: &Path, contents: &str) -> Result<PathBuf> {
    let value = contents
        .strip_prefix("gitdir: ")
        .context("not a linked worktree gitfile")?;
    ensure!(
        Path::new(path_line(value)?).is_absolute(),
        "gitfile path must be absolute and canonical"
    );
    resolve_path(worktree, value)
}

struct Repository {
    root: Directory,
    admin: Directory,
    common: Directory,
    gitfile: Option<String>,
    commondir: Option<String>,
}

impl Repository {
    fn capture(repo: &Path) -> Result<Self> {
        let root = Directory::open(repo, None)?;
        let path = repo.join(".git");
        let meta =
            std::fs::symlink_metadata(&path).context("repository Git identity unavailable")?;
        let (admin, gitfile) = if meta.is_dir() {
            (Directory::open(&path, None)?, None)
        } else {
            let text = read_regular(&path)?;
            (
                Directory::open(&gitfile_path(repo, &text)?, None)?,
                Some(text),
            )
        };
        let path = admin.path().join("commondir");
        let commondir = optional_identity(&path)?;
        let common = Directory::open(
            &match &commondir {
                Some(text) => resolve_path(admin.path(), text)?,
                None => admin.path().to_owned(),
            },
            None,
        )?;
        let this = Self {
            root,
            admin,
            common,
            gitfile,
            commondir,
        };
        this.verify()?;
        Ok(this)
    }

    fn path(&self) -> &Path {
        self.root.path()
    }

    fn verify(&self) -> Result<()> {
        self.root.verify()?;
        self.admin.verify()?;
        self.common.verify()?;
        if let Some(text) = &self.gitfile {
            ensure!(
                read_regular(&self.root.path().join(".git"))? == *text,
                "root repository gitfile association changed"
            );
        } else {
            ensure!(
                std::fs::symlink_metadata(self.root.path().join(".git"))?.is_dir(),
                "root repository Git directory changed"
            );
        }
        ensure!(
            optional_identity(&self.admin.path().join("commondir"))? == self.commondir,
            "root repository common-directory association changed"
        );
        Ok(())
    }
}

fn optional_identity(path: &Path) -> Result<Option<String>> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(Some(read_regular(path)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn detached_head(admin: &Path) -> Result<String> {
    let head = read_regular(&admin.join("HEAD"))?;
    let head = path_line(&head)?;
    ensure!(
        matches!(head.len(), 40 | 64) && head.bytes().all(|b| b.is_ascii_hexdigit()),
        "gate checkout is not detached at a complete object ID"
    );
    Ok(head.to_owned())
}

/// Only fixed, read-only probes use the shared cleanup/gate capture budget.
/// Do not put configured setup/gate commands through this policy wrapper.
fn probe(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut command = gate_git(root);
    command
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
        ])
        .args(args);
    // Config stderr can contain configuration values. Do not publish those as
    // diagnostics; an unreadable/oversized/timed-out probe is always a hold.
    crate::bounded_git_probe::capture(command, None, "gate admission").map_err(|_| {
        anyhow::anyhow!("gate read-only Git probe unavailable or exceeded safety bound")
    })
}

fn index_matches(root: &Path, oid: &str) -> Result<()> {
    let changed = probe(
        root,
        &["diff-index", "--cached", "--name-only", "-z", oid, "--"],
    )?;
    let paths = changed.iter().filter(|byte| **byte == 0).count();
    ensure!(
        paths == 0,
        "gate changed the checkout's index: {paths} path(s) differ from the pinned commit"
    );
    Ok(())
}

/// Setup and gate commands may prepare external caches, but they cannot leave
/// undeclared inputs in the source checkout. Generated files belong in an
/// explicitly configured output or cache root outside the worktree.
fn verify_no_workspace_inputs(root: &Path) -> Result<()> {
    // `ls-files --others` reads only the work tree and ignore rules. `git status`
    // would also re-hash stat-dirty tracked files, running configured clean
    // filters; the gate promises never to run filters outside materialization,
    // and tracked content is verified separately by the snapshot check.
    // Untracked, then ignored (`--others` alone hides ignored paths).
    for extra in [
        &["--exclude-standard"][..],
        &["--ignored", "--exclude-standard"][..],
    ] {
        let mut args = vec!["ls-files", "-z", "--others"];
        args.extend_from_slice(extra);
        let found = probe(root, &args)?;
        ensure!(
            found.is_empty(),
            "gate setup left untracked or ignored workspace inputs"
        );
    }
    Ok(())
}

/// A pinned OID must mean its original object, not a mutable replacement ref.
/// Keep this consistent for probes, preparation and fresh-index materialization.
fn gate_git(root: &Path) -> std::process::Command {
    let mut command = util::git_cmd(root);
    command.env("GIT_NO_REPLACE_OBJECTS", "1");
    command
}

#[expect(
    clippy::disallowed_methods,
    reason = "existing gate preparation runs off-loop; captured-output/deadline work remains THE-601"
)]
fn gate_git_ok(root: &Path, args: &[&str]) -> bool {
    gate_git(root)
        .args(args)
        .output()
        .is_ok_and(|output| output.status.success())
}

fn admit_config(bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    ensure!(
        bytes.is_empty() || bytes.ends_with(&[0]),
        "incomplete Git configuration probe"
    );
    for record in bytes[..bytes.len() - 1].split(|byte| *byte == 0) {
        let (key, value) = match record.iter().position(|byte| *byte == b'\n') {
            Some(at) => (&record[..at], Some(&record[at + 1..])),
            None => (record, None), // a valueless boolean means true
        };
        ensure!(!key.is_empty(), "invalid Git configuration probe");
        let key = key.to_ascii_lowercase();
        if matches!(
            key.as_slice(),
            b"core.sparsecheckout" | b"core.sparsecheckoutcone" | b"index.sparse"
        ) {
            // Conservatively accept only explicit familiar false spellings.
            // Unknown/noncanonical values are not repaired or normalized.
            let false_value = value.is_some_and(|value| {
                matches!(
                    value.to_ascii_lowercase().as_slice(),
                    b"" | b"false" | b"no" | b"off" | b"0"
                )
            });
            ensure!(
                false_value,
                "sparse Git configuration is unsupported for gates"
            );
        }
        // Gate materialization preserves operator-authorized Git filters, like
        // configured setup/hooks. Cleanup's stricter no-filter policy is separate.
    }
    Ok(())
}

fn admit_index(bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    ensure!(
        bytes.is_empty() || bytes.ends_with(&[0]),
        "incomplete Git index probe"
    );
    for record in bytes[..bytes.len() - 1].split(|byte| *byte == 0) {
        // H is an ordinary cached entry. S and lowercase variants hide
        // skip-worktree/assume-unchanged state; unmerged/unknown tags also hold.
        ensure!(
            record.starts_with(b"H ") && record.len() > 2,
            "hidden, unmerged or unsupported Git index state is refused for gates"
        );
    }
    Ok(())
}

fn admit_materialization(root: &Path, index: bool) -> Result<()> {
    admit_config(&probe(root, &["config", "--null", "--includes", "--list"])?)?;
    if index {
        admit_index(&probe(root, &["ls-files", "--cached", "-v", "-z"])?)?;
    }
    Ok(())
}

impl Checkout {
    fn capture(worktree: &Path, common: &Path) -> Result<Self> {
        let worktree = Directory::open(worktree, None)?;
        let gitfile = read_regular(&worktree.path().join(".git"))?;
        let admin_path = gitfile_path(worktree.path(), &gitfile)?;
        ensure!(
            admin_path.parent() == Some(common.join("worktrees").as_path()),
            "gate checkout belongs to a different repository"
        );
        let admin = Directory::open(&admin_path, None)?;
        let backlink = read_regular(&admin_path.join("gitdir"))?;
        ensure!(
            Path::new(path_line(&backlink)?) == worktree.path().join(".git"),
            "gate registration does not point to this checkout"
        );
        let commondir = read_regular(&admin_path.join("commondir"))?;
        ensure!(
            resolve_path(&admin_path, &commondir)? == common,
            "gate common directory changed"
        );
        detached_head(&admin_path)?;
        Ok(Self {
            worktree,
            admin,
            gitfile,
            backlink,
            commondir,
        })
    }

    fn verify(&self, expected_oid: Option<&str>) -> Result<()> {
        self.worktree.verify()?;
        self.admin.verify()?;
        ensure!(
            read_regular(&self.worktree.path().join(".git"))? == self.gitfile
                && read_regular(&self.admin.path().join("gitdir"))? == self.backlink
                && read_regular(&self.admin.path().join("commondir"))? == self.commondir,
            "gate linked registration changed"
        );
        let head = detached_head(self.admin.path())?;
        ensure!(
            expected_oid.is_none_or(|oid| oid == head),
            "gate HEAD no longer matches the pinned commit"
        );
        Ok(())
    }
}

/// A validated Git worktree registration retained before its checkout tree is
/// removed. The admin directory is deleted only after the caller removes the
/// matching worktree through its retained directory identity.
pub(super) struct ScratchRegistration {
    admin: Directory,
}

impl ScratchRegistration {
    pub(super) fn path(&self) -> &Path {
        self.admin.path()
    }

    pub(super) fn remove(self) -> Result<()> {
        self.admin.remove_tree()?;
        Ok(())
    }
}

pub(super) fn capture_scratch_registration(
    repo_root: &Path,
    worktree: &Path,
) -> Result<ScratchRegistration> {
    let repo_root = std::fs::canonicalize(repo_root)?;
    let repository = Repository::capture(&repo_root)?;
    let checkout = Checkout::capture(worktree, repository.common.path())?;
    Ok(ScratchRegistration {
        admin: checkout.admin,
    })
}

struct Workspace {
    repo: Repository,
    common: Directory,
    parent: Directory,
    lock: Option<Lock>,
    checkout: Checkout,
    oid: String,
    tracked_snapshot: Option<TrackedSnapshot>,
    target: Option<PathBuf>,
    target_private: bool,
    temporary_parent: Option<PathBuf>,
    /// Where the setup and gate commands run, resolved once per gate run
    /// before preparation (THE-2200), so setup and gate share one spec.
    exec: GateExec,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TrackedKind {
    Regular,
    Symlink,
    Gitlink,
    Other,
}

#[derive(Debug, Eq, PartialEq)]
struct TrackedPathSnapshot {
    path: PathBuf,
    kind: TrackedKind,
    digest: Option<[u8; 32]>,
    executable: Option<bool>,
}

#[derive(Debug)]
struct TrackedSnapshot {
    paths: Vec<TrackedPathSnapshot>,
}

impl TrackedSnapshot {
    fn capture(root: &Path) -> Result<Self> {
        let entries = probe(root, &["ls-files", "-z", "--stage"])?;
        ensure!(
            entries.is_empty() || entries.ends_with(&[0]),
            "tracked-path probe returned an incomplete record"
        );
        if entries.is_empty() {
            return Ok(Self { paths: Vec::new() });
        }
        let mut paths = Vec::new();
        for record in entries[..entries.len().saturating_sub(1)].split(|byte| *byte == 0) {
            ensure!(
                !record.is_empty(),
                "tracked-path probe returned an empty record"
            );
            let tab = record
                .iter()
                .position(|byte| *byte == b'\t')
                .context("tracked-path probe returned a malformed index entry")?;
            let metadata = std::str::from_utf8(&record[..tab])
                .context("tracked-path probe returned invalid index metadata")?;
            let mut fields = metadata.split(' ');
            let mode = fields.next().context("tracked index mode unavailable")?;
            let _oid = fields.next().context("tracked index object unavailable")?;
            let stage = fields.next().context("tracked index stage unavailable")?;
            ensure!(
                fields.next().is_none() && stage == "0",
                "tracked-path probe returned a non-stage-zero index entry"
            );
            let path = std::str::from_utf8(&record[tab + 1..])
                .context("tracked path is not valid UTF-8; refusing ambiguous snapshot")?;
            let path = PathBuf::from(path);
            ensure!(
                !path.as_os_str().is_empty()
                    && path
                        .components()
                        .all(|component| matches!(component, Component::Normal(_))),
                "tracked path is not a safe worktree-relative path"
            );
            let gitlink = match mode {
                "100644" | "100755" | "120000" => false,
                "160000" => true,
                _ => anyhow::bail!("unsupported tracked path mode {mode}"),
            };
            let (kind, digest, executable) = tracked_path_digest(root, &path, gitlink)?;
            ensure!(
                kind != TrackedKind::Other && (!gitlink || kind == TrackedKind::Gitlink),
                "tracked path has an unexpected filesystem type: {}",
                path.display()
            );
            paths.push(TrackedPathSnapshot {
                path,
                kind,
                digest,
                executable,
            });
        }
        Ok(Self { paths })
    }

    fn verify(&self, root: &Path) -> Result<()> {
        let mut changed = Vec::new();
        for expected in &self.paths {
            match tracked_path_digest(root, &expected.path, expected.kind == TrackedKind::Gitlink) {
                Ok((kind, digest, executable))
                    if kind == expected.kind
                        && digest == expected.digest
                        && executable == expected.executable => {}
                _ => changed.push(format!("{:?}", expected.path)),
            }
        }
        ensure!(
            changed.is_empty(),
            "gate changed {} tracked file(s) under test: {}",
            changed.len(),
            changed
                .iter()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        );
        Ok(())
    }
}

fn tracked_path_digest(
    root: &Path,
    path: &Path,
    gitlink: bool,
) -> Result<(TrackedKind, Option<[u8; 32]>, Option<bool>)> {
    let mut current = root.to_path_buf();
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            anyhow::bail!("tracked path is not worktree-relative")
        };
        current.push(name);
        if components.peek().is_some() {
            let metadata = std::fs::symlink_metadata(&current)?;
            ensure!(
                metadata.file_type().is_dir(),
                "tracked path parent is not a directory: {}",
                current.display()
            );
        }
    }
    let metadata = std::fs::symlink_metadata(&current)?;
    let file_type = metadata.file_type();
    if file_type.is_dir() && gitlink {
        return Ok((TrackedKind::Gitlink, None, None));
    }
    if file_type.is_file() && !gitlink {
        let mut file = std::fs::File::open(&current)?;
        ensure!(
            file.metadata()?.file_type().is_file(),
            "tracked path changed kind while being read: {}",
            path.display()
        );
        let mut hash = Sha256::new();
        let mut buffer = [0_u8; 16 * 1024];
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hash.update(&buffer[..count]);
        }
        return Ok((
            TrackedKind::Regular,
            Some(hash.finalize().into()),
            crate::platform::gate_path::executable_bit(&metadata),
        ));
    }
    if file_type.is_symlink() && !gitlink {
        let target = std::fs::read_link(&current)?;
        return Ok((
            TrackedKind::Symlink,
            Some(Sha256::digest(target.as_os_str().as_encoded_bytes()).into()),
            None,
        ));
    }
    Ok((TrackedKind::Other, None, None))
}

impl Workspace {
    fn poison(&self, reason: &str) {
        let mut marked_in_reuse_root = false;
        if self.temporary_parent.is_none()
            && self.parent.verify().is_ok()
            && self.lock.as_ref().is_some_and(|lock| lock.verify().is_ok())
        {
            let marker = self.parent.path().join("gate.poisoned");
            let contents = serde_json::json!({
                "workspace": self.checkout.worktree.path().display().to_string(),
                "reason": reason,
            })
            .to_string();
            // A marker is advisory operator-visible state; the held lock and
            // leaked Workspace are the actual no-reuse guarantee in-process.
            match std::fs::write(marker, contents) {
                Ok(()) => marked_in_reuse_root = true,
                Err(error) => {
                    tracing::error!(target: "thegn::merge_gate", error = %error, reason, "could not persist poisoned gate marker")
                }
            }
        }
        if !marked_in_reuse_root {
            record_external_quarantine(self.checkout.worktree.path(), reason);
        }
    }
}

pub(super) fn poisoned_gate_workspaces() -> Vec<(PathBuf, String)> {
    let root = util::xdg_state_home().join("thegn/gate");
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let marker = entry.path().join("gate.poisoned");
            let contents = std::fs::read_to_string(&marker).ok()?;
            let value = serde_json::from_str::<serde_json::Value>(&contents).ok();
            let workspace = value
                .as_ref()
                .and_then(|value| value.get("workspace"))
                .and_then(serde_json::Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| entry.path());
            let reason = value
                .as_ref()
                .and_then(|value| value.get("reason"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .unwrap_or(contents);
            Some((workspace, reason))
        })
        .collect()
}

fn gate_path_is_quarantined(path: &Path) -> bool {
    poisoned_gate_workspaces()
        .iter()
        .any(|(workspace, _)| workspace == path)
}

pub(super) fn record_external_quarantine(workspace: &Path, reason: &str) {
    let root = util::xdg_state_home().join("thegn/gate");
    let recorded = (|| -> Result<()> {
        std::fs::create_dir_all(&root)?;
        let marker_dir = tempfile::Builder::new()
            .prefix("quarantine-")
            .tempdir_in(&root)?
            .keep();
        std::fs::write(
            marker_dir.join("gate.poisoned"),
            serde_json::json!({
                "workspace": workspace.display().to_string(),
                "reason": reason,
            })
            .to_string(),
        )?;
        Ok(())
    })();
    if let Err(error) = recorded {
        tracing::error!(target: "thegn::merge_gate", path = %workspace.display(), error = %error, "could not persist quarantined gate workspace marker");
    }
}

fn verified_repository_id(repo: &Repository, common: &Directory) -> Result<String> {
    // `common` is retained and checked by the workspace, so its filesystem
    // identity is the confirmation. Git's own absolute common-dir resolution
    // is the authority used for the stable key; a caller path is never hashed.
    common.verify()?;
    let verified = thegn_core::repo::canonical_common_dir(repo.path())
        .map_err(|error| anyhow::anyhow!("verified Git common directory unavailable: {error}"))?;
    ensure!(
        verified.as_path() == common.path(),
        "Git common directory mapping disagrees with the verified repository"
    );
    Ok(thegn_core::repo::repository_id(repo.path())
        .map_err(|error| anyhow::anyhow!("repository identity unavailable: {error}"))?
        .hex())
}

/// A selected gate workspace: the pinned parent directory; the reuse lock, held
/// only when the shared gate was admitted; the private path to clean up, present
/// only when it was not; the cargo target directory; and whether that target
/// belongs to this gate alone.
type GateSelection = (
    Directory,
    Option<Lock>,
    Option<PathBuf>,
    Option<PathBuf>,
    bool,
);

fn warn_reusable_gate_admission_unavailable(base: &Path, error: &anyhow::Error) {
    tracing::warn!(
        target: "thegn::merge_gate",
        path = %base.display(),
        error = %format!("{error:#}"),
        "reused gate admission unavailable; selecting an isolated gate"
    );
}

fn unique_selection(config: &MergeQueueConfig) -> Result<GateSelection> {
    // Once Git may populate the child, do not let TempDir::drop perform
    // recursive cleanup after a failed/replaced identity check.
    let temporary = tempfile::Builder::new()
        .prefix("thegn-gate-")
        .tempdir_in(std::fs::canonicalize(std::env::temp_dir())?)?;
    let parent = Directory::open(temporary.path(), None)?;
    let path = temporary.keep();
    // An isolated gate never shares a target directory, even an explicitly
    // configured one (THE-609).
    if !config.gate_target_dir.is_empty() {
        tracing::info!(
            target: "thegn::merge_gate",
            configured = %config.gate_target_dir,
            "isolated gate ignores gate_target_dir; it builds in a private target"
        );
    }
    let (target, target_private) = gate_target_for(&config.gate_target_dir, None, &path)?;
    Ok((parent, None, Some(path), Some(target), target_private))
}

impl Workspace {
    fn prepare(repo_root: &Path, oid: &str, config: &MergeQueueConfig) -> Result<Self> {
        Self::prepare_with(
            repo_root,
            oid,
            config,
            &MATERIALIZATION_POISONED,
            wait_materialization_child,
        )
    }

    fn prepare_with(
        repo_root: &Path,
        oid: &str,
        config: &MergeQueueConfig,
        poisoned: &AtomicBool,
        wait: WaitChild,
    ) -> Result<Self> {
        materialization_available(poisoned)?;
        let canonical_repo =
            std::fs::canonicalize(repo_root).context("gate repository unavailable")?;
        let repo = Repository::capture(&canonical_repo)?;
        let common = Directory::open(repo.common.path(), None)?;
        admit_materialization(repo.path(), false)?;
        repo.verify()?;
        ensure!(
            matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit()),
            "gate needs an exact commit object ID"
        );
        let resolved = String::from_utf8(probe(
            repo.path(),
            &[
                "-c",
                "core.fsmonitor=false",
                "rev-parse",
                "--verify",
                &format!("{oid}^{{commit}}"),
            ],
        )?)
        .context("requested gate commit could not be resolved")?;
        ensure!(
            resolved.trim() == oid,
            "gate object is not the requested commit"
        );

        let (parent, lock, temporary_parent, target, target_private) = if config.gate_reuse_worktree
            && crate::platform::gate_path::verified_workspace_supported()
        {
            let state = util::xdg_state_home();
            let identity = verified_repository_id(&repo, &common);
            let base = identity.as_ref().ok().map(|id| gate_base(id));
            let reused = base.as_ref().and_then(|base| {
                (|| -> Result<_> {
                    ensure!(
                        !base.join("gate.poisoned").try_exists()?
                            && !gate_path_is_quarantined(&base.join("wt")),
                        "reused gate workspace is quarantined after unresolved workload"
                    );
                    let parent = Directory::open(base, Some(&state))
                        .context("gate state directory unavailable")?;
                    let lock =
                        Lock::acquire(&base.join("wt.lock")).context("gate lock unavailable")?;
                    Ok((parent, lock, base.clone()))
                })()
                .inspect_err(|error| {
                    warn_reusable_gate_admission_unavailable(base, error);
                })
                .ok()
            });
            match reused {
                Some((parent, lock, base)) => {
                    let (target, target_private) =
                        gate_target_for(&config.gate_target_dir, Some(&base), Path::new(""))?;
                    (parent, Some(lock), None, Some(target), target_private)
                }
                None => {
                    if let Err(error) = identity {
                        tracing::warn!(
                            target: "thegn::merge_gate",
                            repo = %repo.path().display(),
                            error = %error,
                            "reused gate identity unavailable; selecting an isolated gate"
                        );
                    }
                    unique_selection(config)?
                }
            }
        } else {
            unique_selection(config)?
        };
        let wt = parent.path().join("wt");
        parent.verify()?;
        if let Some(lock) = &lock {
            lock.verify()?;
        }
        repo.verify()?;
        common.verify()?;
        match std::fs::symlink_metadata(&wt) {
            Ok(_) => {
                ensure!(
                    config.gate_reuse_worktree,
                    "new gate path unexpectedly exists"
                );
                let previous = Checkout::capture(&wt, common.path())
                    .context("existing gate identity refused; inspect it explicitly")?;
                previous.verify(None)?;
                admit_materialization(&wt, true)?;
                previous.verify(None)?;
                repo.verify()?;
                parent.verify()?;
                if let Some(lock) = &lock {
                    lock.verify()?;
                }
                ensure!(
                    gate_git_ok(
                        &wt,
                        &[
                            "-c",
                            "core.fsmonitor=false",
                            "checkout",
                            "--detach",
                            "--force",
                            oid
                        ]
                    ),
                    "gate checkout failed; existing path retained without repair"
                );
                previous.verify(Some(oid))?;
                ensure!(
                    gate_git_ok(
                        &wt,
                        &[
                            "-c",
                            "core.fsmonitor=false",
                            "-c",
                            "core.hooksPath=/dev/null",
                            "clean",
                            "-ffdx",
                            "-q"
                        ]
                    ),
                    "gate cleanup of untracked files failed; existing path retained"
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // No --force and no global prune: an orphaned registration holds
                // for explicit repair rather than deleting unrelated stale state.
                ensure!(
                    gate_git_ok(
                        repo.path(),
                        &[
                            "-c",
                            "core.fsmonitor=false",
                            "-c",
                            "worktree.useRelativePaths=false",
                            "worktree",
                            "add",
                            "--detach",
                            wt.to_str().context("gate path is not UTF-8")?,
                            oid
                        ]
                    ),
                    "gate creation failed; stale registration or partial state retained"
                );
            }
            Err(error) => return Err(error.into()),
        }
        let checkout = Checkout::capture(&wt, common.path())?;
        let workspace = Self {
            repo,
            common,
            parent,
            lock,
            checkout,
            oid: oid.into(),
            tracked_snapshot: None,
            target,
            target_private,
            temporary_parent,
            exec: GateExec::Host,
        };
        workspace.verify()?;
        let mut workspace = workspace.materialize(poisoned, wait)?;
        workspace.tracked_snapshot = Some(TrackedSnapshot::capture(
            workspace.checkout.worktree.path(),
        )?);
        verify_no_workspace_inputs(workspace.checkout.worktree.path())?;
        Ok(workspace)
    }

    /// Fresh index entries have no inherited stat-cache trust. Blocking waits
    /// deliberately retain the workspace lease; a timed-out read-only probe
    /// runner cannot own a writer's lease. No execution deadline is claimed.
    fn materialize(self, poisoned: &AtomicBool, wait: WaitChild) -> Result<Self> {
        use std::process::Stdio;
        materialization_available(poisoned)?;
        self.verify()?;
        let mut index = FreshIndex::new(&self.parent)?;
        let oid = self.oid.clone();
        let operations: [&[&str]; 2] = [
            &["read-tree", &oid],
            &["checkout-index", "--all", "--force"],
        ];
        for args in operations {
            materialization_available(poisoned)?;
            self.verify()?;
            index.verify()?;
            let mut command = gate_git(self.checkout.worktree.path());
            command
                .env("GIT_INDEX_FILE", &index.path)
                .env("GIT_TERMINAL_PROMPT", "0")
                .args([
                    "-c",
                    "core.fsmonitor=false",
                    "-c",
                    "core.trustctime=true",
                    "-c",
                    "core.checkstat=default",
                ])
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let mut child = command.spawn().map_err(|_| {
                anyhow::anyhow!(
                    "gate materialization command could not start; private state retained"
                )
            })?;
            match wait(&mut child) {
                Ok(status) => ensure!(
                    status.success(),
                    "gate materialization command failed; private state retained"
                ),
                Err(_) => {
                    // Retain the *entire* writing lease, not just the index.
                    // Set poison first so future reuse AND throwaway attempts
                    // cannot accumulate children with unknown wait ownership.
                    poisoned.store(true, Ordering::Release);
                    std::mem::forget((child, self, index));
                    anyhow::bail!(
                        "gate materialization wait ownership unknown; restart and inspect retained state"
                    );
                }
            }
            if index.file.is_none() {
                index.file = Some(Regular::open_existing(&index.path)?);
            }
            self.verify()?;
            index.verify()?;
        }
        index.cleanup()?;
        Ok(self)
    }

    fn verify(&self) -> Result<()> {
        self.repo.verify()?;
        self.common.verify()?;
        self.parent.verify()?;
        if let Some(lock) = &self.lock {
            lock.verify()?;
        }
        self.checkout.verify(Some(&self.oid))?;
        admit_materialization(self.checkout.worktree.path(), true)?;
        self.repo.verify()?;
        self.parent.verify()?;
        if let Some(lock) = &self.lock {
            lock.verify()?;
        }
        self.checkout.verify(Some(&self.oid))
    }

    fn verify_snapshot(&self) -> Result<()> {
        self.verify()?;
        self.tracked_snapshot
            .as_ref()
            .context("gate tracked-path snapshot unavailable")?
            .verify(self.checkout.worktree.path())?;
        index_matches(self.checkout.worktree.path(), &self.oid)
    }

    fn verify_no_workspace_inputs(&self) -> Result<()> {
        verify_no_workspace_inputs(self.checkout.worktree.path())
    }

    // Cleanup is filesystem-only: descriptor-relative `remove_tree` calls
    // remove the temporary checkout and registration without spawning a child.
    fn cleanup(&self) -> Result<()> {
        let Some(parent) = &self.temporary_parent else {
            return Ok(());
        };
        self.verify()?;
        self.checkout
            .worktree
            .remove_tree()
            .context("temporary gate removal failed; state retained")?;
        self.checkout
            .admin
            .remove_tree()
            .context("temporary gate registration removal failed; state retained")?;
        self.parent.verify()?;
        if self.target_private
            && let Some(target) = &self.target
        {
            match Directory::open(target, None) {
                Ok(target) => target.remove_tree().with_context(|| {
                    format!(
                        "temporary gate target cleanup failed at {}",
                        target.path().display()
                    )
                })?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        std::fs::remove_dir(parent).context("temporary gate parent is not empty; retained")?;
        Ok(())
    }

    fn command_for(&self, command: &str) -> Result<PreparedCommand> {
        self.verify()?;
        if let GateExec::Sealed(spec) = &self.exec {
            if let Some(target) = &self.target {
                std::fs::create_dir_all(target).context("gate artifact directory unavailable")?;
            }
            return sealed_command(
                spec,
                self.checkout.worktree.path(),
                self.target.as_deref(),
                self.common.path(),
                &self.oid,
                command,
            );
        }
        let shell = thegn_core::util::shell();
        let direct = thegn_core::shellinv::direct_argv(command, &shell);
        let inner = direct
            .clone()
            .unwrap_or_else(|| gate_shell_argv(&shell, command));
        let (argv, wrap) = thegn_core::sandbox_cpucap::wrap_background_argv_tagged_reporting(
            inner,
            &thegn_core::sandbox_cpucap::ScopeTag {
                kind: thegn_core::sandbox_cpucap::ScopeKind::Gate,
                worktree: self.repo.root.path().to_string_lossy().into_owned(),
            },
        );
        let exec_confirmed = direct.is_some()
            && !matches!(
                wrap,
                thegn_core::sandbox_cpucap::BackgroundWrap::Wrapped
                    | thegn_core::sandbox_cpucap::BackgroundWrap::NotInSlice
            );
        let scope_wrapped = systemd_scope_argv(&argv);
        let mut command = std::process::Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .current_dir(self.checkout.worktree.path());
        if let Some(target) = &self.target {
            std::fs::create_dir_all(target).context("gate artifact directory unavailable")?;
            command.env("CARGO_TARGET_DIR", target);
        }
        for key in util::GIT_ENV_VARS {
            command.env_remove(key);
        }
        command
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("THEGN_GATE", "1")
            .env("THEGN_WORKTREE", self.checkout.worktree.path())
            .env("THEGN_GATE_OID", &self.oid);
        Ok((command, exec_confirmed, None, scope_wrapped))
    }

    fn spawn(
        &self,
        command: &str,
        timeout_secs: u64,
    ) -> Result<(super::super::gate_capture::CaptureResult, bool)> {
        spawn_prepared(self.command_for(command), timeout_secs)
    }
}
/// Native unique-worktree runner used on platforms where the descriptor-
/// relative verified state seam is unavailable. It never opens the reused
/// state root, so unsupported locking cannot turn into shared-worktree use.
struct NativeWorkspace {
    repo: PathBuf,
    parent: PathBuf,
    worktree: PathBuf,
    oid: String,
    target: PathBuf,
    tracked_snapshot: TrackedSnapshot,
    /// Where the setup and gate commands run (THE-2200), resolved once per
    /// gate run; the git common dir is recorded only for a sealed run.
    exec: GateExec,
    common: Option<PathBuf>,
}

fn quarantine_failed_native_prepare<T>(
    worktree: &Path,
    prepare: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let result = prepare();
    if let Err(error) = &result {
        record_external_quarantine(
            worktree,
            &format!("isolated gate preparation failed after worktree registration: {error}"),
        );
    }
    result
}

impl NativeWorkspace {
    fn prepare(repo: &Path, oid: &str, config: &MergeQueueConfig) -> Result<Self> {
        Self::prepare_with(repo, oid, |repo, parent, worktree| {
            let tracked_snapshot = TrackedSnapshot::capture(&worktree)?;
            if !config.gate_target_dir.is_empty() {
                tracing::info!(
                    target: "thegn::merge_gate",
                    configured = %config.gate_target_dir,
                    "isolated gate ignores gate_target_dir; it builds in a private target"
                );
            }
            let (target, _) = gate_target_for(&config.gate_target_dir, None, &parent)?;
            let this = Self {
                repo,
                parent,
                worktree: worktree.clone(),
                oid: oid.to_owned(),
                target,
                tracked_snapshot,
                exec: GateExec::Host,
                common: None,
            };
            this.verify()?;
            this.verify_no_workspace_inputs()?;
            Ok(this)
        })
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the isolated gate is an off-loop worker and captures bounded Git output"
    )]
    fn prepare_with(
        repo: &Path,
        oid: &str,
        prepare: impl FnOnce(PathBuf, PathBuf, PathBuf) -> Result<Self>,
    ) -> Result<Self> {
        let repo = std::fs::canonicalize(repo).context("gate repository unavailable")?;
        let temporary = tempfile::Builder::new()
            .prefix("thegn-gate-")
            .tempdir_in(std::fs::canonicalize(std::env::temp_dir())?)?;
        let parent = temporary.keep();
        let worktree = parent.join("wt");
        let output = gate_git(&repo)
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "worktree.useRelativePaths=false",
                "worktree",
                "add",
                "--detach",
                worktree
                    .to_str()
                    .context("isolated gate path is not UTF-8")?,
                oid,
            ])
            .output()
            .context("isolated gate worktree could not be created")?;
        ensure!(
            output.status.success(),
            "isolated gate worktree creation failed at {}: {}",
            worktree.display(),
            output_tail(&output)
        );
        quarantine_failed_native_prepare(&worktree.clone(), || prepare(repo, parent, worktree))
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the isolated gate is an off-loop worker"
    )]
    fn verify(&self) -> Result<()> {
        let output = gate_git(&self.worktree)
            .args(["-c", "core.fsmonitor=false", "rev-parse", "HEAD"])
            .output()
            .context("isolated gate HEAD could not be inspected")?;
        ensure!(
            output.status.success(),
            "isolated gate HEAD could not be inspected at {}: {}",
            self.worktree.display(),
            output_tail(&output)
        );
        let head = String::from_utf8(output.stdout).context("isolated gate HEAD was not UTF-8")?;
        ensure!(
            head.trim() == self.oid,
            "isolated gate HEAD no longer matches the pinned commit at {}",
            self.worktree.display()
        );
        Ok(())
    }

    fn verify_snapshot(&self) -> Result<()> {
        self.verify()?;
        self.tracked_snapshot.verify(&self.worktree)?;
        index_matches(&self.worktree, &self.oid)
    }

    fn verify_no_workspace_inputs(&self) -> Result<()> {
        verify_no_workspace_inputs(&self.worktree)
    }

    /// Record where this gate's commands run. A sealed run needs the git
    /// common dir (bound read-only); it is resolved from the checkout here,
    /// before any configured command runs.
    fn set_exec(&mut self, exec: GateExec) -> Result<()> {
        if matches!(exec, GateExec::Sealed(_)) {
            let common = probe(
                &self.worktree,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )?;
            let common = String::from_utf8(common).context("gate common dir is not UTF-8")?;
            let common = PathBuf::from(common.trim_end_matches(['\n', '\r']));
            ensure!(common.is_absolute(), "gate common dir is not absolute");
            self.common = Some(common);
        }
        self.exec = exec;
        Ok(())
    }

    fn command_for(&self, command: &str) -> Result<PreparedCommand> {
        self.verify()?;
        if let GateExec::Sealed(spec) = &self.exec {
            let common = self
                .common
                .as_deref()
                .context("sealed gate has no git common dir")?;
            return sealed_command(
                spec,
                &self.worktree,
                Some(&self.target),
                common,
                &self.oid,
                command,
            );
        }
        let shell = thegn_core::util::shell();
        let direct = thegn_core::shellinv::direct_argv(command, &shell);
        let inner = direct
            .clone()
            .unwrap_or_else(|| gate_shell_argv(&shell, command));
        let (argv, wrap) = thegn_core::sandbox_cpucap::wrap_background_argv_tagged_reporting(
            inner,
            &thegn_core::sandbox_cpucap::ScopeTag {
                kind: thegn_core::sandbox_cpucap::ScopeKind::Gate,
                worktree: self.repo.to_string_lossy().into_owned(),
            },
        );
        let exec_confirmed = direct.is_some()
            && !matches!(
                wrap,
                thegn_core::sandbox_cpucap::BackgroundWrap::Wrapped
                    | thegn_core::sandbox_cpucap::BackgroundWrap::NotInSlice
            );
        let scope_wrapped = systemd_scope_argv(&argv);
        let mut command = std::process::Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .current_dir(&self.worktree)
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("THEGN_GATE", "1")
            .env("THEGN_WORKTREE", &self.worktree)
            .env("THEGN_GATE_OID", &self.oid)
            .env("CARGO_TARGET_DIR", &self.target);
        for key in util::GIT_ENV_VARS {
            command.env_remove(key);
        }
        Ok((command, exec_confirmed, None, scope_wrapped))
    }

    fn spawn(
        &self,
        command: &str,
        timeout_secs: u64,
    ) -> Result<(super::super::gate_capture::CaptureResult, bool)> {
        spawn_prepared(self.command_for(command), timeout_secs)
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "cleanup is scoped to the private unique gate parent after Git unregisters it"
    )]
    fn cleanup(&self) -> Result<()> {
        let output = gate_git(&self.repo)
            .args([
                "-c",
                "core.fsmonitor=false",
                "worktree",
                "remove",
                "--force",
                self.worktree
                    .to_str()
                    .context("isolated gate path is not UTF-8")?,
            ])
            .output()
            .context("isolated gate worktree cleanup could not start")?;
        ensure!(
            output.status.success(),
            "isolated gate cleanup failed at {}: {}",
            self.worktree.display(),
            output_tail(&output)
        );
        std::fs::remove_dir_all(&self.parent).with_context(|| {
            format!(
                "isolated gate private parent is not removable: {}",
                self.parent.display()
            )
        })?;
        Ok(())
    }
}

fn run_native_isolated(
    repo: &Path,
    oid: &str,
    config: &MergeQueueConfig,
    exec: GateExec,
) -> Result<GateVerdict> {
    let _slot = crate::heavy_slot::acquire(&config.heavy_gate, "integrate gate")?;
    let mut workspace = NativeWorkspace::prepare(repo, oid, config)
        .with_context(|| format!("isolated gate preparation failed for {}", repo.display()))?;
    let mode = RunMode::of(&exec);
    if let Err(error) = workspace.set_exec(exec) {
        workspace.verify()?;
        workspace.cleanup()?;
        return Ok(sandbox_unavailable(format!(
            "the sealed merge gate cannot start: {error:#}"
        )));
    }
    let mut poisoned = false;
    let verdict = (|| -> Result<GateVerdict> {
        if matches!(mode, RunMode::Sealed { .. }) {
            let (probe, _) = workspace.spawn("true", PREFLIGHT_TIMEOUT_SECS)?;
            if let Some((probe_verdict, keep)) = preflight_verdict(probe, &mode) {
                poisoned = keep;
                return Ok(probe_verdict);
            }
        }
        if !config.gate_setup_command.is_empty() {
            let (output, exec_confirmed) =
                workspace.spawn(&config.gate_setup_command, config.gate_setup_timeout_secs)?;
            let setup_passed = matches!(&output, super::super::gate_capture::CaptureResult::Completed { status, .. } if status.success());
            let (setup_verdict, keep) = capture_verdict(output, true, exec_confirmed, &mode);
            poisoned = keep;
            if keep {
                return Ok(setup_verdict);
            }
            if let Err(error) = workspace.verify_snapshot() {
                poisoned = true;
                return Err(error);
            }
            if let Err(error) = workspace.verify_no_workspace_inputs() {
                poisoned = true;
                return Err(error);
            }
            if !setup_passed {
                return Ok(setup_verdict);
            }
        }
        let (output, exec_confirmed) =
            workspace.spawn(&config.gate_command, config.gate_timeout_secs)?;
        let (verdict, keep) = capture_verdict(output, false, exec_confirmed, &mode);
        poisoned = keep;
        if !keep && let Err(error) = workspace.verify_snapshot() {
            poisoned = true;
            return Err(error);
        }
        if !keep && let Err(error) = workspace.verify_no_workspace_inputs() {
            poisoned = true;
            return Err(error);
        }
        Ok(verdict)
    })();
    if poisoned {
        // The retained workspace must be operator-visible whether the hold
        // is a poisoned capture or a snapshot/input verification error.
        match &verdict {
            Ok(GateVerdict::Error { reason, .. }) => {
                record_external_quarantine(&workspace.worktree, reason);
            }
            Err(error) => record_external_quarantine(&workspace.worktree, &format!("{error:#}")),
            Ok(_) => {}
        }
        return verdict;
    }
    workspace.verify()?;
    let cleanup = workspace.cleanup();
    cleanup?;
    verdict
}

pub(super) fn run(repo: &Path, oid: &str, config: &MergeQueueConfig) -> Result<GateVerdict> {
    // Resolved once per gate run, before any checkout or spawn: a sealed gate
    // that cannot resolve is an infrastructure hold, never a host run.
    let exec = match crate::gate_sandbox::resolve_for_gate(repo, config) {
        Ok(exec) => exec,
        Err(reason) => return Ok(sandbox_unavailable(reason)),
    };
    // A sealed gate never builds in a configured (possibly shared) target.
    if matches!(exec, GateExec::Sealed(_)) {
        let sealed_config = sealed_workspace_config(config);
        run_with_config(repo, oid, &sealed_config, exec)
    } else {
        run_with_config(repo, oid, config, exec)
    }
}

fn sealed_workspace_config(config: &MergeQueueConfig) -> MergeQueueConfig {
    // The sealed view intentionally hides $XDG_STATE_HOME/thegn, where the
    // default reusable checkout and target live. Use the verified private
    // temporary workspace for every sealed run.
    MergeQueueConfig {
        gate_reuse_worktree: false,
        gate_target_dir: String::new(),
        ..config.clone()
    }
}

fn run_with_config(
    repo: &Path,
    oid: &str,
    config: &MergeQueueConfig,
    exec: GateExec,
) -> Result<GateVerdict> {
    if !crate::platform::gate_path::verified_workspace_supported() {
        return run_native_isolated(repo, oid, config, exec);
    }
    let _slot = crate::heavy_slot::acquire(&config.heavy_gate, "integrate gate")?;
    let mut workspace = Workspace::prepare(repo, oid, config)?;
    let mode = RunMode::of(&exec);
    workspace.exec = exec;
    let mut poisoned = false;
    let verdict = (|| -> Result<GateVerdict> {
        if matches!(mode, RunMode::Sealed { .. }) {
            let (probe, _) = workspace.spawn("true", PREFLIGHT_TIMEOUT_SECS)?;
            if let Some((probe_verdict, keep)) = preflight_verdict(probe, &mode) {
                poisoned = keep;
                if keep && let GateVerdict::Error { reason, .. } = &probe_verdict {
                    workspace.poison(reason);
                }
                return Ok(probe_verdict);
            }
        }
        if !config.gate_setup_command.is_empty() {
            let (output, exec_confirmed) =
                workspace.spawn(&config.gate_setup_command, config.gate_setup_timeout_secs)?;
            let setup_passed = matches!(&output, super::super::gate_capture::CaptureResult::Completed { status, .. } if status.success());
            let (setup_verdict, keep) = capture_verdict(output, true, exec_confirmed, &mode);
            poisoned = keep;
            if keep {
                if let GateVerdict::Error { reason, .. } = &setup_verdict {
                    workspace.poison(reason);
                }
                return Ok(setup_verdict);
            }
            if let Err(error) = workspace.verify_snapshot() {
                poisoned = true;
                workspace.poison(&format!("{error:#}"));
                return Err(error);
            }
            if let Err(error) = workspace.verify_no_workspace_inputs() {
                poisoned = true;
                workspace.poison(&format!("{error:#}"));
                return Err(error);
            }
            if !setup_passed {
                return Ok(setup_verdict);
            }
        }
        let (output, exec_confirmed) =
            workspace.spawn(&config.gate_command, config.gate_timeout_secs)?;
        let (verdict, keep) = capture_verdict(output, false, exec_confirmed, &mode);
        poisoned = keep;
        if keep {
            if let GateVerdict::Error { reason, .. } = &verdict {
                workspace.poison(reason);
            }
        } else if let Err(error) = workspace.verify_snapshot() {
            poisoned = true;
            workspace.poison(&format!("{error:#}"));
            return Err(error);
        } else if let Err(error) = workspace.verify_no_workspace_inputs() {
            poisoned = true;
            workspace.poison(&format!("{error:#}"));
            return Err(error);
        }
        Ok(verdict)
    })();
    if poisoned {
        std::mem::forget(workspace);
        return verdict;
    }
    // Never remove a replaced or unverified checkout, even on an error path.
    workspace.verify()?;
    workspace.cleanup()?;
    verdict
}

/// One prepared gate command: the command, whether its exec is confirmed
/// (host direct argv only), and a sealed run's secret env-file guard, which
/// must outlive the child.
type PreparedCommand = (
    std::process::Command,
    bool,
    Option<thegn_core::sandbox::SecretEnvFile>,
    bool,
);

/// The sealed entry refused to build an argv: a sandbox start failure, so an
/// infrastructure hold (`Error{Spawn}`), never branch blame.
#[derive(Debug)]
struct SandboxEntryRefused(String);

impl std::fmt::Display for SandboxEntryRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SandboxEntryRefused {}

/// The env a gate command sees, host or sealed (a sealed run carries it into
/// the sandbox through the spec).
fn gate_env(checkout: &Path, target: Option<&Path>, oid: &str) -> Vec<(String, String)> {
    let mut env = Vec::with_capacity(5);
    if let Some(target) = target {
        env.push((
            "CARGO_TARGET_DIR".to_owned(),
            target.to_string_lossy().into_owned(),
        ));
    }
    env.extend([
        ("GIT_NO_REPLACE_OBJECTS".to_owned(), "1".to_owned()),
        ("THEGN_GATE".to_owned(), "1".to_owned()),
        (
            "THEGN_WORKTREE".to_owned(),
            checkout.to_string_lossy().into_owned(),
        ),
        ("THEGN_GATE_OID".to_owned(), oid.to_owned()),
    ]);
    env
}

/// A gate command inside the sealed sandbox: the guarded entry argv, run in
/// the checkout, with the sealed credential and git-env scrub on the entry
/// process itself. `exec_confirmed` is false: the sandbox wrapper
/// stands between the configured command and its exit status.
fn sealed_command(
    spec: &thegn_core::sandbox::SandboxSpec,
    checkout: &Path,
    target: Option<&Path>,
    common: &Path,
    oid: &str,
    command: &str,
) -> Result<PreparedCommand> {
    let env = gate_env(checkout, target, oid);
    let (argv, env_file) =
        crate::gate_sandbox::sealed_argv(spec, checkout, target, common, command, &env)
            .map_err(|reason| anyhow::Error::new(SandboxEntryRefused(reason)))?;
    let mut command = std::process::Command::new(&argv[0]);
    command.args(&argv[1..]).current_dir(checkout);
    crate::gate_sandbox::scrub_sealed_env(&mut command, &spec.env);
    let scope_wrapped = systemd_scope_argv(&argv);
    Ok((command, false, env_file, scope_wrapped))
}

fn gate_shell_argv(shell: &str, command: &str) -> Vec<String> {
    if thegn_core::shellinv::flavor_of(shell) == thegn_core::shellinv::ShellFlavor::Pwsh {
        let command = format!(
            "try {{ {command} }} catch \
             [System.Management.Automation.CommandNotFoundException] {{ exit 127 }}"
        );
        thegn_core::shellinv::run_argv(shell, &command)
    } else {
        thegn_core::shellinv::run_argv(shell, command)
    }
}

/// Run a prepared gate command under the shared capture (timeout and reap).
/// A refused sandbox entry is a spawn failure, not a preparation error.
fn spawn_prepared(
    prepared: Result<PreparedCommand>,
    timeout_secs: u64,
) -> Result<(super::super::gate_capture::CaptureResult, bool)> {
    use super::super::gate_capture::CaptureResult;
    let (command, exec_confirmed, env_file, scope_wrapped) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => match error.downcast::<SandboxEntryRefused>() {
            Ok(SandboxEntryRefused(reason)) => {
                return Ok((
                    CaptureResult::SpawnFailed {
                        reason,
                        log: String::new(),
                    },
                    false,
                ));
            }
            Err(error) => return Err(error),
        },
    };
    let mut result =
        super::super::gate_capture::run(command, std::time::Duration::from_secs(timeout_secs));
    result = scope_failure_outcome(result, scope_wrapped);
    // The child is reaped (or quarantined) by the capture: only now may the
    // secret env-file go.
    drop(env_file);
    Ok((result, exec_confirmed))
}

fn systemd_scope_argv(argv: &[String]) -> bool {
    argv.iter()
        .position(|word| word == "systemd-run")
        .is_some_and(|index| argv[index..].iter().any(|word| word == "--scope"))
}

fn scope_start_diagnostic(log: &str) -> bool {
    [
        "Failed to connect to bus:",
        "Failed to start transient scope unit:",
        "Failed to start scope:",
    ]
    .iter()
    .any(|needle| log.contains(needle))
}

fn scope_failure_outcome(
    result: super::super::gate_capture::CaptureResult,
    scope_wrapped: bool,
) -> super::super::gate_capture::CaptureResult {
    use super::super::gate_capture::CaptureResult;
    match result {
        CaptureResult::Completed { status, log }
            if scope_wrapped && !status.success() && scope_start_diagnostic(&log) =>
        {
            CaptureResult::Infrastructure {
                reason: "systemd scope could not start the sealed gate".to_owned(),
                log,
            }
        }
        result => result,
    }
}

/// The verdict when the sealed gate cannot be resolved: an infrastructure
/// hold before any spawn, never `Failed` (no branch blame, no bisect).
fn sandbox_unavailable(reason: String) -> GateVerdict {
    GateVerdict::Error {
        reason,
        log: String::new(),
        phase: GatePhase::Preparation,
        class: GateErrorClass::Spawn,
    }
}

/// How the commands of one gate run execute, for verdict mapping and logs.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RunMode {
    Host,
    /// Sealed, with the log header naming the sandbox's network.
    Sealed {
        header: String,
    },
}

impl RunMode {
    fn of(exec: &GateExec) -> Self {
        match exec {
            GateExec::Host => Self::Host,
            GateExec::Sealed(spec) => Self::Sealed {
                header: GateExec::sealed_log_header(spec),
            },
        }
    }
}

/// How long the sealed gate's sandbox preflight (`true`) may take.
const PREFLIGHT_TIMEOUT_SECS: u64 = 120;

/// The verdict of a sealed gate's sandbox preflight, or `None` when the
/// sandbox started cleanly. bwrap reports its own setup failures (a bad bind,
/// a failed chdir) as exit 1, not 125, so any non-success here is an
/// infrastructure hold, never `Failed`. The `bool` is the poison flag.
fn preflight_verdict(
    result: super::super::gate_capture::CaptureResult,
    mode: &RunMode,
) -> Option<(GateVerdict, bool)> {
    let started = matches!(&result, super::super::gate_capture::CaptureResult::Completed { status, .. } if status.success());
    let (probe_verdict, keep) = capture_verdict(result, true, false, mode);
    if keep {
        return Some((probe_verdict, true));
    }
    if started {
        return None;
    }
    let log = match probe_verdict {
        GateVerdict::Error { log, .. } | GateVerdict::Failed { log } => log,
        _ => String::new(),
    };
    Some((
        GateVerdict::Error {
            reason: "the gate sandbox could not start (preflight)".into(),
            log,
            phase: GatePhase::Preparation,
            class: GateErrorClass::Spawn,
        },
        false,
    ))
}

fn capture_verdict(
    result: super::super::gate_capture::CaptureResult,
    setup: bool,
    exec_confirmed: bool,
    mode: &RunMode,
) -> (GateVerdict, bool) {
    let sealed = matches!(mode, RunMode::Sealed { .. });
    let (verdict, keep) = capture_verdict_inner(result, setup, exec_confirmed, sealed);
    let verdict = match mode {
        RunMode::Host => label_execution(verdict, gate::HOST_EXECUTION_LOG_HEADER),
        RunMode::Sealed { header } => label_execution(verdict, header),
    };
    (verdict, keep)
}

fn label_execution(verdict: GateVerdict, header: &str) -> GateVerdict {
    match verdict {
        GateVerdict::Failed { log } => GateVerdict::Failed {
            log: label_execution_log(log, header),
        },
        GateVerdict::Error {
            reason,
            log,
            phase,
            class,
        } => GateVerdict::Error {
            reason,
            log: label_execution_log(log, header),
            phase,
            class,
        },
        GateVerdict::Passed => GateVerdict::Passed,
    }
}

fn label_execution_log(log: String, header: &str) -> String {
    if log.trim().is_empty() {
        log
    } else {
        format!("{header}{log}")
    }
}

/// The exit status a sandbox entry reports when the sandbox itself refused
/// to start (`podman run`/`bwrap` convention).
const SANDBOX_REFUSED_EXIT: i32 = 125;

/// Whether a completed run is the sandbox refusing to start rather than the
/// configured command's own exit: only a sealed run, only exit 125.
fn sandbox_refused(sealed: bool, code: Option<i32>) -> bool {
    sealed && code == Some(SANDBOX_REFUSED_EXIT)
}

/// A sealed run whose sandbox refused to start says nothing about the
/// branch: an infrastructure hold, never `Failed`, never bisected.
fn sandbox_refused_verdict(setup: bool, log: String) -> GateVerdict {
    GateVerdict::Error {
        reason: format!("the gate sandbox could not start (exit {SANDBOX_REFUSED_EXIT})"),
        log,
        phase: if setup {
            GatePhase::Setup
        } else {
            GatePhase::Gate
        },
        class: GateErrorClass::Spawn,
    }
}

fn capture_verdict_inner(
    result: super::super::gate_capture::CaptureResult,
    setup: bool,
    exec_confirmed: bool,
    sealed: bool,
) -> (GateVerdict, bool) {
    use super::super::gate_capture::CaptureResult as Capture;
    match result {
        // A sealed run whose sandbox refused to start says nothing about the
        // branch: an infrastructure hold, never `Failed`, never bisected.
        Capture::Completed { status, log } if sandbox_refused(sealed, status.code()) => {
            (sandbox_refused_verdict(setup, log), false)
        }
        Capture::Completed { status, log } if setup && !status.success() => (
            GateVerdict::Error {
                reason: format!(
                    "gate_setup_command failed (exit {})",
                    status
                        .code()
                        .map_or_else(|| "signal".into(), |code| code.to_string())
                ),
                log,
                phase: GatePhase::Setup,
                class: GateErrorClass::SetupFailed,
            },
            false,
        ),
        Capture::Completed { status, .. } if setup && status.success() => {
            (GateVerdict::Passed, false)
        }
        Capture::Completed { status, log } => (
            match if exec_confirmed {
                gate::classify_run(
                    true,
                    status
                        .code()
                        .map_or(gate::RunEnd::Unknown, gate::RunEnd::Exited),
                )
            } else {
                gate::classify_exit(status.code(), false)
            } {
                gate::GateClass::Passed => GateVerdict::Passed,
                gate::GateClass::Failed => GateVerdict::Failed { log },
                gate::GateClass::Error => GateVerdict::Error {
                    reason: gate::error_reason(status.code(), false).into(),
                    log,
                    phase: GatePhase::Gate,
                    class: match status.code() {
                        Some(126 | 127) => GateErrorClass::Spawn,
                        None => GateErrorClass::Killed,
                        _ => GateErrorClass::Capture,
                    },
                },
            },
            false,
        ),
        Capture::Timeout { log } => (
            GateVerdict::Error {
                reason: if setup {
                    "gate_setup_command timed out"
                } else {
                    "gate_command timed out"
                }
                .into(),
                log,
                phase: if setup {
                    GatePhase::Setup
                } else {
                    GatePhase::Gate
                },
                class: GateErrorClass::Timeout,
            },
            false,
        ),
        Capture::Cancelled { log } => (
            GateVerdict::Error {
                reason: if setup {
                    "gate_setup_command cancelled"
                } else {
                    "gate_command cancelled"
                }
                .into(),
                log,
                phase: if setup {
                    GatePhase::Setup
                } else {
                    GatePhase::Gate
                },
                class: GateErrorClass::Cancelled,
            },
            false,
        ),
        Capture::SpawnFailed { reason, log } => (
            GateVerdict::Error {
                reason,
                log,
                phase: if setup {
                    GatePhase::Setup
                } else {
                    GatePhase::Gate
                },
                class: GateErrorClass::Spawn,
            },
            false,
        ),
        Capture::Infrastructure { reason, log } => (
            GateVerdict::Error {
                reason,
                log,
                phase: if setup {
                    GatePhase::Setup
                } else {
                    GatePhase::Gate
                },
                class: GateErrorClass::Capture,
            },
            false,
        ),
        Capture::Poisoned { reason, log } => (
            GateVerdict::Error {
                reason,
                log,
                phase: if setup {
                    GatePhase::Setup
                } else {
                    GatePhase::Gate
                },
                class: GateErrorClass::Poisoned,
            },
            true,
        ),
    }
}

fn output_tail(output: &std::process::Output) -> String {
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    tail(&text, 4000)
}

fn gate_target_for(
    configured: &str,
    reused_base: Option<&Path>,
    private_parent: &Path,
) -> Result<(PathBuf, bool)> {
    match reused_base {
        Some(base) if configured.is_empty() => Ok((base.join("target"), false)),
        Some(base) => {
            let repository = base
                .file_name()
                .context("reused gate base has no repository name")?;
            Ok((PathBuf::from(configured).join(repository), false))
        }
        None => Ok((private_parent.join("target"), true)),
    }
}
