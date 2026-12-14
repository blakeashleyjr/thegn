//! Debugger integration — pure domain logic for launching a debugger session.
//!
//! thegn's debugger is BugStalker (`bs`): a self-contained Rust/Linux TUI
//! debugger installed from crates.io. It is acquired and pinned through the
//! shared [`crate::managed_tool`] resolver (a `Cargo` source), and launched as an
//! ordinary interactive program. Because a debug session is started inside a
//! thegn pane, it inherits that pane's sandbox and remote placement for free —
//! no DAP client and no extra wrapping needed.
//!
//! Everything here is pure and unit-tested: the pinned tool spec, the
//! platform gate (BugStalker is Linux-x86-64 only), and the session-argv
//! builders. The `cargo install` fetch and the process exec live in the host.

use crate::managed_tool::{Arch, ManagedTool, Os, Resolution, ToolOverride, UpdatePolicy};
use crate::seam::{Availability, ErrorClass, Kind, Probe, ProbeReport, SeamError};

/// Pinned BugStalker version (crates.io `bugstalker`). Bump to adopt a newer
/// debugger release.
pub const BS_PIN: &str = "0.4.6";

/// The BugStalker managed-tool spec: `cargo install bugstalker` (binary `bs`),
/// resolved override → PATH (`bs`) → managed `~/.thegn/tools/bugstalker/bin/bs`.
pub fn bs_tool() -> ManagedTool {
    ManagedTool::cargo("bugstalker", "bugstalker", "bs", BS_PIN)
        .with_policy(UpdatePolicy::Once)
        .with_path_fallbacks(&["bs"])
}

/// Whether BugStalker can run on `(os, arch)`. BugStalker supports **Linux
/// x86-64 only**; everywhere else thegn refuses rather than attempting an
/// install/launch that cannot work.
pub fn bs_supported(os: Os, arch: Arch) -> bool {
    os == Os::Linux && arch == Arch::X64
}

/// [`bs_supported`] for the host thegn is running on. `false` when the
/// platform can't be determined.
pub fn platform_supported() -> bool {
    match (Os::current(), Arch::current()) {
        (Some(os), Some(arch)) => bs_supported(os, arch),
        _ => false,
    }
}

/// A short, user-facing reason a debug session can't start here (or `None` when
/// it can). Used by the CLI/doctor to explain the platform gate.
pub fn unsupported_reason() -> Option<&'static str> {
    if platform_supported() {
        None
    } else {
        Some(
            "BugStalker supports only Linux on x86-64; install it there (or via your distro / nix) to debug on this host",
        )
    }
}

/// argv to launch `program` (with `args`) under the debugger: `bs
/// [bin_args…] <program> [-- args…]`. `bin_args` are the debugger's own extra
/// arguments (a `[managed_tools.bugstalker] args` override). BugStalker takes
/// the debugee as a positional argument and its arguments only after `--`, so
/// an option-looking debugee argument is never parsed as a `bs` flag. Callers
/// refuse an option-looking `program` first ([`program_refusal`]): `bs` would
/// parse it as its own flag, and a `--` in front of it would make it a debugee
/// argument instead.
pub fn launch_argv(
    bin: &str,
    bin_args: &[String],
    program: &str,
    args: &[String],
) -> Vec<String> {
    let mut argv = vec![bin.to_string()];
    argv.extend(bin_args.iter().cloned());
    argv.push(program.to_string());
    if !args.is_empty() {
        argv.push("--".to_string());
        argv.extend(args.iter().cloned());
    }
    argv
}

/// Why `program` cannot be launched under BugStalker, or `None` when it can. A
/// program name starting with `-` would be parsed as a `bs` option, so it is
/// refused with the `./`-prefixed spelling that names the same file.
pub fn program_refusal(program: &str) -> Option<String> {
    if program.is_empty() {
        return Some("debug program name is empty".to_string());
    }
    program.starts_with('-').then(|| {
        format!(
            "debug program '{program}' looks like an option and BugStalker would parse it as its own flag; use './{program}' to name the file"
        )
    })
}

/// Why `pid` cannot be attached to, or `None` when it can. BugStalker takes a
/// positive 32-bit pid; `0` and negative values name process groups, not a
/// process, and are refused.
pub fn pid_refusal(pid: i64) -> Option<String> {
    (pid <= 0 || pid > i64::from(i32::MAX)).then(|| {
        format!(
            "debug attach needs a positive process id (1..={}), got {pid}",
            i32::MAX
        )
    })
}

/// argv to attach the debugger to a running process: `bs [bin_args…] -p
/// <pid>`, with `bin_args` as in [`launch_argv`].
pub fn attach_argv(bin: &str, bin_args: &[String], pid: i64) -> Vec<String> {
    let mut argv = vec![bin.to_string()];
    argv.extend(bin_args.iter().cloned());
    argv.push("-p".to_string());
    argv.push(pid.to_string());
    argv
}

/// Debugger implementations accepted by the provider-neutral debug seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebugAdapterKind {
    BugStalker,
    Dap,
}

impl Kind for DebugAdapterKind {
    const ALL: &'static [Self] = &[Self::BugStalker, Self::Dap];

    fn as_str(self) -> &'static str {
        match self {
            Self::BugStalker => "bugstalker",
            Self::Dap => "dap",
        }
    }

    fn is_reserved(self) -> bool {
        matches!(self, Self::Dap)
    }
}

/// Operations supported by a debugger adapter. Optional operations are
/// available only when their corresponding capability is true.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct DebugAdapterCaps {
    pub launch: bool,
    pub attach: bool,
    pub breakpoints: bool,
    pub stepping: bool,
    pub variables: bool,
}

/// A stable refusal from the debug adapter seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebugAdapterError {
    Unsupported(&'static str),
    Platform(&'static str),
    /// The session target itself is invalid (an option-looking program name or
    /// a non-positive pid); the payload names what was wrong.
    InvalidTarget(&'static str),
}

impl std::fmt::Display for DebugAdapterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(op) => write!(f, "debug adapter does not support {op}"),
            Self::Platform(reason) => f.write_str(reason),
            Self::InvalidTarget(what) => write!(f, "invalid debug target: {what}"),
        }
    }
}

impl std::error::Error for DebugAdapterError {}

impl SeamError for DebugAdapterError {
    fn class(&self) -> ErrorClass {
        match self {
            Self::Unsupported(_) => ErrorClass::Unsupported,
            Self::Platform(_) => ErrorClass::NotInstalled,
            Self::InvalidTarget(_) => ErrorClass::Other,
        }
    }

    fn unsupported(op: &'static str) -> Self {
        Self::Unsupported(op)
    }
}

/// Provider-neutral debugger launch planning seam.
pub trait DebugAdapter: Probe + Send + Sync {
    fn kind(&self) -> DebugAdapterKind;
    fn caps(&self) -> DebugAdapterCaps;
    /// Plan a launch. `bin_args` are the debugger's own extra arguments (from a
    /// managed-tool override) and go right after `bin`.
    fn launch_argv(
        &self,
        bin: &str,
        bin_args: &[String],
        program: &str,
        args: &[String],
    ) -> Result<Vec<String>, DebugAdapterError>;
    /// Plan an attach; `bin_args` as in `launch_argv`.
    fn attach_argv(
        &self,
        _bin: &str,
        _bin_args: &[String],
        _pid: i64,
    ) -> Result<Vec<String>, DebugAdapterError> {
        Err(DebugAdapterError::unsupported("attach_argv"))
    }
}

/// BugStalker adapter; its default binary follows managed-tool resolution.
pub struct BugStalkerAdapter {
    over: Option<ToolOverride>,
}

impl BugStalkerAdapter {
    fn new(over: Option<ToolOverride>) -> Self {
        Self { over }
    }
}

impl DebugAdapter for BugStalkerAdapter {
    fn kind(&self) -> DebugAdapterKind {
        DebugAdapterKind::BugStalker
    }

    fn caps(&self) -> DebugAdapterCaps {
        DebugAdapterCaps {
            launch: true,
            attach: true,
            ..DebugAdapterCaps::default()
        }
    }

    fn launch_argv(
        &self,
        bin: &str,
        bin_args: &[String],
        program: &str,
        args: &[String],
    ) -> Result<Vec<String>, DebugAdapterError> {
        if let Some(reason) = unsupported_reason() {
            return Err(DebugAdapterError::Platform(reason));
        }
        if program_refusal(program).is_some() {
            return Err(DebugAdapterError::InvalidTarget(
                "program name must not be empty or start with '-'",
            ));
        }
        Ok(launch_argv(bin, bin_args, program, args))
    }

    fn attach_argv(
        &self,
        bin: &str,
        bin_args: &[String],
        pid: i64,
    ) -> Result<Vec<String>, DebugAdapterError> {
        if let Some(reason) = unsupported_reason() {
            return Err(DebugAdapterError::Platform(reason));
        }
        if pid_refusal(pid).is_some() {
            return Err(DebugAdapterError::InvalidTarget(
                "pid must be a positive 32-bit process id",
            ));
        }
        Ok(attach_argv(bin, bin_args, pid))
    }
}

impl Probe for BugStalkerAdapter {
    fn probe(&self) -> ProbeReport {
        let unsupported = unsupported_reason();
        let resolution = if unsupported.is_none() {
            Some(bs_tool().resolve(self.over.as_ref(), crate::util::which_path))
        } else {
            None
        };
        bugstalker_report(resolution.as_ref(), unsupported)
    }
}

fn bugstalker_report(
    resolution: Option<&Resolution>,
    unsupported: Option<&'static str>,
) -> ProbeReport {
    let availability = if let Some(reason) = unsupported {
        Availability::Unavailable(reason.to_string())
    } else if matches!(resolution, Some(Resolution::Managed { current: false, .. })) {
        Availability::Degraded(format!(
            "managed BugStalker {BS_PIN} not installed; run `thegn debug setup`"
        ))
    } else if let Some(Resolution::Override { path, .. } | Resolution::OnPath { path }) = resolution
        && !is_resolved_file(path)
    {
        Availability::Unavailable(format!(
            "BugStalker executable was not found as a file: {path}"
        ))
    } else {
        Availability::Ready
    };
    let mut report =
        ProbeReport::new("debug", "bugstalker", availability).with_caps(&DebugAdapterCaps {
            launch: true,
            attach: true,
            ..DebugAdapterCaps::default()
        });
    if let Some(resolution) = resolution {
        report = report.note(format!("bs: {} ({})", resolution.path(), resolution.tier()));
    }
    report.note("dap: reserved (THE-102)")
}

/// A portable presence check for a resolved executable path. It never starts
/// the debugger or inspects the target program; permission policy belongs to
/// the host platform layer.
fn is_resolved_file(path: &str) -> bool {
    std::path::Path::new(path).is_file()
}

/// Resolve an optional CLI adapter ID. The empty/default selection is the
/// built-in BugStalker adapter; reserved and unknown IDs fail before tool
/// resolution or installation.
pub fn select_adapter(id: Option<&str>) -> Result<DebugAdapterKind, String> {
    use crate::seam::Kind;

    let Some(id) = id else {
        return Ok(DebugAdapterKind::BugStalker);
    };
    let Some(kind) = DebugAdapterKind::ALL
        .iter()
        .copied()
        .find(|kind| kind.as_str() == id)
    else {
        return Err(format!(
            "unknown debug adapter '{id}'; available: {}",
            DebugAdapterKind::implemented()
                .map(DebugAdapterKind::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    };
    if kind.is_reserved() {
        return Err(format!("debug adapter '{id}' is reserved and unsupported"));
    }
    Ok(kind)
}

/// Build the selected adapter. BugStalker is currently the only selectable
/// implementation; DAP remains reserved vocabulary.
pub fn adapter_for(cfg: &crate::config::Config) -> Box<dyn DebugAdapter> {
    let tool = bs_tool();
    Box::new(BugStalkerAdapter::new(
        cfg.managed_tools.get(&tool.name).cloned(),
    ))
}

/// Probe the selected debugger adapter without reporting reserved DAP as a
/// configured provider.
pub fn probes(cfg: &crate::config::Config) -> Vec<ProbeReport> {
    vec![adapter_for(cfg).probe()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bs_tool_is_cargo_sourced_and_pinned() {
        let t = bs_tool();
        assert_eq!(t.name, "bugstalker");
        assert_eq!(t.version, BS_PIN);
        // Cargo source ⇒ no release asset; resolves to a managed bin named `bs`.
        assert_eq!(t.asset_for(Os::Linux, Arch::X64), None);
        assert!(t.bin_path().ends_with("bin/bs"));
        assert!(t.path_fallbacks.contains(&"bs".to_string()));
    }

    #[test]
    fn supported_only_on_linux_x64() {
        assert!(bs_supported(Os::Linux, Arch::X64));
        assert!(!bs_supported(Os::Linux, Arch::Arm64));
        assert!(!bs_supported(Os::Macos, Arch::X64));
        assert!(!bs_supported(Os::Macos, Arch::Arm64));
        assert!(!bs_supported(Os::Windows, Arch::X64));
        // The reason string is present iff the host is unsupported.
        assert_eq!(unsupported_reason().is_none(), platform_supported());
    }

    #[test]
    fn launch_argv_builds_program_and_args() {
        assert_eq!(
            launch_argv(
                "bs",
                &[],
                "./target/debug/app",
                &["--flag".into(), "x".into()]
            ),
            vec![
                "bs".to_string(),
                "./target/debug/app".into(),
                "--".into(),
                "--flag".into(),
                "x".into()
            ]
        );
        // No extra args → just the debugee.
        assert_eq!(
            launch_argv("/opt/bs", &[], "prog", &[]),
            vec!["/opt/bs".to_string(), "prog".into()]
        );
    }

    #[test]
    fn option_looking_programs_are_refused_with_a_path_hint() {
        // `thegn debug run -- --version` must not become `bs --version`.
        let refusal = program_refusal("--version").expect("refused");
        assert!(refusal.contains("'./--version'"), "{refusal}");
        assert!(program_refusal("-x").is_some());
        assert!(program_refusal("").is_some());
        assert_eq!(program_refusal("./--version"), None);
        assert_eq!(program_refusal("prog"), None);
        if platform_supported() {
            assert!(matches!(
                BugStalkerAdapter::new(None).launch_argv("bs", &[], "--version", &[]),
                Err(DebugAdapterError::InvalidTarget(_))
            ));
        }
    }

    #[test]
    fn non_positive_pids_are_refused() {
        for pid in [0, -1, i64::from(i32::MAX) + 1] {
            assert!(pid_refusal(pid).is_some(), "pid {pid} accepted");
        }
        assert_eq!(pid_refusal(1), None);
        assert_eq!(pid_refusal(i64::from(i32::MAX)), None);
        if platform_supported() {
            assert!(matches!(
                BugStalkerAdapter::new(None).attach_argv("bs", &[], 0),
                Err(DebugAdapterError::InvalidTarget(_))
            ));
        }
    }

    #[test]
    fn attach_argv_builds_pid_form() {
        assert_eq!(
            attach_argv("bs", &[], 4242),
            vec!["bs".to_string(), "-p".into(), "4242".into()]
        );
    }

    #[test]
    fn override_args_follow_the_binary_in_launch_and_attach() {
        // Regression: `[managed_tools.bugstalker] args` were dropped.
        let extra = vec!["--theme".to_string(), "none".to_string()];
        assert_eq!(
            launch_argv("/opt/bs", &extra, "prog", &["a".into()]),
            vec![
                "/opt/bs".to_string(),
                "--theme".into(),
                "none".into(),
                "prog".into(),
                "--".into(),
                "a".into()
            ]
        );
        assert_eq!(
            attach_argv("/opt/bs", &extra, 7),
            vec![
                "/opt/bs".to_string(),
                "--theme".into(),
                "none".into(),
                "-p".into(),
                "7".into()
            ]
        );
    }

    #[test]
    fn kind_has_bugstalker_implemented_and_dap_reserved() {
        assert_eq!(
            DebugAdapterKind::implemented().collect::<Vec<_>>(),
            vec![DebugAdapterKind::BugStalker]
        );
        assert_eq!(DebugAdapterKind::BugStalker.as_str(), "bugstalker");
        assert_eq!(DebugAdapterKind::Dap.as_str(), "dap");
        assert!(DebugAdapterKind::Dap.is_reserved());
    }

    #[test]
    fn bugstalker_adapter_argv_matches_the_legacy_builders() {
        use crate::seam::SeamError;

        let adapter = BugStalkerAdapter::new(None);
        let args = vec!["--flag".to_string(), "x".to_string()];
        assert_eq!(
            DebugAdapterError::Platform("unsupported").class(),
            ErrorClass::NotInstalled
        );
        assert_eq!(
            DebugAdapterError::Platform("unsupported").to_string(),
            "unsupported"
        );
        if platform_supported() {
            assert_eq!(
                adapter.launch_argv("bs", &args, "prog", &args).unwrap(),
                launch_argv("bs", &args, "prog", &args)
            );
            assert_eq!(
                adapter.attach_argv("bs", &args, 4242).unwrap(),
                attach_argv("bs", &args, 4242)
            );
        } else {
            assert!(matches!(
                adapter.launch_argv("bs", &[], "prog", &args),
                Err(DebugAdapterError::Platform(_))
            ));
            assert!(matches!(
                adapter.attach_argv("bs", &[], 4242),
                Err(DebugAdapterError::Platform(_))
            ));
        }
    }

    #[test]
    fn bugstalker_report_states() {
        let unsupported_reason = "unsupported platform";
        let unavailable = bugstalker_report(None, Some(unsupported_reason));
        assert_eq!(
            unavailable.availability,
            Availability::Unavailable(unsupported_reason.into())
        );

        let managed = Resolution::Managed {
            path: "/managed/bs".into(),
            current: false,
        };
        let degraded = bugstalker_report(Some(&managed), None);
        assert!(matches!(
            &degraded.availability,
            Availability::Degraded(reason) if reason.contains("thegn debug setup")
        ));

        let on_path = Resolution::OnPath {
            path: std::env::current_exe()
                .expect("test executable path")
                .to_string_lossy()
                .into_owned(),
        };
        let ready = bugstalker_report(Some(&on_path), None);
        assert_eq!(ready.availability, Availability::Ready);
        assert!(ready.notes.iter().any(|note| note.ends_with("(path)")));
        assert!(
            ready
                .notes
                .iter()
                .any(|note| note == "dap: reserved (THE-102)")
        );
        assert_eq!(ready.caps["launch"], serde_json::json!(true));
        assert_eq!(ready.caps["attach"], serde_json::json!(true));
        assert_eq!(ready.caps["breakpoints"], serde_json::json!(false));
        assert_eq!(ready.caps["stepping"], serde_json::json!(false));
        assert_eq!(ready.caps["variables"], serde_json::json!(false));
    }

    #[test]
    fn missing_override_is_not_reported_ready() {
        let missing = Resolution::Override {
            path: "/fixture/missing-bugstalker".into(),
            args: Vec::new(),
        };
        let report = bugstalker_report(Some(&missing), None);
        assert!(matches!(
            report.availability,
            Availability::Unavailable(reason) if reason.contains("not found as a file")
        ));
    }

    #[test]
    fn adapter_selection_defaults_explicitly_and_refuses_unsupported_ids() {
        assert_eq!(select_adapter(None), Ok(DebugAdapterKind::BugStalker));
        assert_eq!(
            select_adapter(Some("bugstalker")),
            Ok(DebugAdapterKind::BugStalker)
        );
        assert!(
            select_adapter(Some("dap"))
                .unwrap_err()
                .contains("reserved")
        );
        assert!(
            select_adapter(Some("custom"))
                .unwrap_err()
                .contains("unknown")
        );
    }

    #[test]
    fn default_attach_is_unsupported() {
        struct LaunchOnly;

        impl Probe for LaunchOnly {
            fn probe(&self) -> ProbeReport {
                ProbeReport::new("debug", "fixture", Availability::Ready)
            }
        }

        impl DebugAdapter for LaunchOnly {
            fn kind(&self) -> DebugAdapterKind {
                DebugAdapterKind::BugStalker
            }

            fn caps(&self) -> DebugAdapterCaps {
                DebugAdapterCaps {
                    launch: true,
                    ..DebugAdapterCaps::default()
                }
            }

            fn launch_argv(
                &self,
                _bin: &str,
                _bin_args: &[String],
                _program: &str,
                _args: &[String],
            ) -> Result<Vec<String>, DebugAdapterError> {
                Ok(Vec::new())
            }
        }

        use crate::seam::SeamError;
        let error = LaunchOnly.attach_argv("bs", &[], 1).unwrap_err();
        assert_eq!(error.class(), ErrorClass::Unsupported);
        assert_eq!(
            error.to_string(),
            "debug adapter does not support attach_argv"
        );
    }

    #[test]
    fn adapter_factory_and_probe_use_configured_override() {
        let mut cfg = crate::config::Config::default();
        cfg.managed_tools.insert(
            bs_tool().name,
            ToolOverride {
                path: "/fixture/bs".into(),
                args: Vec::new(),
            },
        );
        let adapter = adapter_for(&cfg);
        assert_eq!(adapter.kind(), DebugAdapterKind::BugStalker);
        assert_eq!(
            adapter.caps(),
            DebugAdapterCaps {
                launch: true,
                attach: true,
                ..DebugAdapterCaps::default()
            }
        );

        let reports = probes(&cfg);
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].seam, "debug");
        assert_eq!(reports[0].id, "bugstalker");
        if platform_supported() {
            assert!(
                reports[0]
                    .notes
                    .iter()
                    .any(|note| note == "bs: /fixture/bs (override)")
            );
        } else {
            assert!(matches!(
                &reports[0].availability,
                Availability::Unavailable(reason) if reason.contains("Linux on x86-64")
            ));
            assert!(!reports[0].notes.iter().any(|note| note.starts_with("bs:")));
        }
    }
}
