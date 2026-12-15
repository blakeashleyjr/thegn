//! `thegn debug <action>` — the debugger adapter seam and BugStalker adapter.
//!
//! BugStalker (`bs`) is acquired + pinned via the shared managed-tool resolver
//! (a `Cargo` source) and launched as an ordinary interactive program. Started
//! inside a thegn pane, a session inherits that pane's sandbox and remote
//! placement for free — so this verb performs no sandbox/placement wrapping
//! itself. Gated to BugStalker's supported platform (Linux x86-64).

use anyhow::{Result, bail};
use thegn_core::config::Config;
use thegn_core::debug::{self, bs_tool};
use thegn_core::seam::Kind;
use thegn_core::{msg, outln};

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum AdapterId {
    Bugstalker,
    Dap,
}

impl AdapterId {
    fn as_str(self) -> &'static str {
        match self {
            Self::Bugstalker => "bugstalker",
            Self::Dap => "dap",
        }
    }
}

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// Install/refresh the pinned BugStalker (`cargo install bugstalker`).
    Setup {
        /// Reinstall even if the pinned version is already present.
        #[arg(long)]
        force: bool,
    },
    /// List debugger adapter IDs and their support status.
    Adapters,
    /// Print the resolved `bs` binary path and which tier resolved it.
    Path {
        /// Adapter ID to resolve (currently only `bugstalker` is supported).
        #[arg(long)]
        adapter: Option<AdapterId>,
    },
    /// Debug a program under BugStalker: `bs <program> [-- args…]`. Run inside a
    /// thegn pane to debug within that pane's sandbox/placement.
    Run {
        /// Adapter ID to use (defaults to `bugstalker`).
        #[arg(long)]
        adapter: Option<AdapterId>,
        /// The program (debugee) to launch under the debugger.
        program: String,
        /// Arguments passed through to the debugee.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Attach BugStalker to a running process: `bs -p <pid>`.
    Attach {
        /// Adapter ID to use (defaults to `bugstalker`).
        #[arg(long)]
        adapter: Option<AdapterId>,
        /// PID of the process to attach to (a positive process id).
        #[arg(value_parser = clap::value_parser!(i64).range(1..=i64::from(i32::MAX)))]
        pid: i64,
    },
}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    run_with_exec(cfg, action, exec_replace)
}

fn run_with_exec(
    cfg: &Config,
    action: Action,
    mut exec: impl FnMut(Vec<String>) -> Result<()>,
) -> Result<()> {
    match action {
        Action::Setup { force } => setup(force),
        Action::Adapters => adapters(),
        Action::Path { adapter } => {
            let selected = select_adapter(adapter)?;
            debug_assert_eq!(selected, debug::DebugAdapterKind::BugStalker);
            path(cfg)
        }
        Action::Run {
            adapter,
            program,
            args,
        } => {
            let selected = select_adapter(adapter)?;
            // Refuse an option-looking program before resolving or installing.
            if debug::program_refusal(&program).is_some() {
                return Err(crate::public_refusal(
                    concat!(
                        "program names beginning with '-' are parsed as BugStalker options; ",
                        "prefix a file path with './' to launch it"
                    ),
                ));
            }
            let (bin, bin_args) = ensure_bin(cfg)?;
            let adapter = debug::adapter_for(cfg);
            debug_assert_eq!(adapter.kind(), selected);
            exec(adapter.launch_argv(&bin, &bin_args, &program, &args)?)
        }
        Action::Attach { adapter, pid } => {
            let selected = select_adapter(adapter)?;
            // Parsing already range-checks the pid; refuse again here so no
            // caller can reach resolution or installation with a bad pid.
            if let Some(reason) = debug::pid_refusal(pid) {
                bail!("{reason}");
            }
            let (bin, bin_args) = ensure_bin(cfg)?;
            let adapter = debug::adapter_for(cfg);
            debug_assert_eq!(adapter.kind(), selected);
            exec(adapter.attach_argv(&bin, &bin_args, pid)?)
        }
    }
}

fn select_adapter(id: Option<AdapterId>) -> Result<debug::DebugAdapterKind> {
    debug::select_adapter(id.map(AdapterId::as_str)).map_err(anyhow::Error::msg)
}

fn adapters() -> Result<()> {
    for kind in debug::DebugAdapterKind::ALL {
        let state = if kind.is_reserved() {
            "reserved"
        } else {
            "supported (default)"
        };
        outln!("{}: {state}", kind.as_str());
    }
    Ok(())
}

/// Refuse early on an unsupported platform with a clear, actionable message.
fn require_supported() -> Result<()> {
    if let Some(reason) = debug::unsupported_reason() {
        bail!("{reason}");
    }
    Ok(())
}

fn setup(force: bool) -> Result<()> {
    require_supported()?;
    let tool = bs_tool();
    if tool.needs_install(force) {
        msg::info(&format!("installing BugStalker {} via cargo", tool.version));
    }
    crate::managed_tool::install(&tool, force)?;
    msg::info(&format!("BugStalker ready — {}", tool.bin_path().display()));
    Ok(())
}

fn path(cfg: &Config) -> Result<()> {
    let tool = bs_tool();
    let res = tool.resolve(
        cfg.managed_tools.get(&tool.name),
        thegn_core::util::which_path,
    );
    outln!("bs: {} ({})", res.path(), res.tier());
    if let Some(reason) = debug::unsupported_reason() {
        outln!("note: {reason}");
    }
    Ok(())
}

/// Resolve `bs`, installing or verifying the managed copy when that's the
/// selected tier. Returns the binary path to exec only after that check, plus
/// the override's extra launch arguments (empty for the PATH/managed tiers).
fn ensure_bin(cfg: &Config) -> Result<(String, Vec<String>)> {
    require_supported()?;
    let tool = bs_tool();
    use thegn_core::managed_tool::Resolution;
    match tool.resolve(
        cfg.managed_tools.get(&tool.name),
        thegn_core::util::which_path,
    ) {
        Resolution::Override { path, args } => Ok((path, args)),
        Resolution::OnPath { path } => Ok((path, Vec::new())),
        Resolution::Managed { path, current } => {
            if !current {
                msg::info(&format!("installing BugStalker {} via cargo", tool.version));
            }
            crate::managed_tool::install(&tool, false)?;
            Ok((path, Vec::new()))
        }
    }
}

/// Replace this process with the debugger so it owns the terminal. The CLI verb
/// never runs on the compositor event loop, so exec-replacing is safe here.
#[cfg(unix)]
fn exec_replace(argv: Vec<String>) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let Some((program, args)) = argv.split_first() else {
        bail!("debugger launch plan is empty");
    };
    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    // Keep the diagnostic useful while avoiding configured path details in CLI output.
    let _error = cmd.exec();
    Err(crate::public_refusal(
        concat!(
            "failed to start the configured BugStalker debugger; ",
            "check [managed_tools.bugstalker].path and retry."
        ),
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::exec_replace;

    #[test]
    fn empty_launch_plan_is_an_error_not_a_panic() {
        assert!(exec_replace(Vec::new()).is_err());
    }
}

#[cfg(not(unix))]
fn exec_replace(_argv: Vec<String>) -> Result<()> {
    bail!("debug sessions require a Unix host")
}

#[cfg(test)]
mod tests {
    use super::Action;
    use clap::Parser;

    #[derive(clap::Parser)]
    struct Cli {
        #[command(subcommand)]
        action: Action,
    }

    #[test]
    fn attach_refuses_non_positive_pids_at_parse_time() {
        for pid in ["0", "-1", "2147483648"] {
            assert!(
                Cli::try_parse_from(["debug", "attach", pid]).is_err(),
                "pid {pid} was accepted"
            );
        }
        let parsed = Cli::try_parse_from(["debug", "attach", "4242"]).expect("valid pid parses");
        assert!(matches!(parsed.action, Action::Attach { pid: 4242, .. }));
    }

    #[test]
    fn run_keeps_an_option_looking_program_for_the_refusal() {
        // `thegn debug run -- --version` parses `--version` as the program;
        // `run` then refuses it before resolving BugStalker.
        let parsed = Cli::try_parse_from(["debug", "run", "--", "--version"]).expect("run parses");
        let Action::Run { program, .. } = parsed.action else {
            panic!("expected run");
        };
        assert!(thegn_core::debug::program_refusal(&program).is_some());
    }

    #[test]
    fn dispatched_run_renders_the_option_looking_program_refusal() {
        let parsed = Cli::try_parse_from(["debug", "run", "--", "--version"])
            .expect("run parses");
        let error = super::run(&thegn_core::config::Config::default(), parsed.action)
            .expect_err("option-looking program is refused before tool resolution");

        let rendered = crate::user_error_message(&error);
        assert!(rendered.contains("prefix a file path with './'"), "{rendered}");
        assert!(!rendered.contains("Check the command options"), "{rendered}");
    }
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod override_tests {
    use super::*;
    use thegn_core::managed_tool::ToolOverride;

    #[test]
    fn run_and_attach_pass_override_args_to_the_debugger() {
        let mut cfg = Config::default();
        cfg.managed_tools.insert(
            "bugstalker".into(),
            ToolOverride {
                path: "/stub/bs".into(),
                args: vec!["--theme".into(), "none".into()],
            },
        );

        let mut run_argv: Option<Vec<String>> = None;
        run_with_exec(
            &cfg,
            Action::Run {
                adapter: None,
                program: "program".into(),
                args: vec!["--verbose".into()],
            },
            |argv| {
                run_argv = Some(argv);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            run_argv.unwrap(),
            vec![
                "/stub/bs".to_string(),
                "--theme".to_string(),
                "none".to_string(),
                "program".to_string(),
                "--".to_string(),
                "--verbose".to_string(),
            ]
        );

        let mut attach_argv: Option<Vec<String>> = None;
        run_with_exec(
            &cfg,
            Action::Attach {
                adapter: None,
                pid: 42,
            },
            |argv| {
                attach_argv = Some(argv);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            attach_argv.unwrap(),
            vec![
                "/stub/bs".to_string(),
                "--theme".to_string(),
                "none".to_string(),
                "-p".to_string(),
                "42".to_string(),
            ]
        );
    }
}
