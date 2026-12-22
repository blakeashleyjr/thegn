//! **What a pane is actually running in**, derived from the argv about to be
//! executed rather than from what the user asked for.
//!
//! The bug this exists to make impossible: a terminal created with an explicit
//! `podman-rootless` pick, on a Mac with no podman machine running, resolved
//! through the backend chain to [`Backend::None`], spawned a bare `sh -lc 'cd
//! … && exec $SHELL'` — and was still labelled `podman-rootless`, because the
//! label was copied from the REQUEST. A containment label that can disagree
//! with reality is worse than no label: it tells someone their agent is
//! sandboxed while it runs on the host with no kernel boundary.
//!
//! So containment is reported from one source only — the argv. [`observed`]
//! reads the runtime out of the command words of a launch argv, and
//! [`reconcile`] compares it against the request to produce the label, the
//! degraded flag, and the warning a caller must surface. Neither function can
//! return a container label for an argv that does not run a container:
//! `sandbox_truth_tests::every_backend_round_trips` walks every [`Backend`],
//! renders its real [`crate::sandbox::enter_argv`], and asserts the observed
//! backend matches — so a new backend, or a change to how one is spelled, fails
//! the build instead of quietly re-opening the lie.
//!
//! **Limit, stated rather than papered over:** the Windows Job Object contains
//! a process through the spawn syscall, not through the argv, so no argv
//! inspection can see it. [`reconcile`] takes it at its word and says so here.

use crate::sandbox::Backend;
use std::fmt::Write as _;

/// Words that keep the *next* word in command position (`sudo -n podman …`,
/// `exec zsh`), rather than being the command themselves.
const PASSTHROUGH: &[&str] = &[
    "sudo", "doas", "env", "exec", "nice", "nohup", "command", "time", "stdbuf",
];

fn basename(s: &str) -> &str {
    let s = s.trim_matches(|c| c == '\'' || c == '"' || c == '(');
    s.rsplit(['/', '\\']).next().unwrap_or(s)
}

/// Is `tok` a Windows-style command token: a `\` in the path, or an `.exe`
/// suffix (case-insensitive)? POSIX tokens never match, so Linux labels are
/// unchanged.
fn is_windows_style(tok: &str) -> bool {
    let t = tok.trim_matches(|c| c == '\'' || c == '"' || c == '(');
    t.contains('\\') || t.to_ascii_lowercase().ends_with(".exe")
}

/// The command word for `tok`: its basename, and for a Windows-style token the
/// lowercased name with `.exe` stripped (`C:\...\DOCKER.EXE` -> `docker`).
///
/// `wsl`/`wslc` keep an `.exe` spelling so only the Windows binary maps to
/// [`Backend::Wsl`] (a bare POSIX `wsl` is unchanged). `container` also keeps
/// `.exe`, so it can never match Apple's `container` word.
// [kb] `wslc` `container.exe` alias is unsourced; defensive: never map
// `container.exe` to Apple on Windows.
fn command_word(tok: &str) -> String {
    let w = basename(tok);
    if !is_windows_style(tok) {
        return w.to_string();
    }
    let lower = w.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    match stem {
        "wsl" | "wslc" | "container" => format!("{stem}.exe"),
        _ => stem.to_string(),
    }
}

/// Is `w` a token that decorates a command rather than naming one — a flag
/// (`-it`) or a leading env assignment (`FOO=bar`)?
fn is_decoration(w: &str) -> bool {
    w.starts_with('-') || (w.contains('=') && !w.starts_with('/'))
}

fn passthrough_flag_takes_value(wrapper: &str, flag: &str) -> bool {
    matches!(
        (wrapper, flag),
        (
            "sudo",
            "-u" | "--user" | "-g" | "--group" | "-C" | "--close-from"
        ) | ("nice", "-n" | "--adjustment")
            | ("env", "-u" | "--unset" | "-C" | "--chdir")
    )
}

/// The command words of a shell script body: the first real word of each
/// command in the pipeline/list, skipping pass-throughs.
///
/// Only command position is considered, which is what keeps a worktree path
/// from being mistaken for a runtime: `cd /Users/me/code/docker && exec zsh`
/// yields `cd`, `exec`, `zsh` — the path is an argument to `cd`, never a
/// command, so it can never be read as "this pane is in Docker".
fn script_command_words(script: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in split_commands(script) {
        let words = shell_words(part);
        let mut passthrough: Option<String> = None;
        let mut skip_value = false;
        let mut index = 0;
        while index < words.len() {
            let tok = &words[index];
            if skip_value {
                skip_value = false;
                index += 1;
                continue;
            }
            if is_decoration(tok) {
                if let Some(wrapper) = passthrough.as_deref()
                    && passthrough_flag_takes_value(wrapper, tok)
                {
                    skip_value = true;
                }
                index += 1;
                continue;
            }
            let w = command_word(tok);
            if w.is_empty() {
                index += 1;
                continue;
            }
            let is_passthrough = PASSTHROUGH.contains(&w.as_str());
            if is_passthrough {
                passthrough = Some(w.clone());
            }
            out.push(w);
            if !is_passthrough {
                if is_shell_command(tok)
                    && let Some(body) = shell_command_body(&words[index + 1..])
                {
                    out.extend(script_command_words(body));
                }
                // The command for this part is named; the rest are its arguments.
                break;
            }
            index += 1;
        }
    }
    out
}

/// Split one shell command into words, removing quoting and honoring escaped
/// characters. Operators inside a quoted word remain data for a nested shell.
fn shell_words(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut started = false;
    for ch in command.chars() {
        if escaped {
            word.push(ch);
            escaped = false;
            started = true;
            continue;
        }
        match (quote, ch) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (Some('\''), _) => word.push(ch),
            (_, '\\') => escaped = true,
            (Some(_), _) => word.push(ch),
            (None, '\'' | '"') => {
                quote = Some(ch);
                started = true;
            }
            (None, c) if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            (None, _) => {
                word.push(ch);
                started = true;
            }
        }
    }
    if started {
        words.push(word);
    }
    words
}

fn is_shell_command(command: &str) -> bool {
    matches!(
        command_word(command).as_str(),
        "sh" | "bash" | "dash" | "ksh" | "zsh"
    )
}

fn shell_command_body(args: &[String]) -> Option<&str> {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        // End-of-options (`--`) or a script operand: no command string follows.
        if arg == "--" || arg == "-" || (!arg.starts_with('-') && !arg.starts_with('+')) {
            return None;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, inline_value) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (long, None),
            };
            match name {
                "command" => {
                    return match inline_value {
                        Some(value) => Some(value),
                        None => args.get(index + 1).map(String::as_str),
                    };
                }
                // These long options consume the next word when not `=value`.
                "rcfile" | "init-file" => {
                    if inline_value.is_none() {
                        index += 1;
                    }
                }
                _ => {}
            }
            index += 1;
            continue;
        }
        if let Some(cluster) = arg.strip_prefix('-') {
            for (offset, ch) in cluster.char_indices() {
                match ch {
                    // `-c` may sit in a short-option cluster (`-lc`).
                    'c' => return args.get(index + 1).map(String::as_str),
                    // `-o`/`-O` take an option name, attached or as the next word.
                    'o' | 'O' => {
                        if offset + ch.len_utf8() == cluster.len() {
                            index += 1;
                        }
                        break;
                    }
                    _ => {}
                }
            }
        }
        index += 1;
    }
    None
}

/// Split a script body into its list/pipeline commands at `;`, newline, `&&`,
/// `||` and `|` — but only outside shell quotes. A quoted worktree path such
/// as `cd '/srv/a;docker' && exec zsh` stays one command, so its tail can never
/// be read as a runtime in command position.
fn split_commands(script: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut comment = false;
    let mut chars = script.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if comment {
            if ch == '\n' {
                parts.push(&script[start..index]);
                start = index + 1;
                comment = false;
            }
            continue;
        }
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, ch) {
            (Some('\''), '\'') => quote = None,
            (Some('\''), _) => {}
            (_, '\\') => escaped = true,
            (Some('"'), '"') => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(ch),
            (None, '#')
                if index == 0
                    || script[..index].chars().next_back().is_some_and(|prev| {
                        prev.is_whitespace() || matches!(prev, ';' | '|' | '&')
                    }) =>
            {
                comment = true;
            }
            (None, ';' | '\n' | '|' | '&') => {
                let doubled = chars.peek().map(|(_, next)| *next) == Some(ch);
                if ch == '&' && !doubled {
                    continue;
                }
                parts.push(&script[start..index]);
                if doubled {
                    chars.next();
                    start = index + 2;
                } else {
                    start = index + 1;
                }
            }
            (None, _) => {}
        }
    }
    parts.push(&script[start..]);
    parts
}

/// Every word of `argv` that sits in command position — `argv[0]`, whatever a
/// pass-through hands off to, and the command words of any embedded script.
fn command_words(argv: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut expect_command = true;
    let mut passthrough: Option<String> = None;
    let mut skip_value = false;
    for el in argv {
        if expect_command && skip_value {
            skip_value = false;
            continue;
        }
        // A Windows path with spaces (`C:\Program Files\Docker\docker.exe`) is
        // one command word, not a script body.
        let win_path = expect_command
            && el.contains('\\')
            && el
                .trim_matches(|c| c == '\'' || c == '"')
                .to_ascii_lowercase()
                .ends_with(".exe");
        if el.contains(char::is_whitespace) && !win_path {
            // A script body (`sh -lc <script>`, or the remote command an ssh
            // placement appends): scan inside it.
            out.extend(script_command_words(el));
            expect_command = false;
            continue;
        }
        if el == "--" {
            // End-of-flags separator: what follows is a command again. This is
            // how a transport hands off to the runtime (`kubectl exec … -- podman
            // exec …`, `wsl.exe -- podman …`), so without it a remote container
            // pane reads as an uncontained host shell.
            expect_command = true;
            continue;
        }
        if !expect_command {
            continue;
        }
        if is_decoration(el) {
            if passthrough
                .as_deref()
                .is_some_and(|wrapper| passthrough_flag_takes_value(wrapper, el))
            {
                skip_value = true;
            }
            continue;
        }
        let w = command_word(el);
        expect_command = PASSTHROUGH.contains(&w.as_str());
        passthrough = expect_command.then(|| w.clone());
        out.push(w);
    }
    out
}

/// The containment [`Backend`] this argv actually enters, or [`Backend::None`]
/// when it runs straight on the host.
///
/// Reads only command words (see the private `command_words`), so an argument
/// that merely
/// contains a runtime's name — a path, a git remote, a script's text — cannot
/// promote a host shell into a claimed container.
pub fn observed(argv: &[String]) -> Backend {
    // A resource ceiling is not containment. `sandbox_cpucap` prepends either
    // `systemd-run --scope …` or the soft `nice -n …` prefix to host-toolchain
    // backends, which sits in front of the real runtime word. See `strip_cap`
    // for why removing either exact prefix can never erase a real sandbox.
    let argv = crate::sandbox_cpucap::strip_cap(argv);
    let mut sudo = false;
    for w in command_words(argv) {
        match w.as_str() {
            "sudo" | "doas" => sudo = true,
            // Rootful podman is spelled `sudo -n podman …`; rootless is the
            // bare binary. The distinction is the whole point of the two
            // backends, so it must survive the round trip.
            "podman" => {
                return if sudo {
                    Backend::PodmanRootful
                } else {
                    Backend::Podman
                };
            }
            "docker" => return Backend::Docker,
            "bwrap" => return Backend::Bwrap,
            "systemd-run" => return Backend::Systemd,
            // Apple's runtime CLI is literally `container`.
            "container" => return Backend::Apple,
            // The reserved smol: the real smolvm binary and the legacy word.
            "smolvm" | "smolmachines" => return Backend::Smol,
            "wsl.exe" | "wslc.exe" => return Backend::Wsl,
            _ => {}
        }
    }
    Backend::None
}

/// The verdict on a launch: the label to record and display, whether the
/// request was honoured, and the note a user must be shown when it was not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Truth {
    /// The containment label — always what the argv actually does.
    pub label: String,
    /// The request was NOT honoured (asked for containment, got something else).
    pub degraded: bool,
    /// Human-facing explanation, present exactly when `degraded`.
    pub warning: Option<String>,
}

/// Whether `requested` (a config/DB backend name) asks for real containment.
/// `""`, `auto`, `host` and `none` do not: they are "wherever the chain lands",
/// so landing on the host is not a degradation.
fn requests_containment(requested: &str) -> bool {
    !matches!(requested.trim(), "" | "auto" | "host" | "none")
}

/// Compare what was asked for against what the argv actually enters.
///
/// The returned [`Truth::label`] is derived from `argv` in every case where the
/// argv can show containment — callers must record and display THAT, never the
/// request. See the module docs for the one exception (the Windows Job Object,
/// whose scoping is invisible to argv inspection).
///
/// **Call this for LOCAL placements.** A remote placement (ssh/k8s/provider)
/// runs its container on another machine behind a transport whose argv shape is
/// the remote's business; observation there can produce a false `host` — the
/// safe direction, but a wrong label all the same. Remote launches should keep
/// the resolver's label, which the placement's own bring-up already proved.
pub fn reconcile(requested: &str, argv: &[String]) -> Truth {
    // Lenient: a reserved request (smol, wsl, appcontainer) is still named so
    // the warning can say why it was not honoured.
    let want = crate::config::SandboxBackend::from_str_any(requested.trim())
        .and_then(Backend::from_config);
    // Job Object containment happens in the spawn syscall, so argv inspection
    // cannot see it. AppContainer is reserved and must be reported as host.
    if want == Some(Backend::WinJobObject) {
        return Truth {
            label: want.map(|b| b.label().to_string()).unwrap_or_default(),
            degraded: false,
            warning: None,
        };
    }
    let got = observed(argv);
    let label = got.label().to_string();
    if !requests_containment(requested) || want == Some(got) {
        return Truth {
            label,
            degraded: false,
            warning: None,
        };
    }
    let mut warning = if got == Backend::None {
        format!(
            "sandbox '{}' unavailable — this pane is running on the host (no kernel boundary)",
            requested.trim()
        )
    } else {
        format!(
            "sandbox '{}' unavailable — this pane fell back to '{}'",
            requested.trim(),
            label
        )
    };
    if let Some(reserved) = want.filter(|backend| backend.is_reserved()) {
        write!(
            warning,
            " ({} is reserved and not implemented)",
            reserved.label()
        )
        .expect("writing to String cannot fail");
    }
    Truth {
        label,
        degraded: true,
        warning: Some(warning),
    }
}

#[cfg(test)]
#[path = "sandbox_truth_tests.rs"]
mod sandbox_truth_tests;
