//! Layout import — read `tmuxinator` (YAML) and `sesh` (TOML) project files
//! into a neutral [`ImportedLayout`], so users migrating from tmux bring their
//! layouts without hand-rebuilding them. Read-only: the source files are never
//! modified. Pure parsing + a small discovery walk over the conventional
//! config locations (`<config>/tmuxinator/*.yml`, `<config>/sesh/sesh.toml`);
//! callers surface the results as worktree-template/layout sources.

use anyhow::{Context, Result, bail};
use std::path::{Component, Path};

/// One window of an imported layout: a name plus the optional cwd/command it
/// was declared with. Missing fields default to "a plain shell in the layout
/// root".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedWindow {
    pub name: String,
    pub cwd: Option<String>,
    pub command: Option<String>,
}

/// A neutral layout description parsed from a tmuxinator/sesh project file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedLayout {
    pub name: String,
    /// Project root (may be empty when the source file omits it).
    pub root: String,
    pub windows: Vec<ImportedWindow>,
}

impl ImportedLayout {
    /// Offer this import as a new-worktree template: each window's command
    /// becomes one pane of the `commands` even-split (an empty command is a
    /// plain shell), riding the existing `[[worktree_templates]]` apply path.
    ///
    /// The new worktree stands in for the project `root`, and template
    /// commands are typed into a shell already in the worktree, so a window
    /// cwd becomes a leading `cd` (THE-3389): a cwd at or under `root`, or a
    /// relative one (tmuxinator resolves those against `root`), is entered
    /// relative to the worktree; any other cwd is entered as written.
    pub fn to_worktree_template(&self) -> crate::config::WorktreeTemplate {
        crate::config::WorktreeTemplate {
            name: self.name.clone(),
            commands: self
                .windows
                .iter()
                .map(|w| {
                    let command = w.command.clone().unwrap_or_default();
                    match w.cwd.as_deref().and_then(|cwd| cd_for(&self.root, cwd)) {
                        Some(cd) if command.trim().is_empty() => cd,
                        // Group the full command list so a failed `cd` gates
                        // every startup command, including semicolon lists.
                        Some(cd) => format!("{cd} && {{ {command}; }}"),
                        None => command,
                    }
                })
                .collect(),
            ..Default::default()
        }
    }
}

/// The `cd` that moves a worktree shell to window `cwd` of a project rooted at
/// `root`, or `None` when the window runs in the root itself.
fn cd_for(root: &str, cwd: &str) -> Option<String> {
    if cwd.chars().any(|c| c.is_control()) {
        // Template commands are sent as PTY keystrokes. Never put terminal
        // controls from a path into that input stream.
        return Some("false".to_string());
    }
    let root_path = Path::new(root);
    let cwd_path = Path::new(cwd);
    let absolute = cwd_path.is_absolute() || cwd == "~" || cwd.starts_with("~/");
    if cwd.is_empty() || cwd == "." || cwd_path == root_path {
        return None;
    }
    if !absolute {
        return Some(format!("cd {}", sh_quote(&format!("./{cwd}"))));
    }
    // A `..` that climbs above the root (`/repo/../etc`) leaves the project,
    // so it is not "under the root": rebasing it would `cd` beside the
    // worktree instead of where the window was declared. A `..` balanced by a
    // preceding component (`/repo/sub/../api`) stays inside and is rebased.
    if !root.is_empty()
        && let Ok(relative) = cwd_path.strip_prefix(root_path)
    {
        if relative.as_os_str().is_empty() {
            return None;
        }
        let mut depth = 0usize;
        let mut contained = true;
        for component in relative.components() {
            match component {
                Component::Normal(_) => depth += 1,
                Component::CurDir => {}
                Component::ParentDir => {
                    if depth == 0 {
                        contained = false;
                        break;
                    }
                    depth -= 1;
                }
                Component::RootDir | Component::Prefix(_) => {
                    contained = false;
                    break;
                }
            }
        }
        if contained && let Some(relative) = relative.to_str() {
            return Some(format!("cd {}", sh_quote(&format!("./{relative}"))));
        }
    }
    // Outside the project: preserve an absolute path, or leave a leading `~`
    // unquoted so the interactive shell expands it.
    Some(match cwd.strip_prefix("~/") {
        Some(rest) => format!("cd ~/{}", sh_quote(rest)),
        None if cwd == "~" => "cd ~".to_string(),
        None => format!("cd {}", sh_quote(cwd)),
    })
}

/// POSIX single-quote `s` for a shell command line.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Parse a tmuxinator project file (YAML): `name`, `root`, and a `windows`
/// list whose entries are `- name: command`, `- name:` (plain shell), or
/// `- name: {root: …, panes: [cmd, …]}` (the first pane's command is taken).
/// Malformed input is an error, never a panic.
pub fn parse_tmuxinator(src: &str) -> Result<ImportedLayout> {
    let doc: serde_json::Value =
        serde_saphyr::from_str(src).context("not valid YAML (tmuxinator project)")?;
    let map = doc
        .as_object()
        .context("tmuxinator project is not a YAML mapping")?;
    let str_of = |key: &str| -> Option<String> {
        map.get(key).and_then(|v| v.as_str()).map(|s| s.to_string())
    };
    let name = str_of("name").context("tmuxinator project has no `name`")?;
    let root = str_of("root").unwrap_or_default();

    let mut windows = Vec::new();
    if let Some(list) = map.get("windows").and_then(|v| v.as_array()) {
        for entry in list {
            let Some(win) = entry.as_object().and_then(|m| m.iter().next()) else {
                bail!("tmuxinator window entry is not a `name: …` mapping");
            };
            let (key, val) = win;
            let name = key.clone();
            let (cwd, command) = match val {
                serde_json::Value::Null => (None, None),
                serde_json::Value::String(cmd) => (None, Some(cmd.clone())),
                serde_json::Value::Object(m) => {
                    let cwd = m
                        .get("root")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    let command = m
                        .get("panes")
                        .and_then(|v| v.as_array())
                        .and_then(|panes| panes.first())
                        .and_then(|p| p.as_str())
                        .map(|s| s.to_string());
                    (cwd, command)
                }
                other => bail!("unsupported tmuxinator window value: {other:?}"),
            };
            windows.push(ImportedWindow { name, cwd, command });
        }
    }
    Ok(ImportedLayout {
        name,
        root,
        windows,
    })
}

/// Parse a sesh config (TOML): every `[[session]]` (name/path/startup_command)
/// becomes one single-window layout. Missing optional fields are defaulted;
/// malformed input is an error, never a panic.
pub fn parse_sesh(src: &str) -> Result<Vec<ImportedLayout>> {
    let doc: toml::Value = toml::from_str(src).context("not valid TOML (sesh config)")?;
    let Some(sessions) = doc.get("session").and_then(|v| v.as_array()) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for s in sessions {
        let str_of = |key: &str| s.get(key).and_then(|v| v.as_str()).map(|v| v.to_string());
        let name = str_of("name").context("sesh [[session]] has no `name`")?;
        let path = str_of("path").unwrap_or_default();
        let command = str_of("startup_command");
        out.push(ImportedLayout {
            name: name.clone(),
            root: path.clone(),
            windows: vec![ImportedWindow {
                name,
                cwd: (!path.is_empty()).then_some(path),
                command,
            }],
        });
    }
    Ok(out)
}

/// Parse `src` as whichever format `path`'s extension declares: `.yml`/`.yaml`
/// → one tmuxinator project, `.toml` → sesh sessions. Unknown extensions are
/// an error (not a guess).
pub fn parse_any(path: &Path, src: &str) -> Result<Vec<ImportedLayout>> {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "yml" | "yaml" => Ok(vec![parse_tmuxinator(src)?]),
        "toml" => parse_sesh(src),
        other => bail!(
            "unsupported layout file {} (extension {other:?}; expected .yml/.yaml/.toml)",
            path.display()
        ),
    }
}

/// The largest project file discovery reads. Real tmuxinator/sesh files are a
/// few KiB; anything bigger is skipped rather than slurped.
pub const MAX_LAYOUT_FILE_BYTES: u64 = 1024 * 1024;

/// Read `path` only if it is a regular file (symlinks followed) no larger than
/// [`MAX_LAYOUT_FILE_BYTES`]. A FIFO, socket or device named `*.yml` would
/// otherwise block `read_to_string` forever (opening a FIFO for reading waits
/// for a writer) or read without bound, on the thread that opened the picker.
fn read_layout_file(path: &Path) -> Option<String> {
    use std::io::Read;
    let file = open_layout_file(path)?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_LAYOUT_FILE_BYTES {
        return None;
    }
    let mut src = String::new();
    file.take(MAX_LAYOUT_FILE_BYTES + 1)
        .read_to_string(&mut src)
        .ok()?;
    (src.len() as u64 <= MAX_LAYOUT_FILE_BYTES).then_some(src)
}

/// Open a discovery candidate with the regular-file check applied to its descriptor.
fn open_layout_file(path: &Path) -> Option<std::fs::File> {
    crate::fsperm::open_regular_file_following(path).ok()
}

/// Discover importable layouts under the conventional config locations:
/// `<config_home>/tmuxinator/*.yml|*.yaml` and `<config_home>/sesh/sesh.toml`.
/// Best-effort: unreadable, malformed, oversized or non-regular files are
/// skipped (an import offer must never break or hang the new-worktree flow).
/// Sorted by name for a stable list.
pub fn discover_layouts(config_home: &Path) -> Vec<ImportedLayout> {
    let mut out: Vec<ImportedLayout> = Vec::new();
    let tmuxinator_dir = config_home.join("tmuxinator");
    if let Ok(entries) = std::fs::read_dir(&tmuxinator_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            if ext != "yml" && ext != "yaml" {
                continue;
            }
            if let Some(src) = read_layout_file(&path)
                && let Ok(layout) = parse_tmuxinator(&src)
            {
                out.push(layout);
            }
        }
    }
    let sesh_file = config_home.join("sesh/sesh.toml");
    if let Some(src) = read_layout_file(&sesh_file)
        && let Ok(layouts) = parse_sesh(&src)
    {
        out.extend(layouts);
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const TMUXINATOR: &str = r#"
name: widget
root: ~/code/widget
windows:
  - editor: nvim
  - server:
      root: ~/code/widget/api
      panes:
        - cargo run
        - htop
  - shell:
"#;

    #[test]
    fn tmuxinator_project_parses() {
        let l = parse_tmuxinator(TMUXINATOR).unwrap();
        assert_eq!(l.name, "widget");
        assert_eq!(l.root, "~/code/widget");
        assert_eq!(
            l.windows,
            vec![
                ImportedWindow {
                    name: "editor".into(),
                    cwd: None,
                    command: Some("nvim".into()),
                },
                ImportedWindow {
                    name: "server".into(),
                    cwd: Some("~/code/widget/api".into()),
                    command: Some("cargo run".into()),
                },
                ImportedWindow {
                    name: "shell".into(),
                    cwd: None,
                    command: None,
                },
            ]
        );
    }

    #[test]
    fn tmuxinator_missing_optional_fields_default() {
        // No root, no windows: still a valid (empty) project.
        let l = parse_tmuxinator("name: bare\n").unwrap();
        assert_eq!(l.name, "bare");
        assert_eq!(l.root, "");
        assert!(l.windows.is_empty());
        // But a missing name is an error.
        assert!(parse_tmuxinator("root: /x\n").is_err());
    }

    #[test]
    fn tmuxinator_malformed_shapes_error_without_panicking() {
        // Root is not a mapping.
        assert!(parse_tmuxinator("- just\n- a list\n").is_err());
        // A window entry that is a bare string, not `name: …`.
        assert!(parse_tmuxinator("name: x\nwindows:\n  - editor\n").is_err());
        // A window value that is neither null, a command nor a mapping.
        let err = parse_tmuxinator("name: x\nwindows:\n  - editor: [nvim]\n").unwrap_err();
        assert!(
            err.to_string()
                .contains("unsupported tmuxinator window value"),
            "{err:#}"
        );
        // Not YAML at all.
        assert!(parse_tmuxinator("name: [\n").is_err());
        // Duplicate keys stay an error.
        assert!(parse_tmuxinator("name: a\nname: b\n").is_err());
    }

    #[test]
    fn tmuxinator_anchor_merge_resolves_window_settings() {
        let src = "name: m\nx-base: &base\n  root: /srv\n  panes: [make]\nwindows:\n  - build:\n      <<: *base\n";
        let l = parse_tmuxinator(src).unwrap();
        assert_eq!(
            l.windows,
            vec![ImportedWindow {
                name: "build".into(),
                cwd: Some("/srv".into()),
                command: Some("make".into()),
            }]
        );
    }

    #[test]
    fn sesh_sessions_parse() {
        let src = r#"
[[session]]
name = "dotfiles"
path = "~/dotfiles"
startup_command = "nvim"

[[session]]
name = "scratch"
"#;
        let ls = parse_sesh(src).unwrap();
        assert_eq!(ls.len(), 2);
        assert_eq!(ls[0].name, "dotfiles");
        assert_eq!(ls[0].root, "~/dotfiles");
        assert_eq!(ls[0].windows[0].command.as_deref(), Some("nvim"));
        // Missing optional fields defaulted.
        assert_eq!(ls[1].root, "");
        assert_eq!(ls[1].windows[0].cwd, None);
        assert_eq!(ls[1].windows[0].command, None);
        // No [[session]] at all: empty, not an error.
        assert!(parse_sesh("x = 1\n").unwrap().is_empty());
    }

    #[test]
    fn malformed_input_is_an_error_not_a_panic() {
        assert!(parse_tmuxinator("{unclosed").is_err());
        assert!(parse_tmuxinator("- just\n- a list\n").is_err());
        assert!(parse_tmuxinator("name: x\nwindows:\n  - 42\n").is_err());
        assert!(parse_sesh("[[session]\nname=").is_err());
        assert!(parse_any(Path::new("proj.conf"), "").is_err());
    }

    #[test]
    fn parse_any_dispatches_by_extension() {
        let y = parse_any(Path::new("w.yml"), "name: w\n").unwrap();
        assert_eq!(y[0].name, "w");
        let t = parse_any(Path::new("sesh.toml"), "[[session]]\nname = \"s\"\n").unwrap();
        assert_eq!(t[0].name, "s");
    }

    #[test]
    fn to_worktree_template_maps_window_commands() {
        let l = parse_tmuxinator(TMUXINATOR).unwrap();
        let t = l.to_worktree_template();
        assert_eq!(t.name, "widget");
        // THE-3389: the server window's cwd is carried (relative to the
        // project root, which the new worktree stands in for).
        assert_eq!(t.commands, vec!["nvim", "cd './api' && { cargo run; }", ""]);
        assert!(
            t.layout.is_none(),
            "imports use commands, not named layouts"
        );
    }

    /// THE-3389: every window cwd shape becomes a `cd` the worktree shell
    /// runs before the command (or alone, for a plain shell).
    #[test]
    fn to_worktree_template_carries_window_cwd() {
        let win = |cwd: Option<&str>, command: Option<&str>| ImportedWindow {
            name: "w".into(),
            cwd: cwd.map(Into::into),
            command: command.map(Into::into),
        };
        let layout = ImportedLayout {
            name: "p".into(),
            root: "~/code/widget/".into(),
            windows: vec![
                // The project root itself: the worktree root, no `cd`.
                win(Some("~/code/widget"), Some("make")),
                // Under the root: relative to the worktree.
                win(Some("~/code/widget/api/v2"), Some("cargo run")),
                // Relative: tmuxinator resolves it against the project root.
                win(Some("web"), None),
                // Outside the root: kept as written, `~` left to the shell.
                win(Some("~/notes dir"), Some("nvim")),
                win(Some("/srv/it's"), Some("ls")),
                // A sibling that merely shares the root's prefix.
                win(Some("~/code/widgets"), None),
                win(None, Some("htop")),
            ],
        };
        assert_eq!(
            layout.to_worktree_template().commands,
            vec![
                "make",
                "cd './api/v2' && { cargo run; }",
                "cd './web'",
                "cd ~/'notes dir' && { nvim; }",
                "cd '/srv/it'\\''s' && { ls; }",
                "cd ~/'code/widgets'",
                "htop",
            ]
        );
        // sesh's configured path is the imported project root. A template
        // uses the selected worktree as that root, even when its path differs.
        let sesh = parse_sesh(
            "[[session]]\nname = \"d\"\npath = \"~/dotfiles\"\nstartup_command = \"nvim\"\n",
        )
        .unwrap();
        assert_eq!(sesh[0].root, "~/dotfiles");
        assert_eq!(sesh[0].to_worktree_template().commands, vec!["nvim"]);
    }

    #[test]
    fn to_worktree_template_normalizes_paths_and_gates_startup_commands() {
        let layout = ImportedLayout {
            name: "p".into(),
            root: "/repo".into(),
            windows: vec![
                ImportedWindow {
                    name: "repeated".into(),
                    cwd: Some("/repo//api".into()),
                    command: Some("prepare; start".into()),
                },
                ImportedWindow {
                    name: "root".into(),
                    cwd: Some("/".into()),
                    command: Some("make".into()),
                },
                ImportedWindow {
                    name: "relative".into(),
                    cwd: Some("api dir".into()),
                    command: Some("run".into()),
                },
                ImportedWindow {
                    name: "control".into(),
                    cwd: Some("api\u{1b}[31m".into()),
                    command: Some("start".into()),
                },
            ],
        };
        assert_eq!(
            layout.to_worktree_template().commands,
            vec![
                "cd './api' && { prepare; start; }",
                "cd '/' && { make; }",
                "cd './api dir' && { run; }",
                "false && { start; }",
            ]
        );

        // A project rooted at `/` still rebases an absolute child directory.
        let root = ImportedLayout {
            name: "rooted".into(),
            root: "/".into(),
            windows: vec![ImportedWindow {
                name: "api".into(),
                cwd: Some("/api".into()),
                command: Some("cargo run".into()),
            }],
        };
        assert_eq!(
            root.to_worktree_template().commands,
            vec!["cd './api' && { cargo run; }"]
        );
    }

    /// An absolute cwd that names the root but climbs out of it with `..`
    /// is outside the project: entered as written, never rebased onto the
    /// worktree (which would land in `<worktree>/../etc`).
    #[test]
    fn to_worktree_template_does_not_rebase_a_cwd_that_climbs_out_of_root() {
        let win = |cwd: &str| ImportedWindow {
            name: "w".into(),
            cwd: Some(cwd.into()),
            command: Some("ls".into()),
        };
        let layout = ImportedLayout {
            name: "p".into(),
            root: "/repo".into(),
            windows: vec![
                win("/repo/../etc"),
                win("/repo/api/../../srv"),
                win("/repo/api"),
                win("/repo/sub/../api"),
            ],
        };
        assert_eq!(
            layout.to_worktree_template().commands,
            vec![
                "cd '/repo/../etc' && { ls; }",
                "cd '/repo/api/../../srv' && { ls; }",
                "cd './api' && { ls; }",
                "cd './sub/../api' && { ls; }",
            ]
        );
        let home = ImportedLayout {
            name: "h".into(),
            root: "~/code/widget".into(),
            windows: vec![win("~/code/widget/../other")],
        };
        assert_eq!(
            home.to_worktree_template().commands,
            vec!["cd ~/'code/widget/../other' && { ls; }"]
        );
    }

    #[test]
    fn discover_layouts_walks_conventional_locations() {
        let home = std::env::temp_dir().join(format!("tg-layouts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home); // best-effort: test setup: fresh scratch dir
        std::fs::create_dir_all(home.join("tmuxinator")).unwrap();
        std::fs::create_dir_all(home.join("sesh")).unwrap();
        std::fs::write(home.join("tmuxinator/widget.yml"), TMUXINATOR).unwrap();
        std::fs::write(home.join("tmuxinator/broken.yml"), "{nope").unwrap();
        std::fs::write(home.join("tmuxinator/ignored.txt"), "name: no").unwrap();
        std::fs::write(
            home.join("sesh/sesh.toml"),
            "[[session]]\nname = \"dot\"\npath = \"~/d\"\n",
        )
        .unwrap();
        let found = discover_layouts(&home);
        assert_eq!(
            found.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(),
            vec!["dot", "widget"],
            "sorted; broken + non-yaml files skipped"
        );
        // A missing config home is just an empty offer.
        assert!(discover_layouts(&home.join("missing")).is_empty());
        let _ = std::fs::remove_dir_all(&home); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn discover_layouts_skips_oversized_files() {
        let home = std::env::temp_dir().join(format!("tg-layouts-big-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home); // best-effort: test setup: fresh scratch dir
        std::fs::create_dir_all(home.join("tmuxinator")).unwrap();
        std::fs::create_dir_all(home.join("sesh")).unwrap();
        // Valid YAML/TOML, padded past the cap with a comment.
        let pad = "#".repeat(MAX_LAYOUT_FILE_BYTES as usize);
        std::fs::write(
            home.join("tmuxinator/huge.yml"),
            format!("name: huge\nwindows:\n  - a: ls\n{pad}\n"),
        )
        .unwrap();
        std::fs::write(
            home.join("sesh/sesh.toml"),
            format!("[[session]]\nname = \"bigsesh\"\n{pad}\n"),
        )
        .unwrap();
        std::fs::write(home.join("tmuxinator/small.yml"), "name: small\n").unwrap();
        let found = discover_layouts(&home);
        assert_eq!(
            found.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(),
            vec!["small"],
            "files over MAX_LAYOUT_FILE_BYTES are skipped"
        );
        let _ = std::fs::remove_dir_all(&home); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[cfg(unix)]
    #[test]
    fn layout_file_open_does_not_block_on_a_fifo() {
        use nix::fcntl::{OFlag, open};
        use nix::sys::stat::Mode;

        let home = tempfile::tempdir().unwrap();
        let fifo = home.path().join("pipe.yml");
        nix::unistd::mkfifo(&fifo, Mode::from_bits_truncate(0o600)).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let reader_fifo = fifo.clone();
        std::thread::spawn(move || {
            tx.send(open_layout_file(&reader_fifo)).unwrap();
        });
        let found = rx.recv_timeout(std::time::Duration::from_secs(5));
        if found.is_err() {
            // Unblock a stuck FIFO reader without blocking if it has already exited.
            if let Ok(fd) = open(&fifo, OFlag::O_WRONLY | OFlag::O_NONBLOCK, Mode::empty()) {
                drop(fd);
            }
        }
        let file = found.expect("opening a FIFO discovery candidate blocked");
        assert!(file.is_none(), "FIFO candidates must be refused");
    }
}
