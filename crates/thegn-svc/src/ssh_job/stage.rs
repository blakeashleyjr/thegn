//! Turning a captured snapshot into one git commit, locally, without touching
//! the worktree's own repository or index.
//!
//! The commit is built from the snapshot's bytes (not from `git add -A`), so it
//! holds exactly the files whose digest the job pinned: nothing the snapshot
//! denied (credentials, `.git`, agent homes) and nothing it ignored. It is
//! created in a private bare "stage" repo with `git fast-import`, then pushed
//! to the builder, so the builder never sees a dirty tree.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use super::exec;
use crate::sprites::job::SnapshotContent;

/// Stage refs kept in the stage repo; older ones are pruned.
const KEEP_STAGE_REFS: usize = 8;
const STAGE_TIMEOUT: Duration = Duration::from_secs(300);
const STAGE_OUTPUT_CAP: usize = 1024 * 1024;

fn secure_stage_dir(stage: &Path) -> Result<()> {
    thegn_core::fsperm::ensure_private_dir(stage).with_context(|| {
        format!(
            "stage path {} is not an owned private directory",
            stage.display()
        )
    })?;
    Ok(())
}

/// Quote a path for a fast-import `M` line when it holds a byte that needs it.
pub(super) fn fast_import_path(path: &str) -> String {
    let plain = !path.starts_with('"')
        && path
            .bytes()
            .all(|byte| byte != b'"' && byte != b'\\' && byte != b'\n' && byte >= 0x20);
    if plain {
        return path.to_owned();
    }
    let mut out = String::from("\"");
    for byte in path.bytes() {
        match byte {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            0x20..=0x7e => out.push(char::from(byte)),
            other => out.push_str(&format!("\\{other:03o}")),
        }
    }
    out.push('"');
    out
}

/// The fast-import stream that builds one root commit holding `content`.
pub(super) fn stream(content: &SnapshotContent, refname: &str, now_secs: i64) -> Vec<u8> {
    let message = "thegn selected job snapshot\n";
    let mut out = Vec::new();
    out.extend_from_slice(format!("commit {refname}\n").as_bytes());
    out.extend_from_slice(
        format!("committer thegn <thegn@localhost> {now_secs} +0000\n").as_bytes(),
    );
    out.extend_from_slice(format!("data {}\n{message}\n", message.len()).as_bytes());
    out.extend_from_slice(b"deleteall\n");
    for (path, bytes) in content.files() {
        let mode = if content.is_executable(path) {
            "100755"
        } else {
            "100644"
        };
        out.extend_from_slice(
            format!(
                "M {mode} inline {}\ndata {}\n",
                fast_import_path(path),
                bytes.len()
            )
            .as_bytes(),
        );
        out.extend_from_slice(bytes);
        out.push(b'\n');
    }
    out.extend_from_slice(b"done\n");
    out
}

fn git(git_program: &str, stage: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new(git_program);
    cmd.arg("--git-dir")
        .arg(stage)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    let output = exec::run_bounded(cmd, STAGE_TIMEOUT, STAGE_OUTPUT_CAP)
        .with_context(|| format!("cannot run {git_program}"))?;
    if !output.ok() {
        bail!(
            "git {} failed: {}",
            args.first().copied().unwrap_or(""),
            output.failure()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// The commit for `content`, created in the stage repo at `stage` (made on
/// first use) under `refs/thegn/stage/<key>`. The same `key` reuses the commit.
pub(super) fn stage_commit(
    git_program: &str,
    stage: &Path,
    key: &str,
    content: &SnapshotContent,
    now_secs: i64,
) -> Result<String> {
    stage_commit_with_timeout(git_program, stage, key, content, now_secs, STAGE_TIMEOUT)
}

fn stage_commit_with_timeout(
    git_program: &str,
    stage: &Path,
    key: &str,
    content: &SnapshotContent,
    now_secs: i64,
    timeout: Duration,
) -> Result<String> {
    if !stage.join("HEAD").is_file() {
        secure_stage_dir(stage)?;
        let mut cmd = Command::new(git_program);
        cmd.args(["init", "--bare", "-q"]).arg(stage);
        let output = exec::run_bounded(cmd, timeout, STAGE_OUTPUT_CAP)
            .with_context(|| format!("cannot run {git_program}"))?;
        if !output.ok() {
            bail!("git init failed: {}", output.failure());
        }
    } else {
        secure_stage_dir(stage)?;
    }
    let refname = format!("refs/thegn/stage/{key}");
    let spec = format!("{refname}^{{commit}}");
    if let Ok(existing) = git(git_program, stage, &["rev-parse", "--verify", "-q", &spec])
        && !existing.is_empty()
    {
        return Ok(existing);
    }
    let data = stream(content, &refname, now_secs);
    let mut cmd = Command::new(git_program);
    cmd.arg("--git-dir")
        .arg(stage)
        .args(["fast-import", "--quiet", "--done"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    let output = exec::run_bounded_input(cmd, Some(data), STAGE_TIMEOUT, STAGE_OUTPUT_CAP)
        .context("fast-import failed")?;
    if !output.ok() {
        bail!("git fast-import failed: {}", output.failure());
    }
    let commit = git(git_program, stage, &["rev-parse", "--verify", &spec])?;
    prune(git_program, stage);
    Ok(commit)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::sprites::job::SnapshotSource;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    #[test]
    fn a_stalled_local_git_stage_command_is_bounded() {
        let dir = TempDir::new().unwrap();
        let source = dir.path().join("source");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("main.rs"), "fn main() {}\n").unwrap();
        let content = crate::sprites::job::DirSnapshot::new(&source)
            .capture()
            .unwrap();
        let fake_git = dir.path().join("git-stall");
        std::fs::write(&fake_git, "#!/bin/sh\nsleep 5\n").unwrap();
        std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o700)).unwrap();

        let result = stage_commit_with_timeout(
            fake_git.to_str().unwrap(),
            &dir.path().join("stage.git"),
            "snapshot",
            &content,
            0,
            Duration::from_millis(50),
        );
        assert!(result.is_err(), "the staging command must time out");
        assert_eq!(
            std::fs::metadata(dir.path().join("stage.git"))
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0,
            "the local staged snapshot must remain owner-only"
        );
    }
}

/// Best effort: keep only the newest stage refs so the stage repo stays small.
fn prune(git_program: &str, stage: &Path) {
    let Ok(listing) = git(
        git_program,
        stage,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname)",
            "refs/thegn/stage",
        ],
    ) else {
        return;
    };
    for old in listing.lines().skip(KEEP_STAGE_REFS) {
        if let Err(error) = git(git_program, stage, &["update-ref", "-d", old]) {
            tracing::debug!(%error, "ssh job: could not prune an old stage ref");
        }
    }
    if let Err(error) = git(git_program, stage, &["gc", "--auto", "--quiet"]) {
        tracing::debug!(%error, "ssh job: stage gc --auto did not run");
    }
}
