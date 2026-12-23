//! Pure planning for handing a worktree or one of its files to an editor.
//!
//! [`Editor`] is the only editor/IDE abstraction. Logical providers build
//! structured argv in the sibling implementation modules; the custom command
//! ladder remains for compatibility and is represented as a shell argv.

use crate::config::{Config, EditorOpenIn};
use crate::seam::{Availability, ErrorClass, Probe, ProbeReport, SeamError};
use crate::util;
use std::path::{Component, Path, PathBuf};

mod cursor;
mod emacs;
mod jetbrains;
mod nvim_remote;
pub mod providers;
mod vscode;
mod zed;

pub use providers::EditorProvider;

/// The legacy file-open request. New handoff callers should construct an
/// [`EditorTarget`], which carries the worktree containment invariant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenRequest<'a> {
    pub path: &'a str,
    pub line: Option<usize>,
    pub col: Option<usize>,
}

/// A validated handoff target.
///
/// `worktree` is absolute. `file`, when present, is normalized and relative to
/// it; lexical traversal above the worktree is rejected without touching the
/// filesystem. Line and column numbers are 1-based.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub struct EditorTarget {
    worktree: PathBuf,
    file: Option<PathBuf>,
    line: Option<usize>,
    col: Option<usize>,
}

impl EditorTarget {
    pub fn new(
        worktree: impl Into<PathBuf>,
        file: Option<impl AsRef<Path>>,
        line: Option<usize>,
        col: Option<usize>,
    ) -> Result<Self, EditorError> {
        let worktree = worktree.into();
        if worktree.as_os_str().is_empty() {
            return Err(EditorError::InvalidTarget("worktree is empty".into()));
        }
        if !worktree.is_absolute() {
            return Err(EditorError::InvalidTarget(
                "worktree must be an absolute path".into(),
            ));
        }
        if line == Some(0) || col == Some(0) {
            return Err(EditorError::InvalidTarget(
                "line and column are 1-based".into(),
            ));
        }

        let file = match file {
            Some(path) => Some(normalize_relative(path.as_ref())?),
            None => None,
        };
        if file.is_none() && (line.is_some() || col.is_some()) {
            return Err(EditorError::InvalidTarget(
                "line or column requires a file".into(),
            ));
        }
        if col.is_some() && line.is_none() {
            return Err(EditorError::InvalidTarget("column requires a line".into()));
        }

        Ok(Self {
            worktree,
            file,
            line,
            col,
        })
    }

    pub fn project(worktree: impl Into<PathBuf>) -> Result<Self, EditorError> {
        Self::new(worktree, Option::<&Path>::None, None, None)
    }

    pub fn file(
        worktree: impl Into<PathBuf>,
        file: impl AsRef<Path>,
        line: Option<usize>,
        col: Option<usize>,
    ) -> Result<Self, EditorError> {
        Self::new(worktree, Some(file), line, col)
    }

    pub fn worktree(&self) -> &Path {
        &self.worktree
    }

    pub fn relative_file(&self) -> Option<&Path> {
        self.file.as_deref()
    }

    pub fn line(&self) -> Option<usize> {
        self.line
    }

    pub fn col(&self) -> Option<usize> {
        self.col
    }

    pub fn path(&self) -> PathBuf {
        self.file
            .as_ref()
            .map_or_else(|| self.worktree.clone(), |file| self.worktree.join(file))
    }

    pub fn operation(&self) -> EditorOperation {
        if self.file.is_some() {
            EditorOperation::OpenFile
        } else {
            EditorOperation::OpenDirectory
        }
    }

    /// Compatibility for callers that have not yet supplied a worktree. This
    /// is intentionally private: only [`OpenRequest`] can bypass target policy.
    ///
    /// Legacy paths skip worktree validation and reach programs as a bare
    /// argument, so a relative path that starts with `-` (`-c:!cmd`,
    /// `--cmd=...`) is anchored with `./`: quoting stops shell injection but
    /// not option injection into vim, nano or code.
    fn legacy(req: &OpenRequest<'_>) -> Self {
        let file = if req.path.starts_with('-') {
            PathBuf::from(format!("./{}", req.path))
        } else {
            PathBuf::from(req.path)
        };
        Self {
            worktree: PathBuf::new(),
            file: Some(file),
            line: req.line,
            col: req.col,
        }
    }
}

fn normalize_relative(path: &Path) -> Result<PathBuf, EditorError> {
    if path.as_os_str().is_empty() {
        return Err(EditorError::InvalidTarget("file path is empty".into()));
    }
    if path.is_absolute() {
        return Err(EditorError::InvalidTarget(
            "file path must be worktree-relative".into(),
        ));
    }

    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => normalized.push(part),
            Component::ParentDir => {
                if !normalized.pop() {
                    return Err(EditorError::InvalidTarget(
                        "file path escapes the worktree".into(),
                    ));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(EditorError::InvalidTarget(
                    "file path must be worktree-relative".into(),
                ));
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(EditorError::InvalidTarget("file path is empty".into()));
    }
    Ok(normalized)
}

/// Which optional operation produced a launch plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EditorOperation {
    OpenFile,
    OpenDirectory,
}

/// Where the launch should run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    Pane,
    External,
}

/// A substrate-free launch plan. `command` is retained temporarily for old
/// host call sites; it is derived from `argv` for logical providers. New code
/// executes `argv` directly and applies `cwd` at the host edge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorLaunch {
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub placement: Placement,
    pub provider: &'static str,
    pub operation: EditorOperation,
    pub command: String,
}

impl EditorLaunch {
    pub(super) fn direct(
        provider: &'static str,
        argv: Vec<String>,
        target: &EditorTarget,
        placement: Placement,
    ) -> Self {
        let command = argv_shell_line(&argv);
        Self {
            argv,
            cwd: target.worktree.clone(),
            placement,
            provider,
            operation: target.operation(),
            command,
        }
    }

    fn shell(
        provider: &'static str,
        command: String,
        target: &EditorTarget,
        placement: Placement,
    ) -> Self {
        Self {
            argv: crate::shellinv::run_argv(&util::shell(), &command),
            cwd: target.worktree.clone(),
            placement,
            provider,
            operation: target.operation(),
            command,
        }
    }
}

fn argv_shell_line(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| util::sh_quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

/// What the resolved editor can do. Optional operation bits exactly match the
/// trait methods a provider implements.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub struct EditorCaps {
    pub open_file: bool,
    pub open_directory: bool,
    pub line: bool,
    pub column: bool,
    pub external: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorError {
    NotConfigured(&'static str),
    Unsupported(&'static str),
    InvalidTarget(String),
    Other(String),
}

impl std::fmt::Display for EditorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EditorError::NotConfigured(w) => write!(f, "no editor: {w}"),
            EditorError::Unsupported(op) => write!(f, "editor does not support {op}"),
            EditorError::InvalidTarget(m) => write!(f, "invalid editor target: {m}"),
            EditorError::Other(m) => f.write_str(m),
        }
    }
}
impl std::error::Error for EditorError {}
impl SeamError for EditorError {
    fn class(&self) -> ErrorClass {
        match self {
            EditorError::NotConfigured(_) => ErrorClass::NotConfigured,
            EditorError::Unsupported(_) => ErrorClass::Unsupported,
            EditorError::InvalidTarget(_) | EditorError::Other(_) => ErrorClass::Other,
        }
    }
    fn unsupported(op: &'static str) -> Self {
        EditorError::Unsupported(op)
    }
}

/// The only editor/IDE seam. Planning is synchronous and performs no I/O.
pub trait Editor: Probe + Send + Sync {
    fn id(&self) -> &'static str;
    fn caps(&self) -> EditorCaps;

    fn open_file(&self, _target: &EditorTarget) -> Result<EditorLaunch, EditorError> {
        Err(EditorError::unsupported("open_file"))
    }

    fn open_directory(&self, _target: &EditorTarget) -> Result<EditorLaunch, EditorError> {
        Err(EditorError::unsupported("open_directory"))
    }

    fn open_target(&self, target: &EditorTarget) -> Result<EditorLaunch, EditorError> {
        let caps = self.caps();
        match target.operation() {
            EditorOperation::OpenFile if !caps.open_file => {
                return Err(EditorError::unsupported("open_file"));
            }
            EditorOperation::OpenDirectory if !caps.open_directory => {
                return Err(EditorError::unsupported("open_directory"));
            }
            _ => {}
        }
        if target.line().is_some() && !caps.line {
            return Err(EditorError::unsupported("line"));
        }
        if target.col().is_some() && !caps.column {
            return Err(EditorError::unsupported("column"));
        }
        match target.operation() {
            EditorOperation::OpenFile => self.open_file(target),
            EditorOperation::OpenDirectory => self.open_directory(target),
        }
    }

    /// Compatibility adapter for existing file-open call sites. New handoff
    /// surfaces must use [`Self::open_target`].
    fn open(&self, req: &OpenRequest<'_>) -> Result<EditorLaunch, EditorError> {
        self.open_file(&EditorTarget::legacy(req))
    }
}

// ---------------------------------------------------------------------------
// Custom-program compatibility
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JumpSyntax {
    Plus,
    Colon,
    GotoFlag,
    LineFlag,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgramProfile {
    pub jump: JumpSyntax,
    pub column: bool,
    pub external: bool,
}

pub fn program_profile(program: &str) -> ProgramProfile {
    let base = util::basename(program);
    let base = base.strip_suffix(".exe").unwrap_or(base);
    if let Some(profile) = [
        vscode::program_profile(base),
        cursor::program_profile(base),
        zed::program_profile(base),
        jetbrains::program_profile(base),
        nvim_remote::program_profile(base),
        emacs::program_profile(base),
    ]
    .into_iter()
    .flatten()
    .next()
    {
        return profile;
    }
    let p = |jump, column, external| ProgramProfile {
        jump,
        column,
        external,
    };
    match base {
        "vi" | "nvi" | "vis" | "neovide" => p(JumpSyntax::Plus, false, false),
        "nano" | "micro" | "jed" | "mg" => p(JumpSyntax::Plus, false, false),
        "hx" | "helix" | "kak" => p(JumpSyntax::Colon, true, false),
        "subl" | "sublime_text" => p(JumpSyntax::Colon, true, true),
        "kate" | "gedit" => p(JumpSyntax::LineFlag, false, true),
        "gvim" | "mvim" => p(JumpSyntax::Plus, false, true),
        _ => p(JumpSyntax::None, false, false),
    }
}

pub fn is_gui_editor(cmd: &str) -> bool {
    let prog = cmd.split_whitespace().next().unwrap_or(cmd);
    program_profile(prog).external
}

pub fn launch_line(program: &str, req: &OpenRequest<'_>) -> EditorLaunch {
    let target = EditorTarget::legacy(req);
    custom_program_launch("program", program, &target, EditorOpenIn::Auto)
}

fn custom_program_launch(
    id: &'static str,
    program: &str,
    target: &EditorTarget,
    open_in: EditorOpenIn,
) -> EditorLaunch {
    let prog_word = program.split_whitespace().next().unwrap_or(program);
    let prof = program_profile(prog_word);
    let target_path = target.path();
    let target_path = if target_path.is_relative() && target_path.to_string_lossy().starts_with('-')
    {
        Path::new(".").join(&target_path)
    } else {
        target_path
    };
    let quoted = shell_path(&target_path, "");
    let located = |sep: &str| match (target.line, target.col) {
        (Some(line), Some(col)) if prof.column => {
            shell_path(&target_path, &format!("{sep}{line}{sep}{col}"))
        }
        (Some(line), _) => shell_path(&target_path, &format!("{sep}{line}")),
        _ => quoted.clone(),
    };
    let command = match (prof.jump, target.line) {
        (JumpSyntax::Plus, Some(line)) => format!("{program} +{line} {quoted}"),
        (JumpSyntax::Colon, Some(_)) => format!("{program} {}", located(":")),
        (JumpSyntax::GotoFlag, Some(_)) => format!("{program} -g {}", located(":")),
        (JumpSyntax::LineFlag, Some(line)) => format!("{program} --line {line} {quoted}"),
        _ => format!("{program} {quoted}"),
    };
    let inferred = if prof.external {
        Placement::External
    } else {
        Placement::Pane
    };
    EditorLaunch::shell(id, command, target, forced_placement(open_in, inferred))
}

/// Quote a path for the legacy shell editor ladder without losing Unix path
/// bytes. `printf` octal escapes are POSIX and the format contains no input
/// supplied by the user. The command substitution is double-quoted so the
/// shell neither word-splits nor glob-expands the decoded bytes, and trailing
/// newlines are appended inside quotes because command substitution strips
/// trailing newlines from its output.
fn shell_path(path: &Path, suffix: &str) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let mut bytes = path.as_os_str().as_bytes().to_vec();
        bytes.extend_from_slice(suffix.as_bytes());
        if let Ok(text) = std::str::from_utf8(&bytes) {
            return util::sh_quote(text);
        }
        let trailing_newlines = bytes
            .iter()
            .rev()
            .take_while(|byte| **byte == b'\n')
            .count();
        let head = &bytes[..bytes.len() - trailing_newlines];
        let format = head
            .iter()
            .map(|byte| format!("\\{byte:03o}"))
            .collect::<String>();
        let newlines = "\n".repeat(trailing_newlines);
        if head.is_empty() {
            return format!("\"{newlines}\"");
        }
        format!("\"$(p=$(printf '{format}X'); printf '%s' \"${{p%X}}\")\"\"{newlines}\"")
    }
    #[cfg(not(unix))]
    {
        let mut text = path.to_string_lossy().into_owned();
        text.push_str(suffix);
        util::sh_quote(&text)
    }
}

fn forced_placement(open_in: EditorOpenIn, inferred: Placement) -> Placement {
    match open_in {
        EditorOpenIn::Auto => inferred,
        EditorOpenIn::Pane => Placement::Pane,
        EditorOpenIn::External => Placement::External,
    }
}

pub struct TemplateEditor {
    template: String,
    open_in: EditorOpenIn,
}

impl Probe for TemplateEditor {
    fn probe(&self) -> ProbeReport {
        ProbeReport::new("editor", "template", Availability::Ready)
            .with_caps(&self.caps())
            .note(format!("[editor] command = {:?}", self.template))
    }
}

impl Editor for TemplateEditor {
    fn id(&self) -> &'static str {
        "template"
    }
    fn caps(&self) -> EditorCaps {
        EditorCaps {
            open_file: true,
            open_directory: true,
            line: self.template.contains("{line}"),
            column: self.template.contains("{col}"),
            external: self.placement() == Placement::External,
        }
    }
    fn open_file(&self, target: &EditorTarget) -> Result<EditorLaunch, EditorError> {
        Ok(self.plan(target))
    }
    fn open_directory(&self, target: &EditorTarget) -> Result<EditorLaunch, EditorError> {
        Ok(self.plan(target))
    }
}

impl TemplateEditor {
    fn plan(&self, target: &EditorTarget) -> EditorLaunch {
        let target_path = target.path();
        let path = shell_path(&target_path, "");
        let line = target.line.map(|line| line.to_string()).unwrap_or_default();
        let col = target.col.map(|col| col.to_string()).unwrap_or_default();
        let command = render_template(
            &self.template,
            &[("{path}", &path), ("{line}", &line), ("{col}", &col)],
        );
        EditorLaunch::shell("template", command, target, self.placement())
    }

    fn placement(&self) -> Placement {
        forced_placement(
            self.open_in,
            if is_gui_editor(&self.template) {
                Placement::External
            } else {
                Placement::Pane
            },
        )
    }
}

/// Substitute every placeholder in one left-to-right pass, so a substituted
/// value (a path holding a literal `{line}`) is never re-expanded.
fn render_template(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    'scan: while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let tail = &rest[open..];
        for (placeholder, value) in values {
            if let Some(after) = tail.strip_prefix(placeholder) {
                out.push_str(value);
                rest = after;
                continue 'scan;
            }
        }
        out.push('{');
        rest = &tail[1..];
    }
    out.push_str(rest);
    out
}

pub struct ProgramEditor {
    id: &'static str,
    program: String,
    open_in: EditorOpenIn,
}

pub(super) fn executable_availability(program: &str) -> Availability {
    if program.contains('/') {
        if Path::new(program).exists() {
            Availability::Ready
        } else {
            Availability::Unavailable(format!("{program} not found"))
        }
    } else if util::which_path(program).is_some() {
        Availability::Ready
    } else {
        Availability::Unavailable(format!("`{program}` not found on PATH"))
    }
}

impl Probe for ProgramEditor {
    fn probe(&self) -> ProbeReport {
        let program = self.program.split_whitespace().next().unwrap_or("");
        ProbeReport::new("editor", self.id, executable_availability(program))
            .with_caps(&self.caps())
            .note(format!("program: {}", self.program))
    }
}

impl Editor for ProgramEditor {
    fn id(&self) -> &'static str {
        self.id
    }
    fn caps(&self) -> EditorCaps {
        let profile = program_profile(self.program.split_whitespace().next().unwrap_or(""));
        EditorCaps {
            open_file: true,
            open_directory: true,
            line: profile.jump != JumpSyntax::None,
            column: profile.column,
            external: forced_placement(
                self.open_in,
                if profile.external {
                    Placement::External
                } else {
                    Placement::Pane
                },
            ) == Placement::External,
        }
    }
    fn open_file(&self, target: &EditorTarget) -> Result<EditorLaunch, EditorError> {
        Ok(custom_program_launch(
            self.id,
            &self.program,
            target,
            self.open_in,
        ))
    }
    fn open_directory(&self, target: &EditorTarget) -> Result<EditorLaunch, EditorError> {
        Ok(custom_program_launch(
            self.id,
            &self.program,
            target,
            self.open_in,
        ))
    }
}

pub fn editor_for(cfg: &Config) -> Box<dyn Editor> {
    editor_with_env(cfg, |key| std::env::var(key).ok())
}

pub fn editor_for_workspace(cfg: &Config, workspace_slug: &str) -> Box<dyn Editor> {
    editor_with_env_for_workspace(cfg, workspace_slug, |key| std::env::var(key).ok())
}

pub fn editor_with_env(cfg: &Config, env: impl Fn(&str) -> Option<String>) -> Box<dyn Editor> {
    resolve_editor(cfg, None, env)
}

pub fn editor_with_env_for_workspace(
    cfg: &Config,
    workspace_slug: &str,
    env: impl Fn(&str) -> Option<String>,
) -> Box<dyn Editor> {
    resolve_editor(cfg, Some(workspace_slug), env)
}

fn resolve_editor(
    cfg: &Config,
    workspace_slug: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Box<dyn Editor> {
    let open_in = cfg.editor.open_in;
    let template = cfg.editor.command.trim();
    if !template.is_empty() {
        return Box::new(TemplateEditor {
            template: template.to_string(),
            open_in,
        });
    }

    let provider = workspace_slug
        .and_then(|slug| cfg.workspace_overlay_for_key(slug).overlay())
        .and_then(|workspace| workspace.editor)
        .unwrap_or(cfg.editor.provider);
    if let Some(editor) = providers::provider(provider, open_in) {
        return editor;
    }

    if let Some(tool) = cfg.tool_command("editor") {
        let tool = tool.trim();
        let tool = tool.strip_suffix(" .").unwrap_or(tool);
        if !tool.is_empty() && !tool.starts_with("${") {
            return Box::new(ProgramEditor {
                id: "tool",
                program: tool.to_string(),
                open_in,
            });
        }
    }
    for (id, key) in [("visual", "VISUAL"), ("env", "EDITOR")] {
        if let Some(program) = env(key)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
        {
            return Box::new(ProgramEditor {
                id,
                program,
                open_in,
            });
        }
    }
    Box::new(ProgramEditor {
        id: "vi",
        program: "vi".into(),
        open_in,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(line: Option<usize>) -> OpenRequest<'static> {
        OpenRequest {
            path: "src/a'b.rs",
            line,
            col: None,
        }
    }

    #[test]
    fn target_normalizes_inside_worktree_without_io() {
        let target =
            EditorTarget::file("/work/tree", "src/./nested/../main.rs", Some(7), Some(3)).unwrap();
        assert_eq!(target.worktree(), Path::new("/work/tree"));
        assert_eq!(target.relative_file(), Some(Path::new("src/main.rs")));
        assert_eq!(target.path(), Path::new("/work/tree/src/main.rs"));
        assert_eq!(target.line(), Some(7));
        assert_eq!(target.col(), Some(3));
        assert_eq!(target.operation(), EditorOperation::OpenFile);

        let project = EditorTarget::project("/work/tree").unwrap();
        assert_eq!(project.path(), Path::new("/work/tree"));
        assert_eq!(project.operation(), EditorOperation::OpenDirectory);
    }

    #[test]
    fn target_rejects_escape_and_invalid_shapes() {
        for bad in ["../secret", "src/../../secret", "/etc/passwd", ""] {
            assert!(EditorTarget::file("/work/tree", bad, None, None).is_err());
        }
        assert!(EditorTarget::project("").is_err());
        assert!(EditorTarget::project("relative/root").is_err());
        assert!(EditorTarget::new("/work/tree", Option::<&Path>::None, Some(1), None).is_err());
        assert!(EditorTarget::file("/work/tree", "x", Some(0), None).is_err());
        assert!(EditorTarget::file("/work/tree", "x", None, Some(1)).is_err());
    }

    #[test]
    fn launch_lines_keep_custom_program_compatibility() {
        assert_eq!(
            launch_line("vim", &req(Some(42))).command,
            r"vim +42 'src/a'\''b.rs'"
        );
        assert_eq!(
            launch_line("code --wait", &req(Some(7))).command,
            r"code --wait -g 'src/a'\''b.rs:7'"
        );
        assert_eq!(
            launch_line("hx", &req(Some(3))).command,
            r"hx 'src/a'\''b.rs:3'"
        );
        assert_eq!(
            launch_line("kate", &req(Some(9))).command,
            r"kate --line 9 'src/a'\''b.rs'"
        );
        assert_eq!(
            launch_line("mystery", &req(Some(9))).command,
            r"mystery 'src/a'\''b.rs'"
        );
        assert_eq!(
            launch_line("code", &req(None)).placement,
            Placement::External
        );
    }

    #[cfg(unix)]
    #[test]
    fn custom_editor_launch_preserves_non_utf8_target_bytes() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let target = EditorTarget::file(
            "/work/tree",
            PathBuf::from(std::ffi::OsString::from_vec(b"caf\xe9.txt".to_vec())),
            Some(7),
            None,
        )
        .unwrap();
        let launch = custom_program_launch("code", "code", &target, EditorOpenIn::Auto);
        assert!(launch.command.contains("\\351"), "{}", launch.command);
        // The `:7` line suffix is octal-encoded with the path bytes.
        assert!(launch.command.contains("\\072\\067"), "{}", launch.command);
        assert!(!launch.command.contains('�'), "{}", launch.command);
        assert_eq!(
            target.path().as_os_str().as_bytes(),
            b"/work/tree/caf\xe9.txt"
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_path_with_spaces_globs_and_trailing_newlines_stays_one_shell_word() {
        use std::os::unix::ffi::OsStrExt;
        let cases: &[(&[u8], &str)] = &[
            (b"/work/caf\xe9 two  *.txt", ":7"),
            (b"/work/caf\xe9 two  *.txt", ""),
            (b"/work/caf\xe9\n", ""),
            (b"/work/caf\xe9\n\n", ""),
            (b"/work/caf\xe9 two\n", ":7"),
        ];
        for &(raw, suffix) in cases {
            let path = Path::new(std::ffi::OsStr::from_bytes(raw));
            let word = shell_path(path, suffix);
            // NUL-terminate every argument the shell sees: one argument, byte-exact.
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("printf '%s\\0' {word}"))
                .current_dir(std::env::temp_dir())
                .output()
                .expect("run sh");
            assert!(out.status.success(), "{word}");
            let mut expected = raw.to_vec();
            expected.extend_from_slice(suffix.as_bytes());
            expected.push(0);
            assert_eq!(out.stdout, expected, "{word}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_wildcard_path_is_not_glob_expanded() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let dir = tempfile::tempdir().expect("temporary glob fixture");
        let matching = dir
            .path()
            .join(std::ffi::OsString::from_vec(b"caf\xe9 match.txt".to_vec()));
        std::fs::write(&matching, b"x").expect("create matching file");
        let raw: &[u8] = b"caf\xe9 *.txt";
        let path = Path::new(std::ffi::OsStr::from_bytes(raw));
        let word = shell_path(path, "");
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("printf '%s\\0' {word}"))
            .current_dir(dir.path())
            .output()
            .expect("run sh");
        assert!(out.status.success(), "{word}");
        let mut expected = raw.to_vec();
        expected.push(0);
        assert_eq!(out.stdout, expected, "{word}");
    }

    #[test]
    fn legacy_dash_leading_path_is_not_read_as_an_option() {
        let dashed = |path| OpenRequest {
            path,
            line: Some(3),
            col: None,
        };
        assert_eq!(
            launch_line("vim", &dashed("-c:!touch x")).command,
            "vim +3 './-c:!touch x'"
        );
        assert_eq!(
            launch_line("code", &dashed("--cmd=evil")).command,
            "code -g ./--cmd=evil:3"
        );
        assert_eq!(launch_line("nano", &dashed("-x")).command, "nano +3 ./-x");
        // Ordinary relative and absolute paths are untouched.
        assert_eq!(
            launch_line("vim", &dashed("src/-x.rs")).command,
            "vim +3 src/-x.rs"
        );
        assert_eq!(
            launch_line("vim", &dashed("/tmp/-x")).command,
            "vim +3 /tmp/-x"
        );
    }

    #[test]
    fn legacy_launch_keeps_option_like_filename_as_path_operand() {
        let request = OpenRequest {
            path: "-dangerous name",
            line: None,
            col: None,
        };
        let normalized = Path::new(".").join(request.path);
        assert_eq!(
            launch_line("vim", &request).command,
            format!("vim {}", util::sh_quote(&normalized.to_string_lossy()))
        );
    }

    #[test]
    fn precedence_is_template_workspace_global_then_auto_ladder() {
        let mut cfg = Config::default();
        cfg.editor.provider = EditorProvider::Vscode;
        cfg.workspace.insert(
            "repo".into(),
            crate::config::WorkspaceConfig {
                editor: Some(EditorProvider::Cursor),
                ..Default::default()
            },
        );
        assert_eq!(
            editor_with_env_for_workspace(&cfg, "repo", |_| None).id(),
            "cursor"
        );
        assert_eq!(
            editor_with_env_for_workspace(&cfg, "other", |_| None).id(),
            "vscode"
        );

        cfg.editor.command = "myed {path}".into();
        assert_eq!(
            editor_with_env_for_workspace(&cfg, "repo", |_| None).id(),
            "template"
        );

        cfg.editor.command.clear();
        cfg.workspace.get_mut("repo").unwrap().editor = Some(EditorProvider::Auto);
        assert_eq!(
            editor_with_env_for_workspace(&cfg, "repo", |key| (key == "EDITOR")
                .then(|| "nano".into()))
            .id(),
            "env"
        );
    }

    #[test]
    fn custom_ladder_and_placement_remain_compatible() {
        let mut cfg = Config::default();
        let editor = editor_with_env(&cfg, |key| (key == "EDITOR").then(|| "nano".into()));
        assert_eq!(editor.id(), "env");
        assert_eq!(
            editor.open(&req(Some(2))).unwrap().command,
            r"nano +2 'src/a'\''b.rs'"
        );

        let editor = editor_with_env(&cfg, |key| match key {
            "VISUAL" => Some("code".into()),
            "EDITOR" => Some("nano".into()),
            _ => None,
        });
        assert_eq!(editor.id(), "visual");
        assert!(editor.caps().external && editor.caps().column);

        cfg.tools.push(crate::config::NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            name: "editor".into(),
            command: "hx .".into(),
            hints: Vec::new(),
            provider: None,
            harness: None,
            resume: false,
            route_via_proxy: false,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            drawer_scope: None,
            drawer_cwd: None,
        });
        assert_eq!(editor_with_env(&cfg, |_| Some("nano".into())).id(), "tool");

        cfg.editor.open_in = EditorOpenIn::Pane;
        let editor = editor_with_env(&cfg, |_| Some("code".into()));
        assert_eq!(editor.open(&req(None)).unwrap().placement, Placement::Pane);
        assert!(!editor.caps().external);
    }

    #[test]
    fn template_project_open_uses_root_and_empty_location() {
        let mut cfg = Config::default();
        cfg.editor.command = "myed --file {path} --at {line}:{col}".into();
        cfg.editor.open_in = EditorOpenIn::External;
        let launch = editor_with_env(&cfg, |_| None)
            .open_target(&EditorTarget::project("/work/tree").unwrap())
            .unwrap();
        assert_eq!(launch.command, "myed --file /work/tree --at :");
        assert_eq!(launch.cwd, Path::new("/work/tree"));
        assert_eq!(launch.operation, EditorOperation::OpenDirectory);
    }

    #[test]
    fn template_does_not_reexpand_placeholders_inside_the_path() {
        let mut cfg = Config::default();
        cfg.editor.command = "myed {path} +{line}:{col} {unknown} {".into();
        let worktree = std::env::temp_dir().join("thegn-editor-template-test");
        let target =
            EditorTarget::file(worktree.clone(), "gen/{line}-{col}.rs", Some(7), Some(3)).unwrap();
        let launch = editor_with_env(&cfg, |_| None)
            .open_target(&target)
            .unwrap();
        assert_eq!(
            launch.command,
            format!(
                "myed {} +7:3 {{unknown}} {{",
                util::sh_quote(&target.path().to_string_lossy())
            )
        );
    }

    #[test]
    fn errors_classify() {
        assert_eq!(
            EditorError::NotConfigured("x").class(),
            ErrorClass::NotConfigured
        );
        assert_eq!(
            EditorError::unsupported("y").class(),
            ErrorClass::Unsupported
        );
        assert_eq!(
            EditorError::InvalidTarget("z".into()).class(),
            ErrorClass::Other
        );
    }
}
