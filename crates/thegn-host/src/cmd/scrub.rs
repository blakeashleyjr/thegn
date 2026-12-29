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
    #[arg(long = "paths", value_name = "PATH", num_args = 1..)]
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
    #[serde(skip)]
    path: PathBuf,
    file: String,
    line: usize,
}

pub fn run(cfg: &thegn_core::config::Config, args: ScrubArgs) -> Result<()> {
    let root = crate::cmd::resolve_worktree(None);
    let root = std::fs::canonicalize(&root)
        .with_context(|| format!("resolving worktree {}", root.display()))?;
    let rules = effective_rules(cfg, &root)?;
    let explicit = args
        .paths
        .iter()
        .map(|path| confined_path(&root, path))
        .collect::<Result<Vec<_>>>()?;
    let has_guard = !cfg.privacy.guard.trim().is_empty();
    let (mut files, mut guard_findings) = if has_guard {
        guard_scan(cfg, &root)?
    } else {
        (tracked_files(&root)?, Vec::new())
    };
    if !explicit.is_empty() {
        let selected = explicit.iter().collect::<std::collections::HashSet<_>>();
        files.retain(|path| selected.contains(path));
        guard_findings.retain(|finding| explicit.contains(&finding.path));
    }

    let applying = args.apply;
    let mut findings = guard_findings;
    for path in files {
        if !safe_text_file(&root, &path)? {
            continue;
        }
        let inspected = std::fs::symlink_metadata(&path)?;
        let dirty = !args.include_dirty && is_dirty(&root, &path)?;
        let source = read_confined(&root, &path)?;
        if dirty {
            append_findings(&mut findings, &root, &path, &source, &rules)?;
            continue;
        }
        let output = scrub(&source, &rules).map_err(anyhow::Error::msg)?;
        append_findings(
            &mut findings,
            &root,
            &path,
            if applying { &output } else { &source },
            &rules,
        )?;
        if applying && output != source {
            atomic_replace(&root, &path, &inspected, &source, output.as_bytes())?;
        }
    }

    if applying && has_guard {
        let (remaining, guard_findings) = guard_scan(cfg, &root)?;
        findings = guard_findings
            .into_iter()
            .filter(|finding| explicit.is_empty() || explicit.contains(&finding.path))
            .collect();
        for path in remaining {
            if (explicit.is_empty() || explicit.contains(&path)) && safe_text_file(&root, &path)? {
                let source = read_confined(&root, &path)?;
                append_findings(&mut findings, &root, &path, &source, &rules)?;
            }
        }
    }
    findings.sort_by(|a, b| a.path.cmp(&b.path).then(a.line.cmp(&b.line)));
    findings.dedup_by(|a, b| a.path == b.path && a.line == b.line);
    if args.json {
        crate::cmd::emit_json(
            &serde_json::json!({ "clean": findings.is_empty(), "findings": findings }),
        )?;
    } else {
        for finding in &findings {
            thegn_core::outln!(
                "{}:{}",
                thegn_core::pipeline_report::display_cell(&finding.file),
                finding.line
            );
        }
    }
    if !findings.is_empty() {
        bail!(
            "privacy scrub found {} remaining private string(s)",
            findings.len()
        );
    }
    Ok(())
}

fn effective_rules(cfg: &thegn_core::config::Config, root: &Path) -> Result<Vec<Replacement>> {
    let home = std::env::var_os("HOME").and_then(|value| value.into_string().ok());
    let user = std::env::var_os("USER")
        .or_else(|| std::env::var_os("USERNAME"))
        .and_then(|value| value.into_string().ok());
    let worktrees = vec![
        root.to_string_lossy().into_owned(),
        cfg.worktrees_dir.clone(),
    ];
    let mut hosts = cfg
        .host
        .values()
        .map(|host| host.ssh.host.clone())
        .collect::<Vec<_>>();
    hosts.extend(
        cfg.env
            .values()
            .flat_map(|env| [env.ssh.host.clone(), env.ssh.jump_host.clone()]),
    );
    let mut rules = environment_rules(home.as_deref(), user.as_deref(), &hosts, &worktrees);
    let worktrees_dir = cfg.worktrees_dir.trim_end_matches('/');
    if !worktrees_dir.is_empty() {
        rules.push(Replacement {
            from: format!("{worktrees_dir}/*/"),
            to: "<worktree>/".into(),
        });
    }
    for rule in &cfg.privacy.replacements {
        let from = rule
            .from
            .replace("$HOME", home.as_deref().unwrap_or("$HOME"));
        if from.contains("{worktrees_dir}/*/") {
            rules.push(Replacement {
                from: from.replace("{worktrees_dir}", &cfg.worktrees_dir),
                to: rule.to.clone(),
            });
        } else {
            rules.push(Replacement {
                from,
                to: rule.to.clone(),
            });
        }
    }
    thegn_core::privacy_scrub::ordered_rules(&rules).map_err(anyhow::Error::msg)
}

pub(crate) fn scrub_outgoing(
    cfg: &thegn_core::config::Config,
    root: &Path,
    hook: &str,
    text: &str,
) -> Result<String> {
    if !cfg
        .privacy
        .hooks
        .iter()
        .any(|configured| configured == hook)
    {
        return Ok(text.to_owned());
    }
    scrub(text, &effective_rules(cfg, root)?).map_err(anyhow::Error::msg)
}

fn guard_scan(
    cfg: &thegn_core::config::Config,
    root: &Path,
) -> Result<(Vec<PathBuf>, Vec<Finding>)> {
    let mut words = cfg.privacy.guard.split_whitespace();
    let program = words
        .next()
        .ok_or_else(|| anyhow::anyhow!("privacy guard is empty"))?;
    let (output, exit_one) = run_guard(program, words, root)?;
    let mut paths = Vec::new();
    let mut findings = Vec::new();
    for line in output
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let Some((path, line_number)) = parse_guard_location_bytes(line) else {
            if exit_one {
                bail!("privacy guard emitted an invalid finding");
            }
            continue;
        };
        #[cfg(unix)]
        let path = {
            use std::os::unix::ffi::OsStringExt;
            PathBuf::from(std::ffi::OsString::from_vec(path.to_vec()))
        };
        #[cfg(not(unix))]
        let path =
            PathBuf::from(String::from_utf8(path.to_vec()).context("guard path was not UTF-8")?);
        let relative_path = if path.is_absolute() {
            path.strip_prefix(root).map_err(|_| {
                anyhow::anyhow!("privacy guard reported a path outside the worktree")
            })?
        } else {
            path.as_path()
        };
        let full_path = confined_path(root, relative_path)?;
        findings.push(Finding {
            path: full_path.clone(),
            file: relative(root, &full_path),
            line: line_number,
        });
        paths.push(full_path);
    }
    if exit_one && findings.is_empty() {
        bail!("privacy guard exited with findings status but reported none");
    }
    paths.sort();
    paths.dedup();
    Ok((paths, findings))
}

fn run_guard<'a>(
    program: &str,
    args: impl Iterator<Item = &'a str>,
    root: &Path,
) -> Result<(Vec<u8>, bool)> {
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
    if !run.success() && !matches!(&run.end, thegn_proc::End::LeaderExited) {
        bail!("privacy guard failed: {:?}", run.error());
    }
    if run.success() {
        return Ok((run.stdout.bytes, false));
    }
    if run.exit_status().and_then(|status| status.code()) != Some(1) {
        bail!("privacy guard failed: {:?}", run.error());
    }
    Ok((run.stdout.bytes, true))
}

fn parse_guard_location_bytes(line: &[u8]) -> Option<(&[u8], usize)> {
    let mut search = 0;
    while let Some(offset) = line[search..].iter().position(|byte| *byte == b':') {
        let index = search + offset;
        let tail = &line[index + 1..];
        let digits = tail.iter().take_while(|byte| byte.is_ascii_digit()).count();
        if digits > 0
            && tail.get(digits) == Some(&b':')
            && let Ok(number) = std::str::from_utf8(&tail[..digits]).ok()?.parse()
        {
            return Some((&line[..index], number));
        }
        search = index + 1;
    }
    None
}

#[expect(
    clippy::disallowed_methods,
    reason = "CLI command runs off the compositor loop; a blocking git call is sanctioned here"
)]
fn tracked_files(root: &Path) -> Result<Vec<PathBuf>> {
    let output = thegn_core::util::git_cmd(root)
        .args(["ls-files", "-z"])
        .output()?;
    if !output.status.success() {
        bail!("git ls-files failed");
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(output
            .stdout
            .split(|b| *b == 0)
            .filter(|b| !b.is_empty())
            .map(|b| root.join(std::ffi::OsStr::from_bytes(b)))
            .collect())
    }
    #[cfg(not(unix))]
    {
        Ok(output
            .stdout
            .split(|b| *b == 0)
            .filter(|b| !b.is_empty())
            .map(|b| {
                root.join(std::ffi::OsString::from(
                    String::from_utf8_lossy(b).into_owned(),
                ))
            })
            .collect())
    }
}

fn confined_path(root: &Path, path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        bail!("scrub path must be worktree-relative: {}", path.display());
    }
    if path.components().any(|part| {
        matches!(
            part,
            std::path::Component::ParentDir | std::path::Component::CurDir
        ) || part.as_os_str() == ".git"
    }) {
        bail!("scrub path contains a traversal or Git metadata component");
    }
    let joined = root.join(path);
    reject_symlink_components(root, &joined)?;
    Ok(joined)
}

fn safe_text_file(root: &Path, path: &Path) -> Result<bool> {
    if !path.starts_with(root)
        || path
            .strip_prefix(root)?
            .components()
            .any(|part| part.as_os_str() == ".git")
    {
        return Ok(false);
    }
    if reject_symlink_components(root, path).is_err() {
        return Ok(false);
    }
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(_) => return Ok(false),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Ok(false);
    }
    let bytes = std::fs::read(path)?;
    Ok(!bytes.contains(&0) && std::str::from_utf8(&bytes).is_ok())
}

#[expect(
    clippy::disallowed_methods,
    reason = "CLI command runs off the compositor loop; a blocking git call is sanctioned here"
)]
fn is_dirty(root: &Path, path: &Path) -> Result<bool> {
    let rel = path.strip_prefix(root).context("path escaped worktree")?;
    let output = thegn_core::util::git_cmd(root)
        .args(["status", "--porcelain", "--"])
        .arg(rel)
        .output()?;
    if !output.status.success() {
        bail!("git status failed");
    }
    Ok(!output.stdout.is_empty())
}

fn atomic_replace(
    root: &Path,
    path: &Path,
    inspected: &std::fs::Metadata,
    expected: &str,
    contents: &[u8],
) -> Result<()> {
    let current = read_confined(root, path)?;
    if current != expected {
        bail!("scrub target changed during processing");
    }
    let mut temp = tempfile::NamedTempFile::new_in(
        path.parent()
            .ok_or_else(|| anyhow::anyhow!("file has no parent"))?,
    )?;
    use std::io::Write;
    temp.write_all(contents)?;
    temp.flush()?;
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !crate::platform::scrub::same_file(inspected, &metadata)
    {
        bail!("scrub target changed during processing");
    }
    crate::platform::scrub::preserve_mode(inspected, temp.as_file())?;
    if read_confined(root, path)? != expected {
        bail!("scrub target changed before replacement");
    }
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn append_findings(
    findings: &mut Vec<Finding>,
    root: &Path,
    path: &Path,
    source: &str,
    rules: &[Replacement],
) -> Result<()> {
    for (line, text) in source.lines().enumerate() {
        if scrub(text, rules).map_err(anyhow::Error::msg)? != text {
            findings.push(Finding {
                path: path.to_path_buf(),
                file: relative(root, path),
                line: line + 1,
            });
        }
    }
    Ok(())
}

fn reject_symlink_components(root: &Path, path: &Path) -> Result<()> {
    let relative = path.strip_prefix(root).context("path escaped worktree")?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        if std::fs::symlink_metadata(&current)?
            .file_type()
            .is_symlink()
        {
            bail!("scrub path crosses a symlink");
        }
    }
    Ok(())
}

fn read_confined(root: &Path, path: &Path) -> Result<String> {
    if !safe_text_file(root, path)? {
        bail!("scrub target is not a regular worktree text file");
    }
    std::fs::read_to_string(path).with_context(|| format!("reading {}", relative(root, path)))
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_protocol_parses_colons_in_paths_and_diagnostics() {
        assert_eq!(
            parse_guard_location_bytes(b"dir:name/file:17: reason: detail"),
            Some((&b"dir:name/file"[..], 17))
        );
    }

    #[test]
    fn explicit_paths_reject_traversal_and_git_metadata() {
        let dir = tempfile::tempdir().unwrap();
        assert!(confined_path(dir.path(), Path::new("../outside")).is_err());
        assert!(confined_path(dir.path(), Path::new(".git/config")).is_err());
    }

    #[test]
    fn explicit_paths_refuse_symlinked_ancestors() {
        let dir = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let link = dir.path().join("linked");
        #[cfg(unix)]
        std::os::unix::fs::symlink(target.path(), &link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(target.path(), &link).unwrap();
        assert!(confined_path(dir.path(), Path::new("linked/file.txt")).is_err());
    }
}
