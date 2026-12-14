//! The `ast-grep` structural-search seam implementation (THE-5).
//!
//! This is the ONE file the ast-grep vendor CLI is allowed to live in (the
//! seams-not-vendors rule). It implements [`StructuralSearch`] by invoking
//! `ast-grep`/`sg` **argv-only** (never a shell), with `--json` output parsed
//! by the defensive core parser, and — critically — **never** with a write flag
//! (`--update-all`): ast-grep only *computes* matches and replacement text; the
//! guarded apply path in `crate::search_apply` is the sole writer.
//!
//! The subprocess is memory-capped via [`thegn_core::sandbox_cpucap::wrap_background_argv`]
//! (the shared `thegn.slice` ceiling) and must run off the event loop — the
//! search worker calls it from `spawn_blocking`.

use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use thegn_core::config::StructuralKind;
use thegn_core::sandbox_cpucap::wrap_background_argv;
use thegn_core::search_replace::{
    StructuralCaps, StructuralError, StructuralMatch, StructuralSearch, StructuralSpec,
    parse_ast_grep_json,
};
use thegn_proc::{End, GroupState, Leader, Limits, Stream, Which};

/// Upper bound on structural matches parsed from one invocation — bounds memory
/// against a pathological pattern.
pub(crate) const MAX_STRUCTURAL_MATCHES: usize = 5_000;
const AST_GREP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_AST_GREP_STDOUT: usize = 8 * 1024 * 1024;
const MAX_AST_GREP_STDERR_TAIL: usize = 16 * 1024;
const AST_GREP_READER_GRACE: Duration = Duration::from_millis(500);

/// The ast-grep provider. Resolves the vendor binary (`ast-grep`, else `sg`) at
/// call time so a mid-session install is picked up without a restart.
pub struct AstGrep;

impl AstGrep {
    /// The resolved vendor binary, or `None` when neither name is on PATH.
    fn binary() -> Option<String> {
        thegn_core::util::which_path("ast-grep")
            .map(|_| "ast-grep".to_string())
            .or_else(|| thegn_core::util::which_path("sg").map(|_| "sg".to_string()))
    }

    /// Build the argv for a search/rewrite. `--json` (never `--update-all`), the
    /// pattern and rewrite passed as single argv elements (no shell), the
    /// worktree searched from `root` as cwd. Wrapped in the background cap.
    fn build_argv(bin: &str, spec: &StructuralSpec) -> Vec<String> {
        let mut argv = vec![
            bin.to_string(),
            "run".to_string(),
            "--pattern".to_string(),
            spec.pattern.clone(),
            "--json".to_string(),
        ];
        if !spec.lang.trim().is_empty() {
            argv.push("--lang".to_string());
            argv.push(spec.lang.clone());
        }
        if let Some(rw) = &spec.rewrite {
            // `--rewrite` computes replacement text in the JSON; WITHOUT
            // `--update-all` ast-grep writes nothing. That omission is the
            // security contract — do not add a write flag here.
            argv.push("--rewrite".to_string());
            argv.push(rw.clone());
        }
        // Search the whole worktree (cwd = root).
        argv.push(".".to_string());
        wrap_background_argv(argv)
    }

    /// Run ast-grep off the event loop and parse its JSON. Blocking — call from
    /// `spawn_blocking`.
    fn run(
        &self,
        root: &Path,
        spec: &StructuralSpec,
    ) -> Result<Vec<StructuralMatch>, StructuralError> {
        let Some(bin) = Self::binary() else {
            return Err(StructuralError::not_installed("ast-grep"));
        };
        let argv = Self::build_argv(&bin, spec);
        let (prog, rest) = argv
            .split_first()
            .ok_or_else(|| StructuralError::other("empty argv"))?;
        // Off-loop: bounded subprocess supervision, always spawned from
        // spawn_blocking.
        let mut cmd = Command::new(prog);
        cmd.args(rest).current_dir(root);
        let out = run_capture(&mut cmd, AST_GREP_TIMEOUT)?;
        // Keep one sentinel beyond the retained bound so callers can tell
        // whether the parser stopped because it discarded an actual hit.
        parse_ast_grep_json(&out, MAX_STRUCTURAL_MATCHES + 1)
            .map_err(StructuralError::other)
    }
}

/// Run ast-grep with fixed wall-clock and output bounds. The vendor receives
/// stdin from null, and a descendant cannot keep either capture pipe open.
fn run_capture(cmd: &mut Command, timeout: Duration) -> Result<Vec<u8>, StructuralError> {
    let limits = Limits {
        quiesce_after_leader: Some(Duration::ZERO),
        term_grace: Duration::from_millis(200),
        reader_grace: AST_GREP_READER_GRACE,
        stdout: Stream::HeadOrFail {
            cap: MAX_AST_GREP_STDOUT,
        },
        stderr: Stream::Tail {
            cap: MAX_AST_GREP_STDERR_TAIL,
        },
        ..Limits::silent(timeout)
    };
    map_run(
        thegn_proc::run(cmd, &limits, &AtomicBool::new(false)),
        timeout,
    )
}

/// Map every bounded-run outcome to a provider error or successful JSON.
fn map_run(run: thegn_proc::Run, timeout: Duration) -> Result<Vec<u8>, StructuralError> {
    match run.end {
        End::Spawn(error) => {
            return Err(StructuralError::other(format!("ast-grep failed to launch: {error}")));
        }
        End::Supervise(error) => {
            return Err(StructuralError::other(format!("ast-grep supervision failed: {error}")));
        }
        End::Cancelled => return Err(StructuralError::other("ast-grep was cancelled")),
        End::TimedOut => {
            return Err(StructuralError::other(format!(
                "ast-grep timed out after {:.3}s",
                timeout.as_secs_f64()
            )));
        }
        End::OutputLimit(Which::Stdout) => {
            return Err(StructuralError::other("ast-grep output exceeded 8 MiB"));
        }
        End::OutputLimit(Which::Stderr) => {
            return Err(StructuralError::other("ast-grep stderr exceeded its limit"));
        }
        End::LeaderExited => {}
    }
    if run.group == GroupState::Survivors {
        return Err(StructuralError::other(
            "ast-grep descendants survived termination",
        ));
    }
    match run.leader {
        Leader::Reaped(status) if status.success() => {
            if !run.stdout.eof {
                return Err(StructuralError::other(
                    "ast-grep output incomplete: a descendant held the pipe open",
                ));
            }
            Ok(run.stdout.bytes)
        }
        Leader::Reaped(status) => {
            // ast-grep exits non-zero on a bad pattern / unsupported lang; a
            // no-match run exits 0 with an empty array. Preserve the actual tail.
            let stderr = String::from_utf8_lossy(&run.stderr.bytes);
            let tail = stderr
                .lines()
                .filter(|line| !line.trim().is_empty())
                .rev()
                .take(3)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("; ");
            Err(StructuralError::other(if tail.is_empty() {
                format!("ast-grep exited with status {status}")
            } else {
                tail
            }))
        }
        Leader::ReapFailed(error) => Err(StructuralError::other(format!(
            "ast-grep could not be reaped: {error}"
        ))),
        Leader::Detached | Leader::NotSpawned => Err(StructuralError::other(
            "ast-grep process was not reaped",
        )),
    }
}

impl StructuralSearch for AstGrep {
    fn id(&self) -> &'static str {
        "ast-grep"
    }
    fn caps(&self) -> StructuralCaps {
        StructuralCaps {
            search: true,
            rewrite: true,
        }
    }
    fn search(
        &self,
        root: &Path,
        spec: &StructuralSpec,
    ) -> Result<Vec<StructuralMatch>, StructuralError> {
        // A search never carries a rewrite.
        let spec = StructuralSpec {
            rewrite: None,
            ..spec.clone()
        };
        self.run(root, &spec)
    }
    fn rewrite(
        &self,
        root: &Path,
        spec: &StructuralSpec,
    ) -> Result<Vec<StructuralMatch>, StructuralError> {
        if spec.rewrite.is_none() {
            return Err(StructuralError::other(
                "rewrite called without a rewrite template",
            ));
        }
        self.run(root, spec)
    }
}

/// Resolve the configured structural provider, or `None` when the tier is
/// disabled (`none`) or selects a reserved kind. The returned box is ready to
/// call; whether the binary is present is discovered on first use (degrading to
/// [`StructuralError::not_installed`]).
pub fn provider(kind: StructuralKind) -> Option<Box<dyn StructuralSearch>> {
    match kind {
        StructuralKind::AstGrep => Some(Box::new(AstGrep)),
        StructuralKind::None => None,
        // Reserved kinds have no implementation in this build.
        StructuralKind::Comby | StructuralKind::Gritql => None,
    }
}

/// Whether the ast-grep vendor binary is available (offline probe input).
pub fn ast_grep_available() -> bool {
    AstGrep::binary().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use thegn_proc::{Capture, Containment};

    fn run_with(end: End, leader: Leader, stderr: &[u8]) -> thegn_proc::Run {
        thegn_proc::Run {
            end,
            group: GroupState::Drained,
            leader,
            leader_exited_first: true,
            stdout: Capture {
                eof: true,
                ..Capture::default()
            },
            stderr: Capture {
                bytes: stderr.to_vec(),
                eof: true,
                ..Capture::default()
            },
            containment: Containment::ProcessGroup,
            idle_expired: false,
        }
    }

    #[test]
    fn bounded_run_maps_timeout_and_output_limit() {
        let timeout = Duration::from_secs(10);
        let timed_out = map_run(
            run_with(End::TimedOut, Leader::NotSpawned, b""),
            timeout,
        )
        .unwrap_err();
        assert!(timed_out.message.contains("timed out after 10.000s"));

        let capped = map_run(
            run_with(
                End::OutputLimit(Which::Stdout),
                Leader::NotSpawned,
                b"",
            ),
            timeout,
        )
        .unwrap_err();
        assert!(capped.message.contains("output exceeded 8 MiB"));
    }

    #[test]
    fn bounded_run_times_out_a_hung_vendor_process() {
        let Some(mut command) = crate::platform::gate_test_shell("sleep 30") else {
            return;
        };
        let error = run_capture(&mut command, Duration::from_millis(100)).unwrap_err();
        assert!(error.message.contains("timed out after 0.100s"), "{error}");
    }

    #[test]
    fn bounded_run_rejects_stdout_over_8_mib_through_capture() {
        let Some(mut command) =
            crate::platform::gate_test_shell("head -c 10000000 /dev/zero")
        else {
            return;
        };
        let error = run_capture(&mut command, Duration::from_secs(10)).unwrap_err();
        assert!(error.message.contains("output exceeded 8 MiB"), "{error}");
    }

    #[test]
    fn nonzero_run_reports_last_three_nonempty_stderr_lines() {
        let Some(mut command) = crate::platform::gate_test_shell(
            "printf 'first\\nsecond\\n\\nthird\\nfourth\\n' >&2; exit 1",
        ) else {
            return;
        };
        let error = run_capture(&mut command, Duration::from_secs(1)).unwrap_err();
        assert_eq!(error.message, "second; third; fourth");
    }

    #[test]
    fn argv_is_argv_only_and_never_writes() {
        let spec = StructuralSpec {
            pattern: "console.log($A)".into(),
            lang: "ts".into(),
            rewrite: Some("logger.debug($A)".into()),
        };
        let argv = AstGrep::build_argv("ast-grep", &spec);
        // The pattern and rewrite ride as single argv elements (no shell).
        assert!(argv.contains(&"console.log($A)".to_string()));
        assert!(argv.contains(&"logger.debug($A)".to_string()));
        assert!(argv.contains(&"--json".to_string()));
        assert!(argv.contains(&"--lang".to_string()));
        assert!(argv.contains(&"ts".to_string()));
        // The security contract: NEVER a write flag.
        assert!(!argv.iter().any(|a| a == "--update-all" || a == "-U"));
    }

    #[test]
    fn argv_omits_lang_and_rewrite_when_absent() {
        let spec = StructuralSpec {
            pattern: "foo($A)".into(),
            lang: String::new(),
            rewrite: None,
        };
        let argv = AstGrep::build_argv("sg", &spec);
        assert!(!argv.contains(&"--lang".to_string()));
        assert!(!argv.contains(&"--rewrite".to_string()));
        assert_eq!(argv.last().map(String::as_str), Some("."));
    }

    #[test]
    fn provider_selection() {
        assert!(provider(StructuralKind::AstGrep).is_some());
        assert!(provider(StructuralKind::None).is_none());
        assert!(provider(StructuralKind::Comby).is_none());
    }

    #[test]
    fn caps_declare_both_ops() {
        let caps = AstGrep.caps();
        assert!(caps.search && caps.rewrite);
        assert_eq!(AstGrep.id(), "ast-grep");
    }
}
