//! What a new shell or tool session runs, and who chooses it.
//!
//! `$SHELL` and `$EDITOR` describe the machine the GUI runs on. They name
//! programs the daemon can run only when it is on that same machine, so they
//! are read for a local socket alone ([`Programs::local`]). Any other daemon
//! ([`Programs::remote`]) is asked for its own through `launch.open` (ids
//! `shell` and `tool:editor`), and otherwise gets names every server has.

use std::ffi::OsString;

use thegn_client::{ClientError, api};
use thegn_proto::control_dto::{LaunchOpenReq, OpenSpec};

use super::calls::{Budget, announce_unknown, once_typed};
use super::{Ctx, open_session};
use crate::net::{Affects, ToolKind};

const FALLBACK_SHELL: &str = "/bin/sh";
const FALLBACK_EDITOR: &str = "vi";

/// The argvs a client-named shell and editor use, and whether the daemon is
/// asked for its own first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Programs {
    shell: Vec<String>,
    editor: Vec<String>,
    daemon_chooses: bool,
}

impl Programs {
    /// For a daemon on this machine: `$SHELL` and `$EDITOR` as `env` answers
    /// them. The editor is a command line, so it is split into words.
    pub fn local(env: impl Fn(&str) -> Option<OsString>) -> Self {
        let var = |name| {
            env(name)
                .filter(|v| !v.is_empty())
                .map(|v| v.to_string_lossy().into_owned())
        };
        let editor = var("EDITOR").and_then(|line| {
            let words = split_words(&line).filter(|w| w.first().is_some_and(|p| !p.is_empty()));
            if words.is_none() {
                log::warn!("$EDITOR is not a usable command line; using {FALLBACK_EDITOR}");
            }
            words
        });
        Self {
            shell: vec![var("SHELL").unwrap_or_else(|| FALLBACK_SHELL.into())],
            editor: editor.unwrap_or_else(|| vec![FALLBACK_EDITOR.into()]),
            daemon_chooses: false,
        }
    }

    /// For a daemon that is, or may be, on another machine: nothing from this
    /// one's environment.
    pub fn remote() -> Self {
        Self {
            shell: vec![FALLBACK_SHELL.into()],
            editor: vec![FALLBACK_EDITOR.into()],
            daemon_chooses: true,
        }
    }

    fn argv(&self, what: Program) -> Vec<String> {
        match what {
            Program::Shell => self.shell.clone(),
            Program::Tool(ToolKind::Editor) => self.editor.clone(),
            Program::Tool(ToolKind::Lazygit) => vec!["lazygit".into()],
            Program::Tool(ToolKind::Yazi) => vec!["yazi".into()],
        }
    }
}

/// A program a session can be opened with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Program {
    Shell,
    Tool(ToolKind),
}

impl Program {
    /// The launch-catalog id of a program whose name depends on the machine.
    fn catalog_id(self) -> Option<&'static str> {
        match self {
            Self::Shell => Some("shell"),
            Self::Tool(ToolKind::Editor) => Some("tool:editor"),
            Self::Tool(ToolKind::Lazygit | ToolKind::Yazi) => None,
        }
    }
}

/// Whether `e` says the catalog entry `id` cannot be had through `launch.open`,
/// so that opening the program by name is right: the token lacks the exec scope
/// (a write token may still open an argv), or the server's config has no such
/// tool. Any other refusal is the answer: a sandbox that cannot start must not
/// be stepped around.
///
/// The words are compared because the codes are shared: a device policy and the
/// Lead confinement also answer `no_scope`, and an unregistered worktree also
/// answers `not_found`. A daemon that words them differently is reported, never
/// stepped around.
fn not_launchable(id: &str, e: &ClientError) -> bool {
    let ClientError::Http {
        status,
        code: Some(code),
        message,
    } = e
    else {
        return false;
    };
    match (*status, code.as_str()) {
        (403, "no_scope") => message == "missing required scope: exec",
        (404, "not_found") => {
            id != "shell" && *message == format!("not found: unknown launch catalog id `{id}`")
        }
        _ => false,
    }
}

/// Open a session running `what` and return its id.
///
/// A daemon that may be elsewhere chooses its own shell and editor when it can
/// (it advertises `launch.v1` and the session has a worktree); until it has
/// greeted, that is not known and the open waits. A lost reply is never followed
/// by a second open.
pub(super) async fn open(
    ctx: &Ctx,
    what: Program,
    worktree: Option<String>,
    rows: u16,
    cols: u16,
) -> Result<String, ClientError> {
    if ctx.programs.daemon_chooses
        && let (Some(id), Some(worktree)) = (what.catalog_id(), &worktree)
        && ctx.daemon_launches().await?
    {
        let body = LaunchOpenReq {
            id: id.into(),
            worktree: worktree.clone(),
            rows,
            cols,
            env: Vec::new(),
        };
        match once_typed(ctx, api::launch_open(&body), Budget::Slow).await {
            Err(e) if not_launchable(id, &e) => {}
            Err(e) => {
                announce_unknown(ctx, &e, Affects::Sessions, "open session");
                return Err(e);
            }
            Ok(reply) => {
                let first = reply.sessions.into_iter().next();
                return first
                    .map(|s| s.id)
                    .ok_or_else(|| ClientError::InvalidResponse("launch.open: no session".into()));
            }
        }
    }
    let spec = OpenSpec {
        argv: ctx.programs.argv(what),
        cwd: worktree.clone(),
        rows,
        cols,
        worktree,
        ..Default::default()
    };
    open_session(ctx, &spec).await.map(|info| info.id)
}

/// Split a command line by the shell's quoting rules, with no expansion:
/// `'..'` is literal, `".."` groups (`\` escapes `"`, `\`, `$` and `` ` ``
/// inside it), and a bare `\` escapes the next character. A `\` before a newline
/// joins the lines, so both are dropped, except inside `'..'`. On Windows `\` is
/// an ordinary character, as it separates paths there. `None` when a quote is
/// not closed or a bare `\` ends the line.
fn split_words(line: &str) -> Option<Vec<String>> {
    let escapes = !cfg!(windows);
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_whitespace() {
            words.extend(word.take());
            continue;
        }
        // Before a word is begun: a continuation alone is not an empty word.
        if escapes && c == '\\' && chars.next_if_eq(&'\n').is_some() {
            continue;
        }
        let word = word.get_or_insert_default();
        match c {
            '\'' => loop {
                match chars.next()? {
                    '\'' => break,
                    c => word.push(c),
                }
            },
            '"' => loop {
                match chars.next()? {
                    '"' => break,
                    '\\' if escapes => match chars.next()? {
                        '\n' => {}
                        c @ ('"' | '\\' | '$' | '`') => word.push(c),
                        c => word.extend(['\\', c]),
                    },
                    c => word.push(c),
                }
            },
            '\\' if escapes => word.push(chars.next()?),
            c => word.push(c),
        }
    }
    words.extend(word);
    Some(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EDITOR: Program = Program::Tool(ToolKind::Editor);

    fn local(shell: &str, editor: &str) -> Programs {
        Programs::local(|name| match name {
            "SHELL" => Some(shell.into()),
            "EDITOR" => Some(editor.into()),
            _ => None,
        })
    }

    #[test]
    fn a_local_editor_with_arguments_becomes_one_argument_per_word() {
        let p = local("/opt/my shells/zsh", "code -w");
        assert_eq!(p.argv(EDITOR), ["code", "-w"]);
        assert_eq!(
            p.shell,
            ["/opt/my shells/zsh"],
            "$SHELL is a path, not split"
        );
    }

    #[test]
    fn quoting_keeps_a_path_with_spaces_whole() {
        for line in ["'/opt/my editor/ed' -w", "\"/opt/my editor/ed\"  -w "] {
            assert_eq!(split_words(line).unwrap(), ["/opt/my editor/ed", "-w"]);
        }
        assert_eq!(split_words("ed '' x").unwrap(), ["ed", "", "x"]);
        #[cfg(not(windows))]
        assert_eq!(
            split_words(r#"/opt/my\ editor/ed "a\"b\c""#).unwrap(),
            ["/opt/my editor/ed", r#"a"b\c"#]
        );
        #[cfg(windows)]
        assert_eq!(
            split_words(r"C:\bin\ed.exe -w").unwrap(),
            [r"C:\bin\ed.exe", "-w"]
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn a_backslash_newline_joins_lines_as_the_shell_does() {
        for (line, words) in [
            ("co\\\nde -w", ["code", "-w"]),
            ("code \\\n -w", ["code", "-w"]),
            ("code -w\\\n", ["code", "-w"]),
            ("\"co\\\nde\" -w", ["code", "-w"]),
            ("ed 'a\\\nb'", ["ed", "a\\\nb"]),
        ] {
            assert_eq!(split_words(line).unwrap(), words, "{line:?}");
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn a_trailing_backslash_is_malformed_and_falls_back() {
        for bad in ["code \\", "code\\", "\"code\\"] {
            assert_eq!(split_words(bad), None, "{bad:?}");
            assert_eq!(local("/bin/zsh", bad).argv(EDITOR), ["vi"], "{bad:?}");
        }
        assert_eq!(split_words(r"code \\").unwrap(), ["code", r"\"]);
    }

    #[test]
    fn an_unusable_or_missing_editor_is_vi_and_a_missing_shell_is_sh() {
        for bad in ["", "   ", "'unclosed", "'' -w"] {
            assert_eq!(local("/bin/zsh", bad).argv(EDITOR), ["vi"], "{bad:?}");
        }
        let unset = Programs::local(|_| None);
        assert_eq!(unset.argv(EDITOR), ["vi"]);
        assert_eq!(unset.shell, ["/bin/sh"]);
    }
}
