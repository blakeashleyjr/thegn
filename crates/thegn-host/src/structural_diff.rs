//! Structural (difftastic) diff plumbing, shared by the `thegn diff --structural`
//! CLI verb and the full-screen DiffView modal.
//!
//! This is a **read-only** surface: difft is invoked as git's external diff with
//! the sanitizers deliberately OFF (structural output never feeds `git apply` —
//! every *stageable* diff keeps `SANITIZED_DIFF`/`--no-ext-diff` elsewhere). The
//! tool is resolved through an override → PATH → an already-installed managed
//! copy (managed downloads are disabled until reviewed SHA-256 pins ship),
//! bounded by a wall-clock timeout plus difft's own byte/graph limits, and every
//! failure falls back to the internal viewer — never blocking, never erroring.
//!
//! difft emits SGR ANSI; the modal path parses it with the pure
//! [`thegn_core::ansi_cells`] parser (unknown escapes stripped) so the diff is
//! composed in truecolor and quantized once at the `wire.rs` chokepoint.

use anyhow::{Context, Result};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use thegn_core::ansi_cells::{self, StyledLine};
use thegn_core::config::{Config, StructuralDiff};
use thegn_core::managed_tool::Resolution;
use thegn_core::remote::GitLoc;
use thegn_proc::{End, GroupState, Leader, Limits, Run, Stream, Which};

const MAX_STRUCTURAL_STDOUT: usize = 8 * 1024 * 1024;
const MAX_STRUCTURAL_STDERR_TAIL: usize = 16 * 1024;
const READER_GRACE: Duration = Duration::from_millis(500);

/// Resolve difft through an override → PATH → an already-installed managed
/// copy, returning a *usable* Git external-diff command — `None` when nothing
/// resolves (or the managed copy is not yet installed), so the caller degrades
/// to the internal viewer. Managed downloads are disabled until reviewed
/// SHA-256 pins ship.
pub fn resolve_difft(cfg: &Config) -> Option<String> {
    let tool = thegn_core::difft::difft_tool();
    let over = cfg.managed_tools.get(&tool.name);
    match tool.resolve(over, thegn_core::util::which_path) {
        Resolution::Override { path, args } => Some(
            std::iter::once(path)
                .chain(args)
                .map(|arg| thegn_core::util::sh_quote(&arg))
                .collect::<Vec<_>>()
                .join(" "),
        ),
        Resolution::OnPath { path } => Some(thegn_core::util::sh_quote(&path)),
        // Managed tier only counts when the pinned binary is actually present.
        Resolution::Managed { path, current } => current.then(|| thegn_core::util::sh_quote(&path)),
    }
}

/// The Git external-diff command a read-only diff surface should use under
/// `mode`, or `None` to render internally. `Off` never uses difft; `Auto`/`Difft`
/// both require the tool to resolve (the difference — whether to show a
/// "falling back" notice on a miss — is the caller's, keyed on the mode).
pub fn choose(cfg: &Config, mode: StructuralDiff) -> Option<String> {
    match mode {
        StructuralDiff::Off => None,
        StructuralDiff::Auto | StructuralDiff::Difft => resolve_difft(cfg),
    }
}

/// Bounds for a modal structural render.
#[derive(Debug, Clone, Copy)]
pub struct CaptureOpts {
    /// Content width difft lays out into (`DFT_WIDTH`).
    pub width: usize,
    /// Light terminal background (`DFT_BACKGROUND=light`) vs dark.
    pub light_bg: bool,
    /// Skip files whose diff exceeds this many bytes (`DFT_BYTE_LIMIT`).
    pub byte_limit: u64,
    /// Skip a file whose diff graph exceeds this many nodes (`DFT_GRAPH_LIMIT`).
    pub graph_limit: u64,
    /// Wall-clock ceiling for the whole difft run.
    pub timeout: Duration,
}

impl Default for CaptureOpts {
    fn default() -> Self {
        CaptureOpts {
            width: 120,
            light_bg: false,
            // difft's README is candid that it scales poorly on huge changes;
            // these mirror its own defaults' spirit and bound a runaway.
            byte_limit: 1_000_000,
            graph_limit: 3_000,
            timeout: Duration::from_secs(10),
        }
    }
}

/// The `DFT_*` environment difft reads (every flag has an env twin), for a run
/// routed through `git diff`'s external-diff hook.
fn dft_env(opts: &CaptureOpts) -> Vec<(String, String)> {
    vec![
        ("DFT_COLOR".into(), "always".into()),
        ("DFT_DISPLAY".into(), "inline".into()),
        ("DFT_WIDTH".into(), opts.width.max(20).to_string()),
        (
            "DFT_BACKGROUND".into(),
            if opts.light_bg { "light" } else { "dark" }.into(),
        ),
        ("DFT_BYTE_LIMIT".into(), opts.byte_limit.to_string()),
        ("DFT_GRAPH_LIMIT".into(), opts.graph_limit.to_string()),
    ]
}

/// Run `git diff <target>` through difft (as `GIT_EXTERNAL_DIFF`) and parse its
/// ANSI into styled lines for the modal. Off-loop (the caller spawns this on a
/// worker thread). Any failure is an `Err` the caller turns into a fall-back.
pub fn capture(
    loc: &GitLoc,
    target: &str,
    file: Option<&str>,
    difft: &str,
    opts: &CaptureOpts,
) -> Result<Vec<StyledLine>> {
    let mut args: Vec<&str> = vec![
        "-c",
        "diff.autoRefreshIndex=false",
        "-c",
        "diff.external=",
        "diff",
        "--no-textconv",
        target,
    ];
    if let Some(f) = file {
        args.push("--");
        args.push(f);
    }
    // GIT_EXTERNAL_DIFF replaces git's own diff with difft; the sanitizers are
    // intentionally absent — this output is never staged.
    let mut env: Vec<(&str, &str)> =
        vec![("GIT_EXTERNAL_DIFF", difft), ("GIT_TERMINAL_PROMPT", "0")];
    let dft = dft_env(opts);
    for (k, v) in &dft {
        env.push((k.as_str(), v.as_str()));
    }
    let mut cmd = loc.git_command_env(&env, &args);
    let raw = run_capture(&mut cmd, opts.timeout).context("difft capture")?;
    Ok(ansi_cells::parse_ansi(&raw))
}

/// Stream `thegn diff --structural` to the terminal: `git diff` through difft,
/// inheriting stdio so difft's own colours render natively. CLI-only (no event
/// loop), so it inherits stdio and blocks on the child.
// CLI path: `thegn diff --structural` runs synchronously.
#[expect(clippy::disallowed_methods)]
pub fn run_cli(loc: &GitLoc, target: &str, file: Option<&str>, difft: &str) -> Result<()> {
    let mut args: Vec<&str> = vec!["diff", target];
    if let Some(f) = file {
        args.push("--");
        args.push(f);
    }
    let env: Vec<(&str, &str)> = vec![
        ("GIT_EXTERNAL_DIFF", difft),
        ("DFT_COLOR", "always"),
        ("GIT_TERMINAL_PROMPT", "0"),
    ];
    let status = loc
        .git_command_env(&env, &args)
        .status()
        .context("failed to run git diff through difft")?;
    anyhow::ensure!(status.success(), "structural diff failed");
    Ok(())
}

/// Run `cmd` through the shared bounded runner (`thegn_proc`): its own process
/// group, stdout capped at 8 MiB (more ends the run), a 16 KiB stderr tail,
/// and the group terminated as soon as the leader exits so a descendant holding
/// a pipe cannot extend the capture beyond the reader grace.
fn run_capture(cmd: &mut Command, timeout: Duration) -> Result<String> {
    let limits = Limits {
        quiesce_after_leader: Some(Duration::ZERO),
        term_grace: Duration::from_millis(200),
        reader_grace: READER_GRACE,
        stdout: Stream::HeadOrFail {
            cap: MAX_STRUCTURAL_STDOUT,
        },
        stderr: Stream::Tail {
            cap: MAX_STRUCTURAL_STDERR_TAIL,
        },
        ..Limits::silent(timeout)
    };
    map_run(
        thegn_proc::run(cmd, &limits, &AtomicBool::new(false)),
        timeout,
    )
}

/// Pure mapping of a finished run to the captured text, with fixed precedence:
/// spawn, supervise, cancel, timeout, output limit, surviving group, then the
/// leader's exit status.
fn map_run(run: Run, timeout: Duration) -> Result<String> {
    match run.end {
        End::Spawn(error) => return Err(error).context("spawn difft"),
        End::Supervise(error) => return Err(error).context("supervise difft"),
        End::Cancelled => anyhow::bail!("difft capture cancelled"),
        End::TimedOut => anyhow::bail!("difft timed out after {}s", timeout.as_secs()),
        End::OutputLimit(Which::Stdout) => {
            anyhow::bail!("structural diff output exceeded 8 MiB")
        }
        End::OutputLimit(Which::Stderr) => {
            anyhow::bail!("structural diff stderr exceeded its limit")
        }
        End::LeaderExited => {}
    }
    if run.group == GroupState::Survivors {
        anyhow::bail!("difft descendants survived termination");
    }
    match run.leader {
        Leader::Reaped(status) if status.success() => {
            // A descendant that escaped the group and kept stdout open past the
            // reader grace leaves a partial capture; never present it as a diff.
            if !run.stdout.eof {
                anyhow::bail!("difft output incomplete: a descendant held the pipe open");
            }
            Ok(String::from_utf8_lossy(&run.stdout.bytes).into_owned())
        }
        Leader::Reaped(status) => anyhow::bail!(
            "difft exited {}: {}",
            status,
            String::from_utf8_lossy(&run.stderr.bytes).trim()
        ),
        Leader::ReapFailed(error) => Err(error).context("reap difft"),
        Leader::Detached | Leader::NotSpawned => anyhow::bail!("difft was not reaped"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use thegn_proc::{Capture, Containment};

    #[test]
    fn difft_override_args_are_appended_and_shell_quoted() {
        let mut cfg = Config::default();
        cfg.managed_tools.insert(
            "difft".into(),
            thegn_core::managed_tool::ToolOverride {
                path: "/opt/tools/difft binary".into(),
                args: vec!["--ignore-comments".into(), "value with spaces".into()],
            },
        );

        assert_eq!(
            resolve_difft(&cfg).as_deref(),
            Some("'/opt/tools/difft binary' --ignore-comments 'value with spaces'")
        );
    }

    fn shell_available() -> bool {
        crate::platform::gate_test_shell("true").is_some()
    }

    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.path().join("tracked.txt"), "before\n").unwrap();
        git(&dir, &["add", "tracked.txt"]);
        git(&dir, &["commit", "-q", "-m", "initial"]);
        std::fs::write(dir.path().join("tracked.txt"), "after\n").unwrap();
        dir
    }

    fn git(dir: &tempfile::TempDir, args: &[&str]) {
        #[expect(clippy::disallowed_methods, reason = "test fixture git command")]
        let output = thegn_core::util::git_cmd(dir.path())
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Structural Diff Test")
            .env("GIT_AUTHOR_EMAIL", "structural-diff@example.invalid")
            .env("GIT_COMMITTER_NAME", "Structural Diff Test")
            .env("GIT_COMMITTER_EMAIL", "structural-diff@example.invalid")
            .output()
            .unwrap();
        assert!(output.status.success(), "git command failed: {args:?}");
    }

    fn capture_with(difft: &str, timeout: Duration) -> Result<Vec<StyledLine>> {
        let dir = fixture();
        let opts = CaptureOpts {
            timeout,
            ..CaptureOpts::default()
        };
        capture(
            &GitLoc::Local(dir.path().to_path_buf()),
            "HEAD",
            None,
            difft,
            &opts,
        )
    }

    #[test]
    fn timeout_kills_external_diff_descendants() {
        if !shell_available() {
            return;
        }
        let dir = fixture();
        let marker = dir.path().join("survived");
        let snippet = format!("(sleep 1; touch '{}') & sleep 30 #", marker.display());
        let opts = CaptureOpts {
            timeout: Duration::from_millis(300),
            ..CaptureOpts::default()
        };
        let start = Instant::now();
        let result = capture(
            &GitLoc::Local(dir.path().to_path_buf()),
            "HEAD",
            None,
            &snippet,
            &opts,
        );
        assert!(result.is_err());
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_secs(2));
        assert!(
            !marker.exists(),
            "external-diff descendant survived timeout"
        );
    }

    #[test]
    fn descendant_held_pipe_does_not_block_capture() {
        if !shell_available() {
            return;
        }
        let start = Instant::now();
        let result = capture_with("echo ok; sleep 30 & #", Duration::from_secs(10));
        assert!(result.is_ok(), "capture failed: {result:?}");
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn oversized_stdout_is_rejected_after_bounded_drain() {
        if !shell_available() {
            return;
        }
        let result = capture_with("head -c 20000000 /dev/zero #", Duration::from_secs(10));
        let err = result.unwrap_err();
        assert!(format!("{err:#}").contains("exceeded 8 MiB"), "{err:#}");
    }

    fn run_with(end: End, group: GroupState, leader: Leader) -> Run {
        Run {
            end,
            group,
            leader,
            leader_exited_first: true,
            idle_expired: false,
            // Fully drained by default; the incomplete case sets `eof = false`.
            stdout: Capture {
                eof: true,
                ..Capture::default()
            },
            stderr: Capture::default(),
            containment: Containment::ProcessGroup,
        }
    }

    /// A real reaped exit status for `script`, or `None` without a shell.
    fn status_of(script: &str) -> Option<std::process::ExitStatus> {
        let mut command = crate::platform::gate_test_shell(script)?;
        thegn_proc::run(
            &mut command,
            &Limits::silent(Duration::from_secs(10)),
            &AtomicBool::new(false),
        )
        .exit_status()
    }

    #[test]
    fn map_run_maps_every_non_exit_end() {
        let timeout = Duration::from_secs(7);
        let err = |end: End| {
            format!(
                "{:#}",
                map_run(
                    run_with(end, GroupState::Unknown, Leader::NotSpawned),
                    timeout
                )
                .unwrap_err()
            )
        };
        let spawn = err(End::Spawn(std::io::Error::other("nope")));
        assert!(
            spawn.contains("spawn difft") && spawn.contains("nope"),
            "{spawn}"
        );
        let supervise = err(End::Supervise(std::io::Error::other("wait")));
        assert!(supervise.contains("supervise difft"), "{supervise}");
        assert!(err(End::Cancelled).contains("cancelled"));
        assert!(err(End::TimedOut).contains("difft timed out after 7s"));
        assert!(err(End::OutputLimit(Which::Stdout)).contains("exceeded 8 MiB"));
        assert!(err(End::OutputLimit(Which::Stderr)).contains("stderr"));
    }

    #[test]
    fn map_run_timeout_takes_precedence_over_a_survivor_group() {
        let run = run_with(End::TimedOut, GroupState::Survivors, Leader::Detached);
        let text = format!("{:#}", map_run(run, Duration::from_secs(1)).unwrap_err());
        assert!(text.contains("timed out"), "{text}");
    }

    #[test]
    fn map_run_survivors_after_a_clean_exit_are_an_error() {
        let Some(status) = status_of("exit 0") else {
            return;
        };
        let run = run_with(
            End::LeaderExited,
            GroupState::Survivors,
            Leader::Reaped(status),
        );
        let text = format!("{:#}", map_run(run, Duration::from_secs(1)).unwrap_err());
        assert!(text.contains("survived"), "{text}");
    }

    #[test]
    fn map_run_undrained_stdout_after_a_clean_exit_is_an_error() {
        let Some(status) = status_of("exit 0") else {
            return;
        };
        let mut run = run_with(
            End::LeaderExited,
            GroupState::Drained,
            Leader::Reaped(status),
        );
        run.stdout.bytes = b"partial".to_vec();
        run.stdout.eof = false;
        let text = format!("{:#}", map_run(run, Duration::from_secs(1)).unwrap_err());
        assert!(text.contains("output incomplete"), "{text}");
    }

    #[test]
    fn map_run_unreaped_leader_is_an_error() {
        for leader in [
            Leader::Detached,
            Leader::NotSpawned,
            Leader::ReapFailed(std::io::Error::other("reap")),
        ] {
            let run = run_with(End::LeaderExited, GroupState::Drained, leader);
            assert!(map_run(run, Duration::from_secs(1)).is_err());
        }
    }

    #[test]
    fn map_run_non_zero_exit_reports_the_trimmed_stderr_tail() {
        let Some(status) = status_of("exit 3") else {
            return;
        };
        let mut run = run_with(
            End::LeaderExited,
            GroupState::Drained,
            Leader::Reaped(status),
        );
        run.stderr.bytes = b"  boom: bad input \n".to_vec();
        run.stdout.bytes = b"ignored".to_vec();
        let text = format!("{:#}", map_run(run, Duration::from_secs(1)).unwrap_err());
        assert!(text.starts_with("difft exited "), "{text}");
        assert!(text.ends_with(": boom: bad input"), "{text}");
    }

    #[test]
    fn map_run_success_lossy_decodes_stdout_after_termination() {
        let Some(status) = status_of("exit 0") else {
            return;
        };
        // Quiesce-zero terminates the group after the leader, so Terminated is normal.
        let mut run = run_with(
            End::LeaderExited,
            GroupState::Terminated,
            Leader::Reaped(status),
        );
        run.stdout.bytes = vec![b'o', b'k', 0xff];
        assert_eq!(map_run(run, Duration::from_secs(1)).unwrap(), "ok\u{fffd}");
    }

    #[test]
    fn missing_difft_tool_is_an_error() {
        if !shell_available() {
            return;
        }
        let result = capture_with("/definitely/missing/thegn-difft", Duration::from_secs(5));
        assert!(result.is_err());
    }

    #[test]
    fn chosen_difft_path_with_a_space_runs_through_git() {
        if !shell_available() {
            return;
        }
        // Regression: git runs GIT_EXTERNAL_DIFF through `sh -c`, so an
        // unquoted override path containing a space was split at the space
        // and every structural render fell back.
        let tools = tempfile::tempdir().unwrap();
        let bin_dir = tools.path().join("My Tools");
        std::fs::create_dir(&bin_dir).unwrap();
        let script = bin_dir.join("difft");
        std::fs::write(&script, "#!/bin/sh\necho structural-ok\n").unwrap();
        if !thegn_core::testenv::set_executable(&script).unwrap() {
            return;
        }
        let mut cfg = Config::default();
        cfg.managed_tools.insert(
            thegn_core::difft::difft_tool().name.clone(),
            thegn_core::managed_tool::ToolOverride {
                path: script.to_string_lossy().into_owned(),
                args: Vec::new(),
            },
        );
        let difft = choose(&cfg, StructuralDiff::Difft).unwrap();
        let lines = capture_with(&difft, Duration::from_secs(10)).unwrap();
        assert_eq!(lines[0][0].text, "structural-ok");
    }

    #[test]
    fn dft_environment_clamps_width_and_sets_background() {
        let opts = CaptureOpts {
            width: 5,
            light_bg: true,
            ..CaptureOpts::default()
        };
        let env = dft_env(&opts);
        assert!(env.contains(&("DFT_WIDTH".into(), "20".into())));
        assert!(env.contains(&("DFT_BACKGROUND".into(), "light".into())));
    }

    #[test]
    fn binary_external_diff_output_is_lossy_decoded_without_panicking() {
        if !shell_available() {
            return;
        }
        let dir = fixture();
        let binary = dir.path().join("binary.dat");
        std::fs::write(&binary, [0_u8, 0xff, 0xfe, b'\n']).unwrap();
        git(&dir, &["add", "binary.dat"]);
        git(&dir, &["commit", "-q", "-m", "add binary fixture"]);
        std::fs::write(&binary, [0_u8, 0xff, 0xfd, b'\n']).unwrap();

        // Regression: external output containing NUL/invalid UTF-8 must survive
        // the lossy decoder and reach styled cells instead of panicking.
        let lines = capture(
            &GitLoc::Local(dir.path().to_path_buf()),
            "HEAD",
            Some("binary.dat"),
            "cat \"$5\" #",
            &CaptureOpts::default(),
        )
        .unwrap();
        let text: String = lines
            .iter()
            .flat_map(|line| line.iter().map(|run| run.text.as_str()))
            .collect();
        assert!(
            text.contains('\u{fffd}'),
            "invalid bytes were not lossy-decoded"
        );
    }

    #[test]
    fn large_structural_output_retains_the_full_below_cap_length() {
        if !shell_available() {
            return;
        }
        // Regression: an accidental smaller stdout cap must not truncate a
        // valid structural diff before the documented 8 MiB ceiling.
        let lines = capture_with(
            "head -c 6291456 /dev/zero | tr '\\000' x #",
            Duration::from_secs(10),
        )
        .unwrap();
        let length: usize = lines
            .iter()
            .flat_map(|line| line.iter())
            .map(|run| run.text.len())
            .sum();
        assert_eq!(length, 6 * 1024 * 1024);
    }

    #[test]
    fn stderr_flood_is_drained_while_stdout_is_collected() {
        if !shell_available() {
            return;
        }
        // Regression: reading stdout to completion before stderr deadlocks when
        // stderr exceeds the operating system pipe capacity.
        let start = Instant::now();
        let lines = capture_with(
            "head -c 2097152 /dev/zero | tr '\\000' e >&2; echo ok #",
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(lines[0][0].text, "ok");
    }

    #[test]
    fn structural_diff_has_only_read_only_callers_and_owns_external_diff_env() {
        fn rust_sources(dir: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    rust_sources(&path, files);
                } else if path.extension().is_some_and(|extension| extension == "rs") {
                    files.push(path);
                }
            }
        }

        let source_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rust_sources(&source_dir, &mut files);
        let own_path = source_dir.join("structural_diff.rs");
        let actions_path = source_dir.join("actions.rs");
        let cli_path = source_dir.join("cmd/diff.rs");
        let mut capture_callers = Vec::new();
        let mut cli_callers = Vec::new();
        for path in files {
            let source = std::fs::read_to_string(&path).unwrap();
            if path == own_path {
                assert!(source.contains("GIT_EXTERNAL_DIFF"));
                continue;
            }
            assert!(
                !source.contains("GIT_EXTERNAL_DIFF"),
                "{} contains GIT_EXTERNAL_DIFF outside structural_diff.rs",
                path.display()
            );
            if source.contains("structural_diff::capture") {
                capture_callers.push(path.clone());
                assert_eq!(path, actions_path, "unexpected structural capture caller");
                assert!(source.contains("fn spawn_diff_view_fetch("));
            }
            if source.contains("structural_diff::run_cli") {
                cli_callers.push(path);
                assert_eq!(
                    cli_callers.last(),
                    Some(&cli_path),
                    "unexpected structural CLI caller"
                );
            }
        }
        let source = std::fs::read_to_string(&own_path).unwrap();
        assert!(source.contains("diff.autoRefreshIndex=false"));
        assert!(source.contains("diff.external="));
        assert!(source.contains("\"--no-textconv\""));
        assert!(source.contains("(\"GIT_EXTERNAL_DIFF\", difft)"));
        assert_eq!(
            capture_callers.as_slice(),
            std::slice::from_ref(&actions_path)
        );
        assert_eq!(cli_callers.as_slice(), std::slice::from_ref(&cli_path));
    }
}
