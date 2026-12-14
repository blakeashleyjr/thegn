//! Turning a captured snapshot into one git commit, locally, without touching
//! the worktree's own repository or index.
//!
//! The commit is built from the snapshot's bytes (not from `git add -A`), so it
//! holds exactly the files whose digest the job pinned: nothing the snapshot
//! denied (credentials, `.git`, agent homes) and nothing it ignored. It is
//! created in a private bare "stage" repo with `git fast-import`, then pushed
//! to the builder, so the builder never sees a dirty tree.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::sprites::job::SnapshotContent;

/// Stage refs kept in the stage repo; older ones are pruned.
const KEEP_STAGE_REFS: usize = 8;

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
    let output = Command::new(git_program)
        .arg("--git-dir")
        .arg(stage)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("cannot run {git_program}"))?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&output.stderr).trim()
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
    if !stage.join("HEAD").is_file() {
        std::fs::create_dir_all(stage)
            .with_context(|| format!("cannot create {}", stage.display()))?;
        let output = Command::new(git_program)
            .args(["init", "--bare", "-q"])
            .arg(stage)
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("cannot run {git_program}"))?;
        if !output.status.success() {
            bail!(
                "git init failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
    }
    let refname = format!("refs/thegn/stage/{key}");
    let spec = format!("{refname}^{{commit}}");
    if let Ok(existing) = git(git_program, stage, &["rev-parse", "--verify", "-q", &spec])
        && !existing.is_empty()
    {
        return Ok(existing);
    }
    let data = stream(content, &refname, now_secs);
    let mut child = Command::new(git_program)
        .arg("--git-dir")
        .arg(stage)
        .args(["fast-import", "--quiet", "--done"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot run {git_program} fast-import"))?;
    let mut stdin = child.stdin.take().context("fast-import has no stdin")?;
    let writer = thegn_core::thread_name::spawn_named("thegn-ssh-fi", move || {
        let result = stdin.write_all(&data);
        drop(stdin);
        result
    });
    let output = child.wait_with_output().context("fast-import failed")?;
    let written = writer
        .join()
        .map_err(|_| anyhow::anyhow!("the fast-import writer panicked"))?;
    if !output.status.success() {
        bail!(
            "git fast-import failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    written.context("cannot stream the snapshot to git fast-import")?;
    let commit = git(git_program, stage, &["rev-parse", "--verify", &spec])?;
    prune(git_program, stage);
    Ok(commit)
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
