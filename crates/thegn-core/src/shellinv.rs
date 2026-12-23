//! Shell-invocation argv building — the one place that knows how to hand a
//! command string to the *local* user shell across platforms.
//!
//! [`util::shell()`](crate::util::shell) resolves *which* shell to use
//! (`$SHELL` on unix; pwsh → powershell → `%COMSPEC%` on Windows); this module
//! resolves *how to invoke it*: POSIX shells take `-c`/`-lc`, PowerShell takes
//! `-NoProfile -Command`, and cmd.exe takes `/C`. Callers building an argv for
//! a **local** pane/pin/spawn must go through here; call sites that target a
//! remote or sandboxed *Linux* environment keep their literal `sh -lc` (the
//! target substrate is known, not the host's).
//!
//! Pure and I/O-free so it compiles and unit-tests identically on every
//! platform (the Windows arms are exercised by Linux CI).

/// How a shell expects an inline command: the flag dialect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellFlavor {
    /// `sh`/`bash`/`zsh`/`fish`/… — `-c` (and `-l` for a login shell).
    Posix,
    /// PowerShell (`pwsh.exe` / `powershell.exe`) — `-NoProfile -Command`.
    Pwsh,
    /// `cmd.exe` — `/C`.
    Cmd,
}

/// Classify a shell program (path or bare name) into its invocation dialect.
/// Matching is on the file stem, case-insensitively, so `C:\...\PWSH.EXE`,
/// `pwsh`, and `/usr/bin/pwsh` all classify the same. The basename split is
/// manual (both `/` and `\`) rather than `std::path` — unix `Path` treats `\`
/// as an ordinary character, and this function must classify Windows paths
/// identically on every platform (the Windows arms are unit-tested on Linux).
pub fn flavor_of(shell: &str) -> ShellFlavor {
    let base = shell.rsplit(['/', '\\']).next().unwrap_or(shell);
    let stem = base
        .to_ascii_lowercase()
        .trim_end_matches(".exe")
        .to_string();
    match stem.as_str() {
        "pwsh" | "powershell" => ShellFlavor::Pwsh,
        "cmd" => ShellFlavor::Cmd,
        _ => ShellFlavor::Posix,
    }
}

/// Argv that runs `cmd` through `shell` non-interactively.
pub fn run_argv(shell: &str, cmd: &str) -> Vec<String> {
    match flavor_of(shell) {
        ShellFlavor::Posix => vec![shell.into(), "-c".into(), cmd.into()],
        ShellFlavor::Pwsh => vec![
            shell.into(),
            "-NoProfile".into(),
            "-Command".into(),
            cmd.into(),
        ],
        ShellFlavor::Cmd => vec![shell.into(), "/C".into(), cmd.into()],
    }
}

/// Split a command into an argv only when doing so cannot invoke shell syntax.
///
/// Gate commands are normally intentionally shell commands, so this is a
/// conservative fast path rather than a shell parser. It accepts ASCII
/// whitespace-separated words, rejects shell operators, quoting, expansion,
/// globbing, and a leading environment-assignment word, and leaves all other
/// word contents untouched. Non-POSIX shells always use `run_argv`.
pub fn direct_argv(command: &str, shell: &str) -> Option<Vec<String>> {
    if flavor_of(shell) != ShellFlavor::Posix {
        return None;
    }
    if command.contains(['\n', '\r']) {
        return None;
    }
    let argv: Vec<String> = command
        .split_ascii_whitespace()
        .map(str::to_owned)
        .collect();
    let first = argv.first()?;
    if first.contains('=') {
        return None;
    }
    if DIRECT_SHELL_WORDS.contains(&first.as_str()) {
        return None;
    }
    if argv.iter().any(|word| {
        word.chars().any(|character| {
            matches!(
                character,
                '|' | '&'
                    | ';'
                    | '<'
                    | '>'
                    | '('
                    | ')'
                    | '$'
                    | '`'
                    | '\\'
                    | '\''
                    | '"'
                    | '*'
                    | '?'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '!'
                    | '~'
                    | '#'
            )
        })
    }) {
        return None;
    }
    Some(argv)
}

/// Builtins and reserved words a direct spawn cannot run as a program. Words
/// such as `echo` or `printf` also exist on `PATH`, so they stay direct here;
/// only the `exec` prefix (see [`SHELL_WORDS`]) refuses them. Builtins with no
/// `PATH` binary (`:`, `pushd`, `jobs`, …) must be listed: spawned directly
/// they fail with "not found" where the shell would have run them.
const DIRECT_SHELL_WORDS: &[&str] = &[
    ":",
    "exit",
    "cd",
    ".",
    "source",
    "export",
    "unset",
    "set",
    "eval",
    "exec",
    "command",
    "builtin",
    "alias",
    "unalias",
    "trap",
    "return",
    "shift",
    "read",
    "wait",
    "ulimit",
    "umask",
    "type",
    "hash",
    "local",
    "readonly",
    "declare",
    "typeset",
    "times",
    "break",
    "continue",
    "if",
    "then",
    "else",
    "elif",
    "fi",
    "case",
    "esac",
    "for",
    "while",
    "until",
    "do",
    "done",
    "function",
    "select",
    "time",
    "coproc",
    "in",
    "[[",
    "]]",
    "bg",
    "fg",
    "fc",
    "getopts",
    "jobs",
    "dirs",
    "pushd",
    "popd",
    "shopt",
    "help",
    "enable",
    "mapfile",
    "readarray",
    "caller",
    "disown",
    "suspend",
    "let",
];

/// Builtins and reserved words that cannot follow `exec` (or that a direct
/// spawn could not find on `PATH`).
const SHELL_WORDS: &[&str] = &[
    ":",
    "exit",
    "cd",
    ".",
    "source",
    "export",
    "unset",
    "set",
    "eval",
    "exec",
    "command",
    "builtin",
    "alias",
    "unalias",
    "trap",
    "return",
    "shift",
    "read",
    "wait",
    "ulimit",
    "umask",
    "type",
    "hash",
    "local",
    "readonly",
    "declare",
    "typeset",
    "times",
    "break",
    "continue",
    "if",
    "then",
    "else",
    "elif",
    "fi",
    "case",
    "esac",
    "for",
    "while",
    "until",
    "do",
    "done",
    "function",
    "select",
    "time",
    "coproc",
    "in",
    "[[",
    "]]",
    "bg",
    "fg",
    "fc",
    "getopts",
    "jobs",
    "kill",
    "dirs",
    "pushd",
    "popd",
    "shopt",
    "help",
    "enable",
    "mapfile",
    "readarray",
    "caller",
    "disown",
    "suspend",
    "echo",
    "printf",
    "pwd",
    "test",
    "true",
    "false",
];

/// Whether prefixing `cmd` with `exec` keeps its meaning. `exec` applies to a
/// single simple command only: in `make && ./app` it replaces the shell with
/// `make` so `./app` never runs, `exec FOO=1 prog` tries to run a program named
/// `FOO=1`, and `exec cd dir` fails outright. Conservative: any list/pipeline
/// operator or grouping character (even quoted), a leading assignment, or a
/// leading builtin/reserved word drops the `exec`, which only costs the extra
/// wrapper process.
fn exec_preserves_meaning(cmd: &str) -> bool {
    if cmd.contains([';', '&', '|', '\n', '\r', '(', ')']) {
        return false;
    }
    let Some(first) = cmd.split_ascii_whitespace().next() else {
        return true;
    };
    // The first whitespace-delimited word is only a command name when it has
    // no shell syntax attached. For example, `cd>/dev/null .` starts with a
    // builtin followed by a redirection, not an external command named
    // `cd>/dev/null`.
    if !first
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/'))
    {
        return false;
    }
    let assignment = first.split_once('=').is_some_and(|(name, _)| {
        name.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    });
    !(assignment || matches!(first, "{" | "}" | "!") || SHELL_WORDS.contains(&first))
}

/// Argv that runs `cmd` through a *login* `shell`, `exec`-replacing the shell
/// with the program where the platform supports it (so signals reach the
/// program, not the wrapper). `exec` is only added when `cmd` is a single
/// simple command; a compound command (`a && b`, `a; b`, `a | b`), a leading
/// `VAR=value` assignment, or a leading builtin runs as plain `-lc <cmd>`. On
/// PowerShell/cmd there is no login mode and no `exec`; the plain [`run_argv`]
/// shape is the closest equivalent.
pub fn exec_argv(shell: &str, cmd: &str) -> Vec<String> {
    match flavor_of(shell) {
        ShellFlavor::Posix if exec_preserves_meaning(cmd) => {
            vec![shell.into(), "-lc".into(), format!("exec {cmd}")]
        }
        ShellFlavor::Posix => vec![shell.into(), "-lc".into(), cmd.into()],
        ShellFlavor::Pwsh | ShellFlavor::Cmd => run_argv(shell, cmd),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_flavors_by_stem_case_insensitively() {
        for (shell, want) in [
            ("/bin/sh", ShellFlavor::Posix),
            ("/usr/bin/zsh", ShellFlavor::Posix),
            ("bash", ShellFlavor::Posix),
            ("fish", ShellFlavor::Posix),
            ("pwsh", ShellFlavor::Pwsh),
            ("pwsh.exe", ShellFlavor::Pwsh),
            (r"C:\Program Files\PowerShell\7\PWSH.EXE", ShellFlavor::Pwsh),
            ("powershell.exe", ShellFlavor::Pwsh),
            (r"C:\Windows\System32\cmd.exe", ShellFlavor::Cmd),
            ("cmd", ShellFlavor::Cmd),
        ] {
            assert_eq!(flavor_of(shell), want, "shell {shell:?}");
        }
    }

    #[test]
    fn run_argv_matches_each_dialect() {
        assert_eq!(run_argv("/bin/sh", "echo hi"), ["/bin/sh", "-c", "echo hi"]);
        assert_eq!(
            run_argv("pwsh.exe", "echo hi"),
            ["pwsh.exe", "-NoProfile", "-Command", "echo hi"]
        );
        assert_eq!(run_argv("cmd.exe", "echo hi"), ["cmd.exe", "/C", "echo hi"]);
    }

    #[test]
    fn exec_argv_login_execs_on_posix_only() {
        assert_eq!(
            exec_argv("/bin/zsh", "yazi"),
            ["/bin/zsh", "-lc", "exec yazi"]
        );
        // No login mode / exec on Windows shells: same shape as run_argv.
        assert_eq!(
            exec_argv("pwsh.exe", "yazi"),
            ["pwsh.exe", "-NoProfile", "-Command", "yazi"]
        );
        assert_eq!(exec_argv("cmd.exe", "yazi"), ["cmd.exe", "/C", "yazi"]);
    }

    #[test]
    fn exec_argv_keeps_exec_for_simple_commands_with_expansions() {
        for cmd in ["nvim \"my file\"", "yazi $HOME", "prog > log"] {
            assert_eq!(
                exec_argv("/bin/sh", cmd),
                ["/bin/sh".to_string(), "-lc".into(), format!("exec {cmd}")],
                "command {cmd:?}"
            );
        }
    }

    #[test]
    fn exec_argv_avoids_exec_for_unclassified_command_words() {
        let cmd = "${EDITOR:-vi} .";
        assert_eq!(exec_argv("/bin/sh", cmd), ["/bin/sh", "-lc", cmd]);
    }

    #[test]
    fn exec_argv_does_not_exec_compound_or_assignment_commands() {
        // `exec make && ./app` replaces the shell with `make`, so `./app`
        // never runs; `exec FOO=1 prog` looks for a program named `FOO=1`;
        // `exec cd dir` fails. These must run as a plain `-lc` script.
        for cmd in [
            "make && ./app",
            "npm run build; npm start",
            "tail -f log | grep err",
            "server &",
            "RUST_LOG=debug cargo run",
            "cd sub && npm start",
            "cd sub",
            "cd>/dev/null .",
            ":",
            "(cd sub; make)",
            "{ make; }",
            "if true; then yazi; fi",
            "make\n./app",
        ] {
            assert_eq!(
                exec_argv("/bin/sh", cmd),
                ["/bin/sh", "-lc", cmd],
                "command {cmd:?}"
            );
        }
    }

    #[test]
    fn exec_argv_runs_every_part_of_a_compound_command() {
        let shell = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("exit 0")
            .output();
        if shell.is_err() {
            return;
        }
        let out = std::process::Command::new("/bin/sh")
            .args(&exec_argv("/bin/sh", "true && echo second")[1..])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).lines().last(),
            Some("second")
        );
        let out = std::process::Command::new("/bin/sh")
            .args(&exec_argv("/bin/sh", "TG_PROBE=ok printenv TG_PROBE")[1..])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).lines().last(),
            Some("ok")
        );
    }

    #[test]
    fn exec_argv_keeps_exec_for_classified_external_commands() {
        assert_eq!(
            exec_argv("/bin/sh", "yazi --cwd ."),
            ["/bin/sh", "-lc", "exec yazi --cwd ."]
        );
    }

    #[test]
    fn direct_argv_accepts_plain_words_and_rejects_shell_syntax() {
        for (command, want) in [
            ("cargo test", Some(vec!["cargo".into(), "test".into()])),
            (
                "  ./gate --format=json\t--quiet  ",
                Some(vec![
                    "./gate".into(),
                    "--format=json".into(),
                    "--quiet".into(),
                ]),
            ),
            ("echo foo=bar", Some(vec!["echo".into(), "foo=bar".into()])),
            ("", None),
            ("   \t", None),
            ("FOO=bar cargo test", None),
            ("exit 1", None),
            ("cd foo", None),
            ("source env.sh", None),
            ("echo 'hello'", None),
            ("echo \"hello\"", None),
            ("echo hi && exit 1", None),
            ("echo *.rs", None),
            ("echo $HOME", None),
            ("echo hi\nexit 1", None),
        ] {
            assert_eq!(direct_argv(command, "/bin/sh"), want, "command {command:?}");
        }
    }

    #[test]
    fn direct_argv_leaves_builtins_without_a_path_binary_to_the_shell() {
        // A direct spawn of `:` or `pushd` fails with ENOENT, while the shell
        // runs them; a `:` gate (a no-op pass) must not fail to start.
        for command in [
            ":",
            ": noop",
            "pushd sub",
            "popd",
            "jobs",
            "shopt -s globstar",
            "let x=1",
        ] {
            assert_eq!(direct_argv(command, "/bin/sh"), None, "command {command:?}");
        }
        // PATH-backed utilities stay direct.
        assert_eq!(direct_argv("true", "/bin/sh"), Some(vec!["true".into()]));
    }

    #[test]
    fn direct_argv_uses_the_shell_for_non_posix_flavors() {
        for shell in ["pwsh.exe", "cmd.exe"] {
            assert_eq!(direct_argv("npm test", shell), None);
            assert_eq!(direct_argv("echo ok", shell), None);
        }
    }
}
