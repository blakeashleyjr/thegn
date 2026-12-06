//! Bounded, local-only access to Atuin's public search CLI.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use std::{io::Read, thread};
use thegn_svc::lsp::CancelToken;

pub(crate) const LIMIT: usize = 50;
const TIMEOUT: Duration = Duration::from_millis(300);
static ATUIN_FORMAT: OnceLock<Mutex<Option<Option<OutputFormat>>>> = OnceLock::new();

pub(crate) fn state_hint(enabled: bool, remote: bool, installed: bool) -> Option<&'static str> {
    if !enabled {
        Some("History is off; set [palette] atuin_history = true")
    } else if remote {
        Some("History is disabled for remote or sealed panes")
    } else if !installed {
        Some("Atuin not found")
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputFormat {
    Json,
    Plain,
}

pub(crate) fn format_for_version(version: &str) -> OutputFormat {
    let version = version
        .split_whitespace()
        .find(|part| part.chars().next().is_some_and(|ch| ch.is_ascii_digit()))
        .unwrap_or_default();
    let major = version
        .split('.')
        .next()
        .unwrap_or_default()
        .parse::<u32>()
        .unwrap_or(0);
    if major >= 18 {
        OutputFormat::Json
    } else {
        OutputFormat::Plain
    }
}

pub(crate) fn search_argv(
    query: &str,
    cwd: &Path,
    all_history: bool,
    format: OutputFormat,
) -> Vec<String> {
    let mut args = vec!["search".to_owned(), "--limit".to_owned(), LIMIT.to_string()];
    match format {
        OutputFormat::Json => args.extend(["--style".to_owned(), "json".to_owned()]),
        OutputFormat::Plain => args.extend(["--format".to_owned(), "{command}\u{1e}".to_owned()]),
    }
    if !all_history {
        args.extend(["--cwd".to_owned(), cwd.to_string_lossy().into_owned()]);
    }
    if !query.is_empty() {
        args.push(query.to_owned());
    }
    args
}

fn linked_worktree_repo_root(cwd: &Path, gitdir: &str) -> Option<std::path::PathBuf> {
    let gitdir = Path::new(gitdir.trim());
    let gitdir = if gitdir.is_absolute() {
        gitdir.to_path_buf()
    } else {
        cwd.join(gitdir)
    };
    let common_git_dir = gitdir.parent()?.parent()?;
    (common_git_dir.file_name()? == ".git")
        .then(|| common_git_dir.parent().map(Path::to_path_buf))
        .flatten()
}

fn repository_root(cwd: &Path) -> Option<std::path::PathBuf> {
    if cwd.join(".git").is_dir() {
        return Some(cwd.to_path_buf());
    }
    let marker = std::fs::read_to_string(cwd.join(".git")).ok()?;
    let gitdir = marker.trim().strip_prefix("gitdir:")?;
    linked_worktree_repo_root(cwd, gitdir)
}

pub(crate) fn sanitize_command(command: &str) -> Option<String> {
    if command.chars().any(char::is_control) {
        return None;
    }
    let command = command.trim();
    (!command.is_empty()).then(|| command.to_owned())
}

pub(crate) fn parse_output(output: &str, format: OutputFormat) -> Vec<String> {
    match format {
        OutputFormat::Json => {
            let values = serde_json::from_str::<serde_json::Value>(output)
                .ok()
                .and_then(|value| value.as_array().cloned())
                .unwrap_or_else(|| {
                    output
                        .lines()
                        .filter_map(|line| serde_json::from_str(line).ok())
                        .collect()
                });
            values
                .iter()
                .filter_map(|entry| entry.get("command").and_then(serde_json::Value::as_str))
                .filter_map(sanitize_command)
                .take(LIMIT)
                .collect()
        }
        OutputFormat::Plain => {
            let records = if output.contains('\u{1e}') {
                output.split('\u{1e}').collect::<Vec<_>>()
            } else if !output.contains('\n') {
                vec![output]
            } else {
                Vec::new()
            };
            records
                .into_iter()
                .filter_map(|record| {
                    let record = record.strip_prefix("\r\n").unwrap_or(record);
                    let record = record.strip_prefix('\n').unwrap_or(record);
                    let record = record.strip_suffix("\r\n").unwrap_or(record);
                    let record = record.strip_suffix('\n').unwrap_or(record);
                    sanitize_command(record)
                })
                .take(LIMIT)
                .collect()
        }
    }
}

fn output_with_deadline(
    args: &[String],
    cancel: &CancelToken,
    deadline: Instant,
) -> Option<std::process::Output> {
    let mut child = Command::new("atuin")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = thread::spawn(move || {
        let mut output = Vec::new();
        stdout.read_to_end(&mut output).map(|()| output)
    });
    loop {
        if cancel.is_cancelled() {
            if let Err(error) = child.kill() {
                tracing::debug!(target: "thegn::palette", %error, "could not stop cancelled Atuin search");
            }
            if let Err(error) = child.wait() {
                tracing::debug!(target: "thegn::palette", %error, "could not reap cancelled Atuin search");
            }
            return None;
        }
        match child.try_wait() {
            Ok(Some(_)) => {
                let status = child.wait().ok()?;
                let stdout = reader.join().ok()?.ok()?;
                return Some(std::process::Output {
                    status,
                    stdout,
                    stderr: Vec::new(),
                });
            }
            Ok(None) => {}
            Err(error) => {
                tracing::debug!(target: "thegn::palette", %error, "could not poll Atuin search");
                if let Err(kill_error) = child.kill() {
                    tracing::debug!(target: "thegn::palette", %kill_error, "could not stop Atuin search after poll failure");
                }
                if let Err(wait_error) = child.wait() {
                    tracing::debug!(target: "thegn::palette", %wait_error, "could not reap Atuin search after poll failure");
                }
                return None;
            }
        }
        if Instant::now() >= deadline {
            if let Err(error) = child.kill() {
                tracing::debug!(target: "thegn::palette", %error, "could not stop timed-out Atuin search");
            }
            if let Err(error) = child.wait() {
                tracing::debug!(target: "thegn::palette", %error, "could not reap timed-out Atuin search");
            }
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn installed_format(cancel: &CancelToken) -> Option<OutputFormat> {
    let cache = ATUIN_FORMAT.get_or_init(|| Mutex::new(None));
    let mut cached = cache.lock().unwrap_or_else(|poison| poison.into_inner());
    if let Some(format) = *cached {
        return format;
    }
    let probed = output_with_deadline(&["--version".to_owned()], cancel, Instant::now() + TIMEOUT)
        .filter(|output| output.status.success())
        .map(|output| format_for_version(&String::from_utf8_lossy(&output.stdout)));
    if cancel.is_cancelled() {
        return None;
    }
    *cached = Some(probed);
    probed
}

pub(crate) fn spawn_search(
    query: String,
    cwd: std::path::PathBuf,
    all_history: bool,
    remote_or_stream: bool,
    sg: u64,
    tx: tokio::sync::mpsc::UnboundedSender<crate::search_everywhere::AsyncSearchResult>,
    waker: termwiz::terminal::TerminalWaker,
    cancel: CancelToken,
) {
    tokio::task::spawn_blocking(move || {
        if cancel.is_cancelled() {
            return;
        }
        if remote_or_stream || thegn_core::remote::GitLoc::for_worktree(&cwd).is_remote() {
            let _sent = tx.send(
                crate::search_everywhere::AsyncSearchResult::HistoryMatches {
                    sg,
                    commands: Vec::new(),
                    hint: state_hint(true, true, true).map(str::to_owned),
                },
            );
            if let Err(error) = _sent {
                tracing::debug!(target: "thegn::palette", %error, "Atuin result consumer closed");
                return;
            }
            if let Err(error) = waker.wake() {
                tracing::debug!(target: "thegn::palette", %error, "could not wake palette for Atuin result");
            }
            return;
        }
        let search_deadline = Instant::now() + TIMEOUT;
        let (mut commands, mut hint, format) = match installed_format(&cancel) {
            _ if cancel.is_cancelled() => return,
            None => (
                Vec::new(),
                state_hint(true, false, false).map(str::to_owned),
                None,
            ),
            Some(format) => {
                let args = search_argv(&query, &cwd, all_history, format);
                match output_with_deadline(&args, &cancel, search_deadline) {
                    None if cancel.is_cancelled() => return,
                    Some(output) if output.status.success() => (
                        parse_output(&String::from_utf8_lossy(&output.stdout), format),
                        None,
                        Some(format),
                    ),
                    _ => (
                        Vec::new(),
                        Some("Atuin search timed out or failed".to_owned()),
                        Some(format),
                    ),
                }
            }
        };
        if hint.is_none()
            && !all_history
            && let Some(format) = format
        {
            if let Some(root) = repository_root(&cwd).filter(|root| root != &cwd) {
                let args = search_argv(&query, &root, false, format);
                match output_with_deadline(&args, &cancel, search_deadline) {
                    None if cancel.is_cancelled() => return,
                    Some(output) if output.status.success() => {
                        let mut seen = commands
                            .iter()
                            .cloned()
                            .collect::<std::collections::HashSet<_>>();
                        commands.extend(
                            parse_output(&String::from_utf8_lossy(&output.stdout), format)
                                .into_iter()
                                .filter(|command| seen.insert(command.clone())),
                        );
                        commands.truncate(LIMIT);
                    }
                    _ => hint = Some("Atuin repo-root search timed out or failed".to_owned()),
                }
            }
        }
        if let Err(error) = tx.send(
            crate::search_everywhere::AsyncSearchResult::HistoryMatches { sg, commands, hint },
        ) {
            tracing::debug!(target: "thegn::palette", %error, "Atuin result consumer closed");
            return;
        }
        if let Err(error) = waker.wake() {
            tracing::debug!(target: "thegn::palette", %error, "could not wake palette for Atuin result");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn argv_is_bounded_and_scoped_unless_all_history_is_selected() {
        assert_eq!(
            search_argv(
                "git status",
                Path::new("/work/tree"),
                false,
                OutputFormat::Json
            ),
            vec![
                "search",
                "--limit",
                "50",
                "--style",
                "json",
                "--cwd",
                "/work/tree",
                "git status"
            ]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
        );
        assert!(
            !search_argv("x", Path::new("/work/tree"), true, OutputFormat::Plain)
                .contains(&"--cwd".to_owned())
        );
        assert_eq!(
            search_argv("x", Path::new("/work/tree"), true, OutputFormat::Plain)[4],
            "{command}\u{1e}"
        );
    }

    #[test]
    fn linked_worktree_metadata_finds_the_repository_root() {
        assert_eq!(
            linked_worktree_repo_root(
                Path::new("/repo/.worktrees/feature"),
                "/repo/.git/worktrees/feature"
            ),
            Some(std::path::PathBuf::from("/repo"))
        );
    }

    #[test]
    fn version_selects_json_only_for_supported_major_versions() {
        assert_eq!(format_for_version("atuin 18.3.0"), OutputFormat::Json);
        assert_eq!(format_for_version("atuin 17.2.0"), OutputFormat::Plain);
        assert_eq!(format_for_version("unknown"), OutputFormat::Plain);
    }

    #[test]
    fn output_parser_skips_bad_and_unsafe_commands() {
        assert_eq!(
            parse_output(
                r#"[{"command":"git status"},{"command":"echo\nunsafe"},{"x":1}]"#,
                OutputFormat::Json
            ),
            vec!["git status".to_owned()]
        );
        assert_eq!(
            parse_output(
                "git status\u{1e}\necho\x1b[31munsafe\u{1e}\n",
                OutputFormat::Plain
            ),
            vec!["git status".to_owned()]
        );
        assert_eq!(
            parse_output(
                "{\"command\":\"one\"}\nnot json\n{\"command\":\"two\"}",
                OutputFormat::Json
            ),
            vec!["one".to_owned(), "two".to_owned()]
        );
        assert!(parse_output("partial one\npartial two", OutputFormat::Plain).is_empty());
    }

    #[test]
    fn sanitizer_rejects_control_characters_and_multiline_input() {
        assert_eq!(sanitize_command(" echo ok ").as_deref(), Some("echo ok"));
        assert_eq!(sanitize_command("echo one\necho two"), None);
        assert_eq!(sanitize_command("echo \u{1b}[31m"), None);
    }

    #[test]
    fn disabled_sources_have_single_safe_hints() {
        assert_eq!(
            state_hint(false, false, true),
            Some("History is off; set [palette] atuin_history = true")
        );
        assert_eq!(
            state_hint(true, true, true),
            Some("History is disabled for remote or sealed panes")
        );
        assert_eq!(state_hint(true, false, false), Some("Atuin not found"));
        assert_eq!(state_hint(true, false, true), None);
    }
}
