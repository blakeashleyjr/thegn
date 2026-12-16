//! Pure drag-drop model for the Files-panel → pane affordance (AF 776, THE-135).
//!
//! A file row in the right panel's Files list can be dragged with the mouse
//! and released over a center pane, which types the file's repo-relative
//! path at a terminal prompt (shell-quoted, never executed) or inserts a
//! relative Markdown link into a Markdown editor. This
//! module holds the *pure* parts — the press/motion/release gesture
//! ([`FileDrag`]), the pane hit test ([`pane_at`]) and the payload
//! formatting ([`drop_payload`]) — so they are unit-tested; the run loop owns
//! the event plumbing and writes the payload through
//! `run::paste_text_into_pane` (one chunk, bracketed when the app asked,
//! markers neutralized). There is no OS drag source — in-process panes only.
//!
//! Input-injection hardening: a payload is refused outright when the path
//! holds ANY control character (C0, DEL, C1). Single quotes keep a shell from
//! interpreting the path, but a raw `\n`/`\r` at a non-bracketed prompt still
//! reaches the line editor (an Enter), and ESC/C1 bytes reach readline key
//! bindings — so quoting alone is not enough.

use crate::center::PaneId;
use crate::compositor::Rect;

/// A drag begun on a file row in the tree: the file's repo-relative path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DragFile {
    pub path: String,
}

/// What a drag was released over, resolved from the surface under the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropTarget {
    /// A terminal pane — insert the file's (shell-safe) path.
    Terminal,
    /// A Markdown editor document — insert a link relative to this document.
    Markdown { document: String },
    /// Anywhere with no drop affordance (chrome, the tree itself, …) — no-op.
    None,
}

/// The text to insert when `file` is dropped onto `target`, or `None` when the
/// target has no affordance, the path is empty, or the path holds any control
/// character (`char::is_control`: C0, DEL and C1 — see the module docs). The
/// source path is repo-relative; for Markdown, its destination is made
/// relative to the receiving document. Neither path is canonicalized or read.
pub fn drop_payload(target: DropTarget, file: &DragFile) -> Option<String> {
    if file.path.is_empty() || file.path.chars().any(char::is_control) {
        return None;
    }
    match target {
        DropTarget::Terminal => Some(shell_quote(&file.path)),
        DropTarget::Markdown { document } => Some(markdown_link(&file.path, &document)),
        DropTarget::None => None,
    }
}

/// Resolve a pane's UI-tracked document into a drop target at release time.
/// Untracked panes are terminals; incompatible tracked editors are no-ops.
pub fn target_for_pane(editor_file: Option<&str>) -> DropTarget {
    match editor_file {
        Some(document) if markdown_document(document) => DropTarget::Markdown {
            document: document.to_string(),
        },
        Some(_) => DropTarget::None,
        None => DropTarget::Terminal,
    }
}

/// The Files preview is read-only, so it has no insertion affordance.
pub fn preview_target(writable: bool, document: Option<&str>) -> DropTarget {
    if writable && let Some(document) = document.filter(|path| markdown_document(path)) {
        DropTarget::Markdown {
            document: document.to_string(),
        }
    } else {
        DropTarget::None
    }
}

/// Resolve the release route used by the TUI mouse handler. A read-only Files
/// preview suppresses pane hits; other pane hits use the current UI-tracked
/// editor document to choose terminal or Markdown insertion.
pub fn release_surface(
    pane: Option<PaneId>,
    editor_file: Option<&str>,
    read_only_preview: bool,
    preview_document: Option<&str>,
) -> (Option<PaneId>, DropTarget) {
    if read_only_preview {
        (None, preview_target(false, preview_document))
    } else if let Some(pane) = pane {
        (Some(pane), target_for_pane(editor_file))
    } else {
        (None, DropTarget::None)
    }
}

fn markdown_document(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown"))
}

/// A Files-row drag in progress: armed on the press (which still selects the
/// row), it becomes a drag only once the pointer leaves the press cell — a
/// release before that is a plain click and never inserts anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDrag {
    /// The pressed file's repo-relative path.
    pub path: String,
    /// The press cell `(x, y)`.
    pub press: (usize, usize),
    /// Whether the pointer has left the press cell since the press.
    pub moved: bool,
}

impl FileDrag {
    pub fn new(path: String, press: (usize, usize)) -> Self {
        Self {
            path,
            press,
            moved: false,
        }
    }

    /// Track a held-button motion sample. Returns `true` exactly once: on the
    /// sample that first leaves the press cell (the caller shows the drop
    /// prompt then). Returning to the press cell does not un-move the drag.
    pub fn on_motion(&mut self, x: usize, y: usize) -> bool {
        if self.moved || (x, y) == self.press {
            return false;
        }
        self.moved = true;
        true
    }

    /// The pane to drop into on release, given the pane under the pointer:
    /// only a drag that moved has a target (a motionless release is a click).
    pub fn release_target(&self, hit: Option<PaneId>) -> Option<PaneId> {
        hit.filter(|_| self.moved)
    }
}

/// The center pane whose frame contains `(x, y)`, from the run loop's laid-out
/// `(pane, frame rect, content rect)` list. The frame rect (title bar and
/// border included) is the drop zone: releasing on a pane's chrome still
/// means "that pane". Edges are half-open: inclusive at `x`/`y`, exclusive at
/// `x + cols` / `y + rows`. `crate::pane_drag` keeps its `contains` private
/// and only exposes gesture resolvers, so this is the one hit test here.
pub fn pane_at(frames: &[(PaneId, Rect, Rect)], x: usize, y: usize) -> Option<PaneId> {
    frames
        .iter()
        .find(|(_, f, _)| x >= f.x && x < f.x + f.cols && y >= f.y && y < f.y + f.rows)
        .map(|(id, _, _)| *id)
}

/// The path as shown in a status line: control/format characters replaced
/// (`display_cell`) and clipped to [`STATUS_PATH_MAX`] chars with a trailing
/// `…`, so a hostile or very long file name can neither drive the terminal
/// nor push the rest of the status off-screen.
pub fn status_path(path: &str) -> String {
    let safe = thegn_core::pipeline_report::display_cell(path);
    if safe.chars().count() <= STATUS_PATH_MAX {
        return safe;
    }
    let mut out: String = safe.chars().take(STATUS_PATH_MAX - 1).collect();
    out.push('…');
    out
}

/// Longest path (in chars) a drag/drop status line shows before clipping.
pub const STATUS_PATH_MAX: usize = 60;

/// Quote `path` for safe insertion at a shell prompt: bare when it holds only
/// shell-safe characters and does not start with `=`, otherwise single-quoted with embedded quotes escaped.
fn shell_quote(path: &str) -> String {
    let safe = |b: u8| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'/' | b'.' | b'_' | b'-' | b'+' | b'=' | b':' | b'@' | b'%' | b','
            )
    };
    // A leading `=` is zsh's EQUALS expansion (`=ls` becomes `/bin/ls`), so a
    // file named `=foo` would not be typed as the path it is.
    if !path.starts_with('=') && path.bytes().all(safe) {
        path.to_string()
    } else {
        // POSIX single-quote escaping: end quote, escaped quote, reopen quote.
        format!("'{}'", path.replace('\'', r"'\''"))
    }
}

/// A markdown link `[name](path)` where `name` is the final path segment.
fn markdown_link(path: &str, document: &str) -> String {
    let name = path.rsplit('/').find(|s| !s.is_empty()).unwrap_or(path);
    let mut label = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_punctuation() {
            label.push('\\');
        }
        label.push(ch);
    }
    let relative = relative_path(path, document);
    let mut destination = String::with_capacity(relative.len());
    for byte in relative.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~') {
            destination.push(char::from(byte));
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            destination.push('%');
            destination.push(char::from(HEX[usize::from(byte >> 4)]));
            destination.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    format!("[{label}]({destination})")
}

/// Compute the lexical repo-relative destination from the receiving document
/// directory to the dropped file. Files-tree paths use `/` as their separator.
fn relative_path(path: &str, document: &str) -> String {
    let mut base: Vec<&str> = document.split('/').collect();
    if !base.is_empty() {
        base.pop();
    }
    let target: Vec<&str> = path.split('/').collect();
    let common = base
        .iter()
        .zip(&target)
        .take_while(|(left, right)| left == right)
        .count();
    let mut result = vec![".."; base.len() - common];
    result.extend(target.into_iter().skip(common));
    result.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(p: &str) -> DragFile {
        DragFile {
            path: p.to_string(),
        }
    }

    #[test]
    fn terminal_drop_inserts_bare_safe_path() {
        assert_eq!(
            drop_payload(DropTarget::Terminal, &f("src/main.rs")),
            Some("src/main.rs".to_string())
        );
    }

    #[test]
    fn terminal_drop_quotes_paths_with_spaces_and_quotes() {
        assert_eq!(
            drop_payload(DropTarget::Terminal, &f("my docs/a b.txt")),
            Some("'my docs/a b.txt'".to_string())
        );
        assert_eq!(
            drop_payload(DropTarget::Terminal, &f("wei'rd.txt")),
            Some(r"'wei'\''rd.txt'".to_string())
        );
    }

    #[test]
    fn markdown_drop_inserts_link_with_basename() {
        assert_eq!(
            drop_payload(
                DropTarget::Markdown {
                    document: "docs/readme.md".into(),
                },
                &f("docs/guide/setup.md"),
            ),
            Some("[setup\\.md](guide/setup.md)".to_string())
        );
    }

    #[test]
    fn markdown_drop_basename_of_bare_name() {
        assert_eq!(
            drop_payload(
                DropTarget::Markdown {
                    document: "README.md".into(),
                },
                &f("README"),
            ),
            Some("[README](README)".to_string())
        );
    }

    #[test]
    fn markdown_drop_escapes_label_and_encodes_destination() {
        assert_eq!(
            drop_payload(
                DropTarget::Markdown {
                    document: "docs/guide.md".into(),
                },
                &f("docs/a [draft](v1).md"),
            ),
            Some("[a \\[draft\\]\\(v1\\)\\.md](a%20%5Bdraft%5D%28v1%29.md)".to_string())
        );
    }

    #[test]
    fn markdown_drop_is_relative_to_nested_receiving_document() {
        assert_eq!(
            drop_payload(
                DropTarget::Markdown {
                    document: "docs/guide.md".into(),
                },
                &f("assets/map.png"),
            ),
            Some("[map\\.png](../assets/map.png)".to_string())
        );
    }

    #[test]
    fn markdown_drop_preserves_backslash_in_unix_basename() {
        assert_eq!(
            drop_payload(
                DropTarget::Markdown {
                    document: "docs/guide.md".into(),
                },
                &f("assets/draft\\final.png"),
            ),
            Some("[draft\\\\final\\.png](../assets/draft%5Cfinal.png)".to_string())
        );
    }

    #[test]
    fn markdown_drop_escapes_emphasis_and_inline_html_in_label() {
        assert_eq!(
            drop_payload(
                DropTarget::Markdown {
                    document: "docs/guide.md".into(),
                },
                &f("assets/*draft*.md"),
            ),
            Some("[\\*draft\\*\\.md](../assets/%2Adraft%2A.md)".to_string())
        );
        assert_eq!(
            drop_payload(
                DropTarget::Markdown {
                    document: "docs/guide.md".into(),
                },
                &f("assets/a<b>.md"),
            ),
            Some("[a\\<b\\>\\.md](../assets/a%3Cb%3E.md)".to_string())
        );
    }

    #[test]
    fn target_resolution_uses_markdown_document_and_refuses_read_only_preview() {
        assert_eq!(
            target_for_pane(Some("docs/guide.md")),
            DropTarget::Markdown {
                document: "docs/guide.md".into(),
            }
        );
        assert_eq!(target_for_pane(Some("src/main.rs")), DropTarget::None);
        assert_eq!(
            preview_target(false, Some("docs/guide.md")),
            DropTarget::None
        );
    }

    #[test]
    fn release_surface_routes_terminal_markdown_preview_and_missed_click() {
        assert_eq!(
            release_surface(Some(4), None, false, None),
            (Some(4), DropTarget::Terminal)
        );
        let (terminal_pane, terminal_target) = release_surface(Some(4), None, false, None);
        assert_eq!(terminal_pane, Some(4));
        assert_eq!(
            drop_payload(terminal_target, &f("assets/map.png")),
            Some("assets/map.png".to_string()),
            "the release payload is input text and has no execution key"
        );
        assert_eq!(
            release_surface(Some(4), Some("docs/guide.md"), false, None),
            (
                Some(4),
                DropTarget::Markdown {
                    document: "docs/guide.md".into(),
                }
            )
        );
        assert_eq!(
            release_surface(Some(4), Some("src/main.rs"), false, None),
            (Some(4), DropTarget::None)
        );
        assert_eq!(
            release_surface(Some(4), Some("docs/guide.md"), true, Some("docs/other.md")),
            (None, DropTarget::None)
        );
        let click = FileDrag::new("assets/map.png".into(), (8, 2));
        let (pane, target) = release_surface(Some(4), None, false, None);
        assert_eq!(click.release_target(pane), None);
        assert_eq!(target, DropTarget::Terminal);
    }

    #[test]
    fn no_target_and_empty_path_are_noops() {
        assert_eq!(drop_payload(DropTarget::None, &f("x")), None);
        assert_eq!(drop_payload(DropTarget::Terminal, &f("")), None);
    }
    #[test]
    fn terminal_drop_refuses_control_characters() {
        // C0 line endings (an Enter at a non-bracketed prompt), ESC (readline
        // bindings), DEL and a C1 CSI must never reach a PTY — even quoted.
        for p in [
            "a\nrm -rf ~",
            "a\rb",
            "a\u{1b}[200~b",
            "a\u{7f}b",
            "a\u{9b}b",
            "\t",
            "nul\0",
        ] {
            assert_eq!(drop_payload(DropTarget::Terminal, &f(p)), None, "{p:?}");
            assert_eq!(
                drop_payload(
                    DropTarget::Markdown {
                        document: "doc.md".into(),
                    },
                    &f(p)
                ),
                None,
                "{p:?}"
            );
        }
    }

    #[test]
    fn terminal_drop_keeps_leading_dash_paths_verbatim() {
        // A leading `-` is only ever an argument typed at the prompt; nothing
        // is executed, so the path is inserted as-is (no `./` rewriting).
        assert_eq!(
            drop_payload(DropTarget::Terminal, &f("-rf")),
            Some("-rf".to_string())
        );
        assert_eq!(
            drop_payload(DropTarget::Terminal, &f("-a b")),
            Some("'-a b'".to_string())
        );
    }

    #[test]
    fn terminal_drop_quotes_a_leading_equals_sign() {
        // zsh expands an unquoted leading `=name` to the command's path.
        assert_eq!(
            drop_payload(DropTarget::Terminal, &f("=ls")),
            Some("'=ls'".to_string())
        );
        assert_eq!(
            drop_payload(DropTarget::Terminal, &f("a=b")),
            Some("a=b".to_string())
        );
    }

    #[test]
    fn terminal_drop_quotes_space_and_quote_name() {
        assert_eq!(
            drop_payload(DropTarget::Terminal, &f("a b'c.txt")),
            Some(r"'a b'\''c.txt'".to_string())
        );
    }

    #[test]
    fn terminal_drop_keeps_relative_path_unresolved() {
        assert_eq!(
            drop_payload(DropTarget::Terminal, &f("../x/./y.rs")),
            Some("../x/./y.rs".to_string())
        );
    }

    #[test]
    fn file_drag_without_motion_has_no_target() {
        let mut d = FileDrag::new("src/main.rs".into(), (5, 7));
        assert!(
            !d.on_motion(5, 7),
            "a sample on the press cell is not a move"
        );
        assert!(!d.moved);
        assert_eq!(d.release_target(Some(3)), None);
    }

    #[test]
    fn file_drag_moved_then_released_over_pane_targets_it() {
        let mut d = FileDrag::new("src/main.rs".into(), (5, 7));
        assert!(d.on_motion(6, 7), "first move reports the transition");
        assert!(!d.on_motion(9, 9), "later moves do not re-report");
        assert!(
            !d.on_motion(5, 7),
            "returning to the press cell stays moved"
        );
        assert!(d.moved);
        assert_eq!(d.release_target(Some(3)), Some(3));
    }

    #[test]
    fn file_drag_released_over_nothing_has_no_target() {
        let mut d = FileDrag::new("src/main.rs".into(), (5, 7));
        assert!(d.on_motion(5, 8));
        assert_eq!(d.release_target(None), None);
    }

    fn r(x: usize, y: usize, cols: usize, rows: usize) -> Rect {
        Rect { x, y, cols, rows }
    }

    #[test]
    fn pane_at_is_half_open_on_frame_rects() {
        // Two side-by-side panes: 1 at x 10..20, 2 at x 20..30, rows 2..12.
        let frames = [
            (1, r(10, 2, 10, 10), r(11, 3, 8, 8)),
            (2, r(20, 2, 10, 10), r(21, 3, 8, 8)),
        ];
        // Start edges inclusive (the frame/title cell counts).
        assert_eq!(pane_at(&frames, 10, 2), Some(1));
        assert_eq!(pane_at(&frames, 20, 2), Some(2));
        // End edges exclusive.
        assert_eq!(pane_at(&frames, 19, 11), Some(1));
        assert_eq!(pane_at(&frames, 30, 5), None);
        assert_eq!(pane_at(&frames, 15, 12), None);
        // Outside entirely (sidebar / panel / bars).
        assert_eq!(pane_at(&frames, 9, 5), None);
        assert_eq!(pane_at(&frames, 15, 1), None);
        assert_eq!(pane_at(&[], 0, 0), None);
    }

    #[test]
    fn status_path_neutralizes_controls_and_clips() {
        assert_eq!(status_path("src/main.rs"), "src/main.rs");
        assert!(!status_path("a\u{1b}b\nc").chars().any(char::is_control));
        let long = "x".repeat(STATUS_PATH_MAX + 10);
        let shown = status_path(&long);
        assert_eq!(shown.chars().count(), STATUS_PATH_MAX);
        assert!(shown.ends_with('…'));
        assert_eq!(
            status_path(&"y".repeat(STATUS_PATH_MAX)).chars().count(),
            STATUS_PATH_MAX
        );
    }
}
