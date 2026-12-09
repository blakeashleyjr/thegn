//! `thegn scrub` checks or rewrites private literals in a worktree.

use anyhow::{Context, Result, bail};
use clap::Args;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use thegn_core::privacy_scrub::{Replacement, environment_rules, scrub};
use thegn_proc::{Limits, Stream};

#[derive(Debug, Clone, Args)]
pub struct ScrubArgs {
    /// Rewrite matching files. The default reports findings without writing.
    #[arg(long, conflicts_with = "check")]
    pub apply: bool,
    /// Check only; this is the default.
    #[arg(long)]
    pub check: bool,
    /// Restrict processing to these worktree-relative paths.
    #[arg(long = "paths", value_name = "PATH")]
    pub paths: Vec<PathBuf>,
    /// Include files that already have uncommitted changes.
    #[arg(long)]
    pub include_dirty: bool,
    /// Emit a JSON summary.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, serde::Serialize)]
struct Finding {
    file: String,
    line: usize,
}

pub fn run(cfg: &thegn_core::config::Config, args: ScrubArgs) -> Result<()> {
    let root = crate::cmd::resolve_worktree(None);
    let root = std::fs::canonicalize(&root).with_context(|| format!("resolving worktree {}", root.display()))?;
    let rules = effective_rules(cfg, &root)?;
    let (files, guard_findings) = if !args.paths.is_empty() {
        let requested = args.paths.iter().map(|path| confined_path(&root, path)).collect::<Result<Vec<_>>>()?;
        if cfg.privacy.guard.trim().is_empty() {
            (requested, Vec::new())
        } else {
            let (guarded, findings) = guard_scan(cfg, &root)?;
            let selected = requested.into_iter().filter(|path| guarded.contains(path)).collect();
            (selected, findings)
        }
    } else if !cfg.privacy.guard.trim().is_empty() {
        guard_scan(cfg, &root)?
    } else {
        (tracked_files(&root)?, Vec::new())
    };

    let applying = args.apply;
    let mut findings = guard_findings;
    for path in files {
        if !safe_text_file(&root, &path)? {
            continue;
        }
        if !args.include_dirty && is_dirty(&root, &path)? {
            continue;
        }
        let source = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let output = scrub(&source, &rules).map_err(anyhow::Error::msg)?;
        for (line, text) in output.lines().enumerate() {
            if rules.iter().any(|rule| text.contains(&rule.from)) {
                findings.push(Finding { file: relative(&root, &path), line: line + 1 });
            }
        }
        if applying && output != source {
            atomic_replace(&path, output.as_bytes())?;
        }
    }

    if applying && !cfg.privacy.guard.trim().is_empty() {
        let (remaining, guard_findings) = guard_scan(cfg, &root)?;
        findings = guard_findings;
        for path in remaining {
            if safe_text_file(&root, &path)? {
                let source = std::fs::read_to_string(&path)?;
                for (line, text) in source.lines().enumerate() {
                    if rules.iter().any(|rule| text.contains(&rule.from)) {
                        findings.push(Finding { file: relative(&root, &path), line: line + 1 });
                    }
                }
            }
        }
    }
    findings.sort_by(|a, b| a.file.cmp(&b.file).then(a.line.cmp(&b.line)));
    findings.dedup_by(|a, b| a.file == b.file && a.line == b.line);
    if args.json {
        crate::cmd::emit_json(&serde_json::json!({ "clean": findings.is_empty(), "findings": findings }))?;
    } else {
        for finding in &findings {
            eprintln!("{}:{}", finding.file, finding.line);
        }
    }
    if !findings.is_empty() {
        bail!("privacy scrub found {} remaining private string(s)", findings.len());
    }
    Ok(())
}

fn effective_rules(cfg: &thegn_core::config::Config, root: &Path) -> Result<Vec<Replacement>> {
    let home = match std::env::var("HOME") { Ok(value) => Some(value), Err(_) => None };
    let user = match std::env::var("USER") {
        Ok(value) => Some(value),
        Err(_) => match std::env::var("USERNAME") { Ok(value) => Some(value), Err(_) => None },
    };
    let worktrees = vec![root.to_string_lossy().into_owned(), cfg.worktrees_dir.clone()];
    let hosts = cfg.host.values().map(|host| host.ssh.host.clone()).collect::<Vec<_>>();
    let mut rules = environment_rules(home.as_deref(), user.as_deref(), &hosts, &worktrees);
    rules.extend(cfg.privacy.replacements.iter().cloned());
    thegn_core::privacy_scrub::ordered_rules(&rules).map_err(anyhow::Error::msg)
}

fn guard_scan(cfg: &thegn_core::config::Config, root: &Path) -> Result<(Vec<PathBuf>, Vec<Finding>)> {
    let mut words = cfg.privacy.guard.split_whitespace();
    let program = words.next().ok_or_else(|| anyhow::anyhow!("privacy guard is empty"))?;
    let output = run_guard(program, words, root)?;
    let stdout = String::from_utf8(output).context("privacy guard output was not UTF-8")?;
    let mut paths = Vec::new();
    let mut findings = Vec::new();
    for line in stdout.lines() {
        let Some((before_reason, _)) = line.rsplit_once(':') else { continue };
        let Some((path, line_number)) = before_reason.rsplit_once(':') else { continue };
        let Ok(line_number) = line_number.parse::<usize>() else { continue };
        let path = PathBuf::from(path);
        let full_path = if path.is_absolute() { path } else { root.join(&path) };
        findings.push(Finding { file: relative(root, &full_path), line: line_number });
        paths.push(full_path);
    }
    paths.sort();
    paths.dedup();
    Ok((paths, findings))
}

fn run_guard<'a>(program: &str, args: impl Iterator<Item = &'a str>, root: &Path) -> Result<Vec<u8>> {
    let cancel = AtomicBool::new(false);
    let mut command = Command::new(program);
    command.args(args).current_dir(root);
    let run = thegn_proc::run(
        &mut command,
        &Limits {
            timeout: Duration::from_secs(10),
            stdout: Stream::HeadOrFail { cap: 1024 * 1024 },
            stderr: Stream::HeadOrFail { cap: 1024 * 1024 },
            ..Limits::silent(Duration::from_secs(10))
        },
        &cancel,
    );
    if !run.success() && !run.exit_status().is_some_and(|status| status.code() == Some(1)) {
        bail!("privacy guard failed: {:?}", run.error());
    }
    Ok(run.stdout.bytes)
}

fn tracked_files(root: &Path) -> Result<Vec<PathBuf>> {
    let output = thegn_core::util::git_cmd(root).args(["ls-files", "-z"]).output()?;
    if !output.status.success() { bail!("git ls-files failed"); }
    Ok(output.stdout.split(|b| *b == 0).filter(|b| !b.is_empty()).map(|b| root.join(String::from_utf8_lossy(b).as_ref())).collect())
}

fn confined_path(root: &Path, path: &Path) -> Result<PathBuf> {
    if path.is_absolute() { bail!("scrub path must be worktree-relative: {}", path.display()); }
    let joined = root.join(path);
    let parent = joined.parent().ok_or_else(|| anyhow::anyhow!("invalid scrub path"))?;
    let parent = std::fs::canonicalize(parent).with_context(|| format!("resolving {}", path.display()))?;
    let canonical = parent.join(joined.file_name().ok_or_else(|| anyhow::anyhow!("invalid scrub path"))?);
    if !canonical.starts_with(root) { bail!("scrub path escapes the worktree: {}", path.display()); }
    Ok(canonical)
}

fn safe_text_file(root: &Path, path: &Path) -> Result<bool> {
    if !path.starts_with(root) || path.starts_with(root.join(".git")) { return Ok(false); }
    let metadata = match std::fs::symlink_metadata(path) { Ok(meta) => meta, Err(_) => return Ok(false) };
    if metadata.file_type().is_symlink() || !metadata.is_file() { return Ok(false); }
    let bytes = std::fs::read(path)?;
    Ok(!bytes.contains(&0) && std::str::from_utf8(&bytes).is_ok())
}

fn is_dirty(root: &Path, path: &Path) -> Result<bool> {
    let rel = path.strip_prefix(root).context("path escaped worktree")?;
    let output = thegn_core::util::git_cmd(root).args(["status", "--porcelain", "--"]).arg(rel).output()?;
    if !output.status.success() { bail!("git status failed"); }
    Ok(!output.stdout.is_empty())
}

fn atomic_replace(path: &Path, contents: &[u8]) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().ok_or_else(|| anyhow::anyhow!("file has no parent"))?)?;
    use std::io::Write;
    temp.write_all(contents)?;
    temp.flush()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)?.permissions().mode();
        temp.as_file().set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).to_string_lossy().into_owned()
}
