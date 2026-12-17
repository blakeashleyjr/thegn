//! Bounded, local-only access to Atuin's public search CLI.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};
use thegn_svc::lsp::CancelToken;

pub(crate) const LIMIT: usize = 50;
const MAX_OUTPUT_BYTES: u64 = 1024 * 1024;
const MAX_ERROR_BYTES: u64 = 64 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(5);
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InsertionEligibility {
    pub enabled: bool,
    pub sealed: bool,
    pub same_target: bool,
    pub local: bool,
    pub shell_prompt: bool,
    pub known_busy: bool,
}

impl InsertionEligibility {
    pub(crate) fn allows(self) -> bool {
        self.enabled
            && !self.sealed
            && self.same_target
            && self.local
            && self.shell_prompt
            && !self.known_busy
    }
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
    let minor = version
        .split('.')
        .nth(1)
        .unwrap_or_default()
        .parse::<u32>()
        .unwrap_or(0);
    if major > 18 || (major == 18 && minor >= 26) {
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
        OutputFormat::Plain => args.extend(["--cmd-only".to_owned(), "--print0".to_owned()]),
    }
    let filter_mode = if all_history { "global" } else { "directory" };
    args.extend(["--filter-mode".to_owned(), filter_mode.to_owned()]);
    if !all_history {
        args.extend(["--cwd".to_owned(), cwd.to_string_lossy().into_owned()]);
    }
    args.push("--".to_owned());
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
    let mut directory = cwd;
    loop {
        let marker_path = directory.join(".git");
        if marker_path.is_dir() {
            return Some(directory.to_path_buf());
        }
        if let Ok(marker) = std::fs::read_to_string(&marker_path)
            && let Some(gitdir) = marker.trim().strip_prefix("gitdir:")
        {
            return linked_worktree_repo_root(directory, gitdir);
        }
        directory = directory.parent()?;
    }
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
            let records = if output.contains('\0') && output.ends_with('\0') {
                output[..output.len() - 1].split('\0').collect::<Vec<_>>()
            } else if output.contains('\0') {
                return Vec::new();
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

#[allow(
    clippy::disallowed_methods,
    reason = "each wait follows kill or an exited try_wait; the poll loop owns the deadline"
)]
fn output_with_deadline(
    args: &[String],
    cancel: &CancelToken,
    deadline: Instant,
) -> Option<std::process::Output> {
    if cancel.is_cancelled() || Instant::now() >= deadline {
        return None;
    }
    let mut child = Command::new("atuin")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("ATUIN_QUERY")
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let stderr = child.stderr.take()?;
    let (reader_tx, reader_rx) = mpsc::channel();
    let reader = thegn_core::thread_name::spawn_named("thegn-atuin-out", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
        let mut output = Vec::new();
        let result = stdout
            .take(MAX_OUTPUT_BYTES + 1)
            .read_to_end(&mut output)
            .and_then(|_| {
                if output.len() as u64 > MAX_OUTPUT_BYTES {
                    Err(std::io::Error::other(
                        "Atuin output exceeded its byte limit",
                    ))
                } else {
                    Ok(output)
                }
            });
        let _sent = reader_tx.send(result);
    });
    let (stderr_tx, stderr_rx) = mpsc::channel();
    let stderr_reader = thegn_core::thread_name::spawn_named("thegn-atuin-err", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
        let stderr = stderr;
        let mut output = Vec::new();
        let result = stderr
            .take(MAX_ERROR_BYTES + 1)
            .read_to_end(&mut output)
            .map(|_| output);
        let _sent = stderr_tx.send(result);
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
                let stdout = receive_until(&reader_rx, cancel, deadline)?.ok()?;
                let stderr = receive_until(&stderr_rx, cancel, deadline)?.ok()?;
                let _joined = reader.join();
                let _stderr_joined = stderr_reader.join();
                return Some(std::process::Output {
                    status,
                    stdout,
                    stderr,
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

fn receive_until<T>(
    receiver: &mpsc::Receiver<T>,
    cancel: &CancelToken,
    deadline: Instant,
) -> Option<T> {
    loop {
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return None;
        }
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .min(POLL_INTERVAL);
        match receiver.recv_timeout(wait) {
            Ok(value) => return Some(value),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
}

fn installed_format(cancel: &CancelToken, deadline: Instant) -> Option<OutputFormat> {
    let cache = ATUIN_FORMAT.get_or_init(|| Mutex::new(None));
    if let Some(format) = *cache.lock().unwrap_or_else(|poison| poison.into_inner()) {
        return format;
    }
    let probed = output_with_deadline(&["--version".to_owned()], cancel, deadline)
        .filter(|output| output.status.success())
        .map(|output| format_for_version(&String::from_utf8_lossy(&output.stdout)));
    if cancel.is_cancelled() || Instant::now() >= deadline {
        return None;
    }
    if let Some(format) = probed {
        *cache.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(Some(format));
    }
    probed
}

fn unsupported_option(stderr: &[u8]) -> bool {
    let message = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    message.contains("unknown option")
        || message.contains("unexpected argument")
        || message.contains("invalid value")
}

fn no_matches(output: &std::process::Output, format: OutputFormat) -> bool {
    output.status.code() == Some(1)
        && match format {
            OutputFormat::Json => String::from_utf8_lossy(&output.stdout).trim() == "[]",
            OutputFormat::Plain => output.stdout.is_empty(),
        }
}

fn should_search_repo_root(
    all_history: bool,
    commands_empty: bool,
    hint_is_none: bool,
    root_differs: bool,
) -> bool {
    !all_history && commands_empty && hint_is_none && root_differs
}

pub(crate) struct SearchRequest {
    pub query: String,
    pub cwd: std::path::PathBuf,
    pub all_history: bool,
    pub remote_or_stream: bool,
    pub sealed: bool,
    pub foreground_pid: Option<u32>,
    pub sg: u64,
    pub tx: tokio::sync::mpsc::UnboundedSender<crate::search_everywhere::AsyncSearchResult>,
    pub waker: termwiz::terminal::TerminalWaker,
    pub cancel: CancelToken,
    pub deadline: Instant,
}

pub(crate) fn spawn_search(request: SearchRequest) {
    tokio::task::spawn_blocking(move || {
        let SearchRequest {
            query,
            cwd,
            all_history,
            remote_or_stream,
            sealed,
            foreground_pid,
            sg,
            tx,
            waker,
            cancel,
            deadline: search_deadline,
        } = request;
        if cancel.is_cancelled() {
            return;
        }
        if Instant::now() >= search_deadline {
            return;
        }
        if remote_or_stream
            || sealed
            || !matches!(
                thegn_core::remote::GitLoc::for_worktree_checked(&cwd),
                Ok(thegn_core::remote::GitLoc::Local(_))
            )
        {
            let _sent = tx.send(
                crate::search_everywhere::AsyncSearchResult::HistoryMatches {
                    sg,
                    commands: Vec::new(),
                    hint: state_hint(true, true, true).map(str::to_owned),
                    known_busy: false,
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
        let known_busy = foreground_pid
            .is_some_and(|pid| crate::pane::foreground_program_for_pid(pid).is_some());
        if cancel.is_cancelled() || Instant::now() >= search_deadline {
            return;
        }
        let (mut commands, mut hint, format) = match installed_format(&cancel, search_deadline) {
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
                    Some(output) if no_matches(&output, format) => (Vec::new(), None, Some(format)),
                    Some(output)
                        if format == OutputFormat::Json && unsupported_option(&output.stderr) =>
                    {
                        let fallback = OutputFormat::Plain;
                        let fallback_args = search_argv(&query, &cwd, all_history, fallback);
                        match output_with_deadline(&fallback_args, &cancel, search_deadline) {
                            Some(output) if output.status.success() => (
                                parse_output(&String::from_utf8_lossy(&output.stdout), fallback),
                                None,
                                Some(fallback),
                            ),
                            Some(output) if no_matches(&output, fallback) => {
                                (Vec::new(), None, Some(fallback))
                            }
                            _ => (
                                Vec::new(),
                                Some("Atuin search timed out or failed".to_owned()),
                                Some(fallback),
                            ),
                        }
                    }
                    _ => (
                        Vec::new(),
                        Some("Atuin search timed out or failed".to_owned()),
                        Some(format),
                    ),
                }
            }
        };
        let root =
            if should_search_repo_root(all_history, commands.is_empty(), hint.is_none(), true) {
                repository_root(&cwd)
            } else {
                None
            };
        if should_search_repo_root(
            all_history,
            commands.is_empty(),
            hint.is_none(),
            root.as_ref().is_some_and(|root| root != &cwd),
        ) && let Some(format) = format
            && let Some(root) = root
        {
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
                Some(output) if no_matches(&output, format) => {}
                _ => hint = Some("Atuin repo-root search timed out or failed".to_owned()),
            }
        }
        if let Err(error) = tx.send(
            crate::search_everywhere::AsyncSearchResult::HistoryMatches {
                sg,
                commands,
                hint,
                known_busy,
            },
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
                "--filter-mode",
                "directory",
                "--cwd",
                "/work/tree",
                "--",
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
            "--print0"
        );
        let leading_hyphen =
            search_argv("--help", Path::new("/work/tree"), false, OutputFormat::Json);
        assert_eq!(
            leading_hyphen[leading_hyphen.len() - 2..]
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["--", "--help"]
        );
        let empty = search_argv("", Path::new("/work/tree"), false, OutputFormat::Json);
        assert_eq!(empty.last().map(String::as_str), Some("--"));
        assert!(
            empty
                .windows(2)
                .any(|pair| pair[0] == "--filter-mode" && pair[1] == "directory")
        );
        let all = search_argv("x", Path::new("/work/tree"), true, OutputFormat::Json);
        assert!(
            all.windows(2)
                .any(|pair| pair[0] == "--filter-mode" && pair[1] == "global")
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
    fn repository_root_walks_up_from_a_subdirectory() {
        let root = std::env::temp_dir().join(format!(
            "thegn-atuin-history-root-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or_default()
        ));
        let nested = root.join("src/nested");
        std::fs::create_dir_all(&nested).expect("create nested temporary worktree");
        std::fs::create_dir(root.join(".git")).expect("create repository marker");
        assert_eq!(repository_root(&nested), Some(root.clone()));
        std::fs::remove_dir_all(root).expect("remove temporary repository");
    }

    #[test]
    fn empty_worktree_results_qualify_for_repo_root_fallback() {
        assert!(should_search_repo_root(false, true, true, true));
        assert!(!should_search_repo_root(false, false, true, true));
        assert!(!should_search_repo_root(false, true, false, true));
        assert!(!should_search_repo_root(true, true, true, true));
        assert!(!should_search_repo_root(false, true, true, false));
    }

    #[test]
    fn version_selects_json_only_from_18_26() {
        assert_eq!(format_for_version("atuin 18.3.0"), OutputFormat::Plain);
        assert_eq!(format_for_version("atuin 18.25.0"), OutputFormat::Plain);
        assert_eq!(format_for_version("atuin 18.26.0"), OutputFormat::Json);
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
            parse_output("git status\0echo\x1b[31munsafe\0", OutputFormat::Plain),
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
        assert_eq!(
            parse_output(
                "echo one\u{1e}two\0multi\nline\0echo safe\0",
                OutputFormat::Plain
            ),
            vec!["echo safe".to_owned()]
        );
        assert!(unsupported_option(b"unexpected argument '--style'"));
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

    #[test]
    fn insertion_requires_the_same_opted_in_local_idle_shell_target() {
        let eligible = InsertionEligibility {
            enabled: true,
            sealed: false,
            same_target: true,
            local: true,
            shell_prompt: true,
            known_busy: false,
        };
        assert!(
            eligible.allows(),
            "daemon-backed local shell remains eligible"
        );
        assert!(
            !InsertionEligibility {
                local: false,
                ..eligible
            }
            .allows()
        );
        assert!(
            !InsertionEligibility {
                enabled: false,
                ..eligible
            }
            .allows()
        );
        assert!(
            !InsertionEligibility {
                sealed: true,
                ..eligible
            }
            .allows()
        );
        assert!(
            !InsertionEligibility {
                same_target: false,
                ..eligible
            }
            .allows()
        );
        assert!(
            !InsertionEligibility {
                known_busy: true,
                ..eligible
            }
            .allows()
        );
        assert!(
            !InsertionEligibility {
                shell_prompt: false,
                ..eligible
            }
            .allows()
        );
    }
}
