//! The lazygit-style option/confirm menu for the git panel: a small fixed
//! list with letter hotkeys, j/k + Enter selection, Esc cancel, painted as a
//! centered layer ([`LayerSpec`]/[`open_layer`] — dim backdrop, shadow, boxed
//! border). Not a fuzzy palette: every menu is built whole by a constructor
//! below and the loop dispatches on the typed [`MenuChoice`] it picks.
//!
//! j/k/q are reserved for navigation and cancel, so no constructor may hand
//! out those letters as hotkeys (asserted in tests, debug-asserted in
//! [`MenuOverlay::new`] alongside hotkey uniqueness).
#![allow(dead_code)] // the loop adopts menus incrementally; choices/constructors land ahead of their call sites

use termwiz::input::{KeyCode, Modifiers};
use termwiz::surface::Surface;

use crate::chrome::S;
use crate::compositor::Rect;
use crate::layer::{Anchor, LayerSpec, open_layer};
use crate::seg::{self, Line, Seg, Tok, seg, sp};
use thegn_core::theme::Hue;

/// A typed menu outcome the event loop dispatches on.
#[derive(Debug, Clone, PartialEq)]
pub enum MenuChoice {
    // rebase options (m)
    RebaseContinue,
    RebaseAbort,
    RebaseSkip,
    // reset menu (D) — sha of the selected commit (or HEAD)
    ResetSoft(String),
    ResetMixed(String),
    ResetHard(String),
    Nuke,
    // custom patch options (C-p)
    PatchApply,
    PatchApplyReverse,
    PatchToIndex,
    PatchNewCommit,
    PatchRemoveFromCommit,
    PatchReset,
    // diff-mode menu (W)
    DiffExit,
    // bisect menu (b)
    BisectStart,
    BisectMarkGood,
    BisectMarkBad,
    BisectSkip,
    BisectReset,
    // branch actions
    BranchDelete {
        name: String,
        force: bool,
    },
    BranchForcePush,
    BranchPush,
    BranchPull,
    BranchSetUpstream(String),
    BranchRename(String),
    BranchMerge(String),
    BranchCreate,
    // cherry-pick conflict options
    CherryContinue,
    CherryAbort,
    CherrySkip,
    // merge conflict options
    MergeContinue,
    MergeAbort,
    // revert conflict options
    RevertContinue,
    RevertAbort,
    // fetch all remotes
    BranchFetch,
    // custom command by index into the config list
    CustomCommand(usize),
    // undo/redo confirmation (carries the human description shown)
    ConfirmUndo,
    ConfirmRedo,
    // generic yes/no confirm — the loop interprets `tag`
    Confirm {
        tag: &'static str,
        arg: String,
    },
    // delete worktree confirm: variant to capture "leave files" intent
    ConfirmDeleteWorktrees {
        keep_files: bool,
        force: bool,
    },
    // the `[c]` arm of the close-or-delete chooser: close the pending worktree
    // groups (forget them in thegn) without touching branch or files.
    ConfirmCloseWorktrees,
    // delete workspace confirm: variant to capture "leave files" intent
    ConfirmDeleteWorkspace {
        keep_files: bool,
    },
    // init git confirm
    ConfirmInitGit {
        path: String,
    },
    // new-project confirm: mkdir the leaf (parent exists) + git init + open.
    ConfirmCreateProject {
        path: String,
    },
    // first-launch keymap picker (item 621): the chosen preset id
    // ("default" | "vscode" | "jetbrains").
    SetKeymapPreset(String),
    // share reach picker: the chosen reach (public/team/peer).
    ShareReach(thegn_core::config::ShareReach),
    // sandbox bring-up failed (failover off): retry the active worktree's env.
    SandboxRetry,
    // sandbox bring-up failed (failover = "ask"): run this worktree on the host
    // for now instead of blocking on the unreachable env.
    SandboxRunOnHost,
    /// Start a dormant container runtime with the command resolved for its prompt.
    SandboxStartRuntime {
        name: String,
        start_argv: Option<Vec<String>>,
    },
    // one-time model-credential answer for an unset Sprites env.
    ModelCredentialsForward(ModelCredentialTarget),
    ModelCredentialsNotNow(ModelCredentialTarget),
    ModelCredentialsNever(ModelCredentialTarget),
    Dismiss,
}

/// Which project+provider+worktree a model-credential answer applies to.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelCredentialTarget {
    pub project: String,
    pub provider: String,
    pub worktree: String,
    /// The tab to retry after the answer (the prompt was raised on it).
    pub group: String,
    pub tab: usize,
}

/// Why the menu exists (the loop uses this to rebuild on state change).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuKindTag {
    Rebase,
    Reset,
    Patch,
    Diff,
    BranchActions,
    CustomCommands,
    Bisect,
    Keybinds,
    UndoConfirm,
    RedoConfirm,
    Confirm,
    KeymapPicker,
    ShareReach,
    SandboxHalt,
    ModelCredentialsConsent,
}

/// One selectable row: an optional letter hotkey (rendered as a chip), the
/// label, a dim right-hand note, and the choice Enter/hotkey resolves to.
#[derive(Debug, Clone)]
pub struct MenuItem {
    pub key: Option<char>,
    pub label: String,
    pub note: Option<String>,
    pub choice: MenuChoice,
    /// Render the label in red; Enter still works.
    pub danger: bool,
}

fn item(key: Option<char>, label: impl Into<String>, choice: MenuChoice) -> MenuItem {
    MenuItem {
        key,
        label: label.into(),
        note: None,
        choice,
        danger: false,
    }
}

impl MenuItem {
    fn note(mut self, note: impl Into<String>) -> MenuItem {
        self.note = Some(note.into());
        self
    }
    fn danger(mut self) -> MenuItem {
        self.danger = true;
        self
    }
}

/// The open menu: a fixed item list with one selected row. The loop holds an
/// `Option<MenuOverlay>` the same way it holds the palette, feeds keys through
/// [`MenuOverlay::handle_key`], and paints it last via [`MenuOverlay::render`].
#[derive(Debug)]
pub struct MenuOverlay {
    pub tag: MenuKindTag,
    pub title: String,
    items: Vec<MenuItem>,
    selected: usize,
    /// A non-selectable note row above the items (the confirm body).
    body: Option<String>,
    /// Additional non-selectable note rows for prompts with several visible
    /// pieces of context.
    body_lines: Vec<String>,
}

/// What a key delivered to the menu meant.
#[derive(Debug, Clone, PartialEq)]
pub enum MenuOutcome {
    Pending,
    Cancel,
    Pick(MenuChoice),
}

/// Keys the menu itself owns; constructors must not hand them out as hotkeys.
const RESERVED: [char; 3] = ['j', 'k', 'q'];

/// Shown above remote delete choices while sandbox commits are not pulled back.
const UNPULLED_WARNING: &str = "WARNING: sandbox commits have not been pulled back";

impl MenuOverlay {
    pub fn new(tag: MenuKindTag, title: impl Into<String>, items: Vec<MenuItem>) -> Self {
        Self::new_with_default(tag, title, items, 0)
    }

    pub fn new_with_default(
        tag: MenuKindTag,
        title: impl Into<String>,
        items: Vec<MenuItem>,
        selected: usize,
    ) -> Self {
        #[cfg(debug_assertions)]
        {
            let keys: Vec<char> = items
                .iter()
                .filter_map(|i| i.key)
                .map(|c| c.to_ascii_lowercase())
                .collect();
            for (n, k) in keys.iter().enumerate() {
                debug_assert!(
                    !keys[..n].contains(k),
                    "duplicate menu hotkey {k:?} (matching is case-insensitive)"
                );
                debug_assert!(!RESERVED.contains(k), "menu hotkey {k:?} is reserved");
            }
        }
        MenuOverlay {
            tag,
            title: title.into(),
            items,
            selected,
            body: None,
            body_lines: Vec::new(),
        }
    }

    fn with_body(mut self, body: impl Into<String>) -> Self {
        self.body = Some(body.into());
        self
    }

    /// Put the unpulled-commits warning on its own first body row. Appended
    /// to the end of a one-line body, it was clipped off a normal-width
    /// terminal by long worktree names or placements, leaving the destructive
    /// "skip pull-back" choice with no visible warning.
    fn warn_unpulled(mut self, unpulled: bool) -> Self {
        if unpulled {
            let details = self.body.replace(UNPULLED_WARNING.into());
            self.body_lines = details.into_iter().chain(self.body_lines).collect();
        }
        self
    }

    #[must_use]
    pub fn with_body_lines(mut self, lines: impl IntoIterator<Item = String>) -> Self {
        self.body_lines = lines.into_iter().collect();
        self
    }

    /// The note row above the items, if any.
    pub fn body(&self) -> Option<&str> {
        self.body.as_deref()
    }

    pub fn body_lines(&self) -> &[String] {
        &self.body_lines
    }

    pub fn items(&self) -> &[MenuItem] {
        &self.items
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    /// j/k/↑↓ move (clamped at the ends); Enter picks the selected; a letter
    /// hotkey picks its item immediately (case-insensitive); Esc/q cancels;
    /// everything else is Pending.
    pub fn handle_key(&mut self, key: &KeyCode, mods: Modifiers) -> MenuOutcome {
        if mods.contains(Modifiers::CTRL) {
            return match key {
                KeyCode::Char('c' | 'C' | 'g' | 'G') => MenuOutcome::Cancel,
                _ => MenuOutcome::Pending,
            };
        }
        if mods.intersects(Modifiers::ALT | Modifiers::SUPER) {
            return MenuOutcome::Pending;
        }
        if crate::input::is_escape_key(key) {
            return MenuOutcome::Cancel;
        }
        match key {
            KeyCode::Char('q') => MenuOutcome::Cancel,
            KeyCode::DownArrow | KeyCode::Char('j') => {
                self.selected = (self.selected + 1).min(self.items.len().saturating_sub(1));
                self.sync_sandbox_profile_body();
                MenuOutcome::Pending
            }
            KeyCode::UpArrow | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
                self.sync_sandbox_profile_body();
                MenuOutcome::Pending
            }
            KeyCode::Enter => match self.items.get(self.selected) {
                Some(it) => MenuOutcome::Pick(it.choice.clone()),
                None => MenuOutcome::Cancel,
            },
            KeyCode::Char(c) => {
                let want = c.to_ascii_lowercase();
                match self
                    .items
                    .iter()
                    .find(|i| i.key.map(|k| k.to_ascii_lowercase()) == Some(want))
                {
                    Some(it) => MenuOutcome::Pick(it.choice.clone()),
                    None => MenuOutcome::Pending,
                }
            }
            _ => MenuOutcome::Pending,
        }
    }

    fn sync_sandbox_profile_body(&mut self) {
        let Some(MenuChoice::Confirm {
            tag: "sandbox-profile",
            arg,
        }) = self.items.get(self.selected).map(|item| &item.choice)
        else {
            return;
        };
        self.body = Some(if arg == "clear" {
            "Remove the worktree override and inherit the configured profile.".into()
        } else if let Ok(profile) = thegn_core::sandbox_pin::parse_pin(arg) {
            thegn_core::sandbox_pin::explain(profile).one_liner.into()
        } else {
            String::new()
        });
    }

    /// Content width: the widest `❯ [k] label … note` row (or the body),
    /// before open_layer's clamp-to-screen.
    fn content_cols(&self) -> usize {
        self.content_cols_for(usize::MAX)
    }

    /// [`Self::content_cols`] with each label measured only up to `max_label`
    /// cells: `open_layer` clamps to the screen anyway, so a row wider than
    /// the screen need not be scanned to its end every frame.
    fn content_cols_for(&self, max_label: usize) -> usize {
        // Terminal cells, not chars: a wide (CJK/emoji) label or branch name
        // occupies two cells per char, and sizing by char count clipped it.
        // Measure the text `seg()` paints: it replaces controls with a
        // one-cell glyph, so measuring the raw text undercounted zero-width
        // bidi/format controls and clipped the real content after them.
        let cells = |text: &str| {
            thegn_core::ui_text::text_cells(&crate::chrome_text::chrome_safe_text(text))
        };
        let title = crate::chrome_text::chrome_safe_text(&self.title);
        // `open_layer` paints the title from the left and the menu badge from
        // the right. Keep both complete, with a gap between their padded text.
        let title_and_badge = cells(&title)
            .saturating_add(cells(" menu "))
            .saturating_add(3);
        let row = |it: &MenuItem| {
            2 + it.key.map_or(0, |key| cells(&format!(" {key} ")) + 1)
                + cells_capped(&it.label, max_label)
                + it.note.as_ref().map_or(0, |n| 2 + cells(n))
        };
        self.items
            .iter()
            .map(row)
            .chain(self.body.iter().map(|b| cells(b)))
            .chain(self.body_lines.iter().map(|line| cells(line)))
            .chain(std::iter::once(title_and_badge))
            .max()
            .unwrap_or(0)
            .max(24)
    }

    /// The body and its detail lines on one row, for a layer too short to give
    /// each its own.
    fn joined_body(&self) -> String {
        let mut joined = self.body.clone().unwrap_or_default();
        for line in &self.body_lines {
            if !joined.is_empty() {
                joined.push_str(" · ");
            }
            joined.push_str(line);
        }
        joined
    }

    /// Paint as a centered layer: one row per item — `[key] label … note` —
    /// the selected row accent-tinted behind a `❯` marker, danger labels red.
    /// Sized to content (open_layer clamps to the screen) like the palette.
    pub fn render(&self, surface: &mut Surface, screen: Rect) {
        let body_rows = usize::from(self.body.is_some()) + self.body_lines.len();
        let mut spec = LayerSpec {
            title: crate::chrome_text::chrome_safe_text(&self.title).into_owned(),
            badge: Some(" menu ".into()),
            cols: self.content_cols_for(screen.cols),
            rows: body_rows + self.items.len(),
            anchor: Anchor::Center,
            ..LayerSpec::default()
        };
        // On a short screen the actions leave a single body row; size the layer
        // for the joined text so the target details stay next to the warning.
        let layer_rows = crate::layer::box_dims(&spec, screen).1.saturating_sub(2);
        if body_rows > 1 && layer_rows.saturating_sub(self.items.len()) == 1 {
            spec.cols = spec.cols.max(thegn_core::ui_text::text_cells(
                &crate::chrome_text::chrome_safe_text(&self.joined_body()),
            ));
        }
        let Some(inner) = open_layer(surface, screen, &spec) else {
            return;
        };
        let panel = Tok::Slot(S::Panel);

        let action_rows = self.items.len().min(inner.rows);
        let body_capacity = inner.rows.saturating_sub(action_rows);
        // A short layer may have room for only one body row. Preserve both
        // the warning and its target details there when the complete text
        // fits, instead of letting the warning consume the row by itself.
        let combined_body = if body_capacity == 1
            && (usize::from(self.body.is_some()) + self.body_lines.len()) > 1
        {
            let combined = self.joined_body();
            (thegn_core::ui_text::text_cells(&crate::chrome_text::chrome_safe_text(&combined))
                <= inner.cols)
                .then_some(combined)
        } else {
            None
        };
        let mut rendered_body_rows = 0usize;
        if let Some(body) = combined_body.as_ref().or(self.body.as_ref())
            && rendered_body_rows < body_capacity
        {
            seg::draw_line(
                surface,
                inner.x,
                inner.y,
                inner.cols,
                &Line::segs(vec![seg(Tok::Slot(S::Dim), body.clone())]),
                panel,
            );
            rendered_body_rows += 1;
        }

        for body in self.body_lines.iter().take(if combined_body.is_some() {
            0
        } else {
            body_capacity.saturating_sub(rendered_body_rows)
        }) {
            seg::draw_line(
                surface,
                inner.x,
                inner.y + rendered_body_rows,
                inner.cols,
                &Line::segs(vec![seg(Tok::Slot(S::Dim), body.clone())]),
                panel,
            );
            rendered_body_rows += 1;
        }

        // Scroll the item window so the selected row stays visible when the
        // list is taller than the layer (long keybinds/output/zone lists on a
        // short terminal): otherwise j moves the cursor onto an unpainted row
        // and Enter picks an item the user cannot see.
        let visible = inner.rows.saturating_sub(rendered_body_rows);
        let top = self.selected.saturating_sub(visible.saturating_sub(1));
        for (row, (index, it)) in self
            .items
            .iter()
            .enumerate()
            .skip(top)
            .take(visible)
            .enumerate()
        {
            let selected = index == self.selected;
            let pad = if selected { Tok::SelAccent } else { panel };
            let mut left: Vec<Seg> = vec![if selected {
                seg(Tok::Slot(S::Accent), "❯ ").bold()
            } else {
                sp(2)
            }];
            if let Some(k) = it.key {
                left.push(Seg::key(format!(" {k} ")));
                left.push(sp(1));
            }
            let label_fg = if it.danger {
                Tok::Hue(Hue::Red)
            } else if selected {
                Tok::Slot(S::Text)
            } else {
                Tok::Slot(S::Dim)
            };
            let mut label = seg(label_fg, fit_prefix(&it.label, inner.cols).to_string());
            if selected {
                label = label.bold();
            }
            left.push(label);
            let right: Vec<Seg> = it
                .note
                .iter()
                .map(|n| seg(Tok::Slot(S::Ghost), n.clone()))
                .collect();
            seg::draw_line(
                surface,
                inner.x,
                inner.y + rendered_body_rows + row,
                inner.cols,
                &Line::split(left, right),
                pad,
            );
        }
    }
}

/// The clean-tree remove menu (Alt-X, or `d` with confirmation on). The
/// non-destructive "keep files" arm is pre-selected, so a reflexive Enter
/// detaches the checkout and keeps every file. The delete rows name the
/// branch as kept: the destroy path never deletes a branch ref.
pub fn delete_worktree_menu(targets: usize, names_csv: &str) -> MenuOverlay {
    let title = format!("Delete {} worktree(s)?", targets);
    MenuOverlay::new_with_default(
        MenuKindTag::Confirm,
        title,
        vec![
            item(
                Some('y'),
                "delete worktree files from disk (branch kept)",
                MenuChoice::ConfirmDeleteWorktrees {
                    keep_files: false,
                    force: false,
                },
            )
            .danger(),
            item(
                Some('a'),
                "delete anyway (ignore blocking hooks)",
                MenuChoice::ConfirmDeleteWorktrees {
                    keep_files: false,
                    force: true,
                },
            )
            .danger(),
            item(
                // 'k' is a reserved nav key (cursor-up); use 'f' (files) so the
                // hotkey is reachable and the debug-assert in `new_with_default`
                // stays happy.
                Some('f'),
                "keep files (safe)",
                MenuChoice::ConfirmDeleteWorktrees {
                    keep_files: true,
                    force: false,
                },
            ),
            item(Some('n'), "cancel", MenuChoice::Dismiss),
        ],
        // Index of "keep files (safe)": the non-destructive default.
        2,
    )
    .with_body(format!("the branch and its commits are kept: {names_csv}"))
}

/// Delete confirmation for remote worktrees. The labels describe the existing
/// pull-back/teardown choices; the location is supplied by hydration so opening
/// the menu performs no I/O.
pub fn delete_remote_worktree_menu(
    targets: usize,
    names_csv: &str,
    placements_csv: &str,
    unpulled: bool,
    provider: bool,
) -> MenuOverlay {
    let delete_label = if provider {
        "pull back commits, then destroy sandbox"
    } else {
        "delete remote checkout and sandbox"
    };
    let force_label = if provider {
        "delete anyway (skip pull-back; destroy sandbox)"
    } else {
        "delete anyway (ignore blocking hooks; destroy remote checkout)"
    };
    let body = format!("{placements_csv}; the local branch is kept");
    MenuOverlay::new_with_default(
        MenuKindTag::Confirm,
        format!("Delete {targets} worktree(s)?"),
        vec![
            item(
                Some('y'),
                delete_label,
                MenuChoice::ConfirmDeleteWorktrees {
                    keep_files: false,
                    force: false,
                },
            )
            .danger(),
            item(
                Some('a'),
                force_label,
                MenuChoice::ConfirmDeleteWorktrees {
                    keep_files: false,
                    force: true,
                },
            )
            .danger(),
            item(
                Some('f'),
                "keep sandbox running (cancel delete)",
                MenuChoice::Dismiss,
            ),
            item(Some('n'), "cancel", MenuChoice::Dismiss),
        ],
        2,
    )
    .with_body(format!("{body}: {names_csv}"))
    .warn_unpulled(unpulled)
}

pub fn delete_remote_worktree_menu_dirty(
    dirty: usize,
    dirty_csv: &str,
    placements_csv: &str,
    unpulled: bool,
    provider: bool,
) -> MenuOverlay {
    let delete_label = if provider {
        "pull back commits, then destroy sandbox"
    } else {
        "delete remote checkout and sandbox"
    };
    let force_label = if provider {
        "delete anyway (skip pull-back; destroy sandbox)"
    } else {
        "delete anyway (ignore blocking hooks; destroy remote checkout)"
    };
    let body = format!("uncommitted work will be LOST in: {dirty_csv}; {placements_csv}");
    MenuOverlay::new_with_default(
        MenuKindTag::Confirm,
        format!("Delete {dirty} worktree(s) with UNCOMMITTED changes?"),
        vec![
            item(
                Some('y'),
                delete_label,
                MenuChoice::ConfirmDeleteWorktrees {
                    keep_files: false,
                    force: false,
                },
            )
            .danger(),
            item(
                Some('a'),
                force_label,
                MenuChoice::ConfirmDeleteWorktrees {
                    keep_files: false,
                    force: true,
                },
            )
            .danger(),
            item(
                Some('f'),
                "keep sandbox running (cancel delete)",
                MenuChoice::Dismiss,
            ),
            item(Some('n'), "cancel", MenuChoice::Dismiss),
        ],
        3,
    )
    .with_body(body)
    .warn_unpulled(unpulled)
}

/// The sidebar's unified close-or-delete chooser (`d` / `Delete`): a
/// *disambiguation* modal, not just a confirmation, so it always opens
/// regardless of `confirm_delete`. Close (safe, default) forgets the worktree
/// but keeps branch + files; delete is the destructive arm.
pub fn close_or_delete_menu(targets: usize, names_csv: &str) -> MenuOverlay {
    let title = if targets == 1 {
        "Close or delete this worktree?".to_string()
    } else {
        format!("Close or delete {targets} worktrees?")
    };
    MenuOverlay::new_with_default(
        MenuKindTag::Confirm,
        title,
        vec![
            item(
                Some('c'),
                "close — keep branch & files on disk",
                MenuChoice::ConfirmCloseWorktrees,
            ),
            item(
                Some('y'),
                "delete worktree files from disk (branch kept)",
                MenuChoice::ConfirmDeleteWorktrees {
                    keep_files: false,
                    force: false,
                },
            )
            .danger(),
            item(
                Some('a'),
                "delete anyway (ignore blocking hooks)",
                MenuChoice::ConfirmDeleteWorktrees {
                    keep_files: false,
                    force: true,
                },
            )
            .danger(),
            item(Some('n'), "cancel", MenuChoice::Dismiss),
        ],
        0,
    )
    .with_body(names_csv)
}

/// Safe chooser for an inactive worktree whose current placement and
/// pull-back state have not been refreshed. Keep close available, but require
/// the user to activate the target before offering any destructive choice.
pub fn close_or_delete_unverified_menu(targets: usize, names_csv: &str) -> MenuOverlay {
    let title = if targets == 1 {
        "Worktree details need refresh before delete".to_string()
    } else {
        format!("{targets} worktree details need refresh before delete")
    };
    MenuOverlay::new_with_default(
        MenuKindTag::Confirm,
        title,
        vec![
            item(
                Some('c'),
                "close — keep branch & files on disk",
                MenuChoice::ConfirmCloseWorktrees,
            ),
            item(Some('n'), "cancel", MenuChoice::Dismiss),
        ],
        0,
    )
    .with_body(format!(
        "{names_csv} · switch to this worktree to refresh placement and pull-back status before deleting"
    ))
}

pub fn delete_unverified_worktree_menu(targets: usize, names_csv: &str) -> MenuOverlay {
    let title = if targets == 1 {
        "Worktree details need refresh before delete".to_string()
    } else {
        format!("{targets} worktree details need refresh before delete")
    };
    MenuOverlay::new(
        MenuKindTag::Confirm,
        title,
        vec![item(Some('n'), "cancel", MenuChoice::Dismiss)],
    )
    .with_body(format!(
        "{names_csv} · switch to this worktree to refresh placement and pull-back status before deleting"
    ))
}

pub fn close_or_delete_remote_menu(
    targets: usize,
    names_csv: &str,
    placements_csv: &str,
    unpulled: bool,
    provider: bool,
) -> MenuOverlay {
    let delete_label = if provider {
        "pull back commits, then destroy sandbox"
    } else {
        "delete remote checkout and sandbox"
    };
    let force_label = if provider {
        "delete anyway (skip pull-back; destroy sandbox)"
    } else {
        "delete anyway (ignore blocking hooks; destroy remote checkout)"
    };
    let title = if targets == 1 {
        "Close or delete this worktree?".to_string()
    } else {
        format!("Close or delete {targets} worktrees?")
    };
    let body = format!("{names_csv} · {placements_csv}");
    MenuOverlay::new_with_default(
        MenuKindTag::Confirm,
        title,
        vec![
            item(
                Some('c'),
                "keep sandbox running (cancel delete)",
                MenuChoice::Dismiss,
            ),
            item(
                Some('y'),
                delete_label,
                MenuChoice::ConfirmDeleteWorktrees {
                    keep_files: false,
                    force: false,
                },
            )
            .danger(),
            item(
                Some('a'),
                force_label,
                MenuChoice::ConfirmDeleteWorktrees {
                    keep_files: false,
                    force: true,
                },
            )
            .danger(),
            item(Some('n'), "cancel", MenuChoice::Dismiss),
        ],
        0,
    )
    .with_body(body)
    .warn_unpulled(unpulled)
}

pub fn close_or_delete_remote_menu_dirty(
    dirty: usize,
    dirty_csv: &str,
    placements_csv: &str,
    unpulled: bool,
    provider: bool,
) -> MenuOverlay {
    let delete_label = if provider {
        "pull back commits, then destroy sandbox"
    } else {
        "delete remote checkout and sandbox"
    };
    let force_label = if provider {
        "delete anyway (skip pull-back; destroy sandbox)"
    } else {
        "delete anyway (ignore blocking hooks; destroy remote checkout)"
    };
    let body = format!("uncommitted work will be LOST in: {dirty_csv}; {placements_csv}");
    MenuOverlay::new_with_default(
        MenuKindTag::Confirm,
        format!("Delete {dirty} worktree(s) with UNCOMMITTED changes?"),
        vec![
            item(
                Some('c'),
                "keep sandbox running (cancel delete)",
                MenuChoice::Dismiss,
            ),
            item(
                Some('y'),
                delete_label,
                MenuChoice::ConfirmDeleteWorktrees {
                    keep_files: false,
                    force: false,
                },
            )
            .danger(),
            item(
                Some('a'),
                force_label,
                MenuChoice::ConfirmDeleteWorktrees {
                    keep_files: false,
                    force: true,
                },
            )
            .danger(),
            item(Some('n'), "cancel", MenuChoice::Dismiss),
        ],
        3,
    )
    .with_body(body)
    .warn_unpulled(unpulled)
}

/// The dirty-tree variant of [`close_or_delete_menu`]: preserves the
/// [`delete_worktree_menu_dirty`] safety net verbatim — the title/body shout
/// that uncommitted work will be LOST and the pre-selected default is the SAFE
/// `cancel`, so a dirty delete is never a single-Enter mistake.
pub fn close_or_delete_menu_dirty(dirty: usize, dirty_csv: &str) -> MenuOverlay {
    let title = format!("Delete {dirty} worktree(s) with UNCOMMITTED changes?");
    MenuOverlay::new_with_default(
        MenuKindTag::Confirm,
        title,
        vec![
            item(
                Some('c'),
                "close — keep branch & files on disk (safe)",
                MenuChoice::ConfirmCloseWorktrees,
            ),
            item(
                Some('y'),
                "delete from disk (discard changes)",
                MenuChoice::ConfirmDeleteWorktrees {
                    keep_files: false,
                    force: false,
                },
            )
            .danger(),
            item(
                Some('a'),
                "delete anyway (ignore blocking hooks)",
                MenuChoice::ConfirmDeleteWorktrees {
                    keep_files: false,
                    force: true,
                },
            )
            .danger(),
            item(Some('n'), "cancel", MenuChoice::Dismiss),
        ],
        3,
    )
    .with_body(format!("uncommitted work will be LOST in: {dirty_csv}"))
}

/// The sidebar sort-mode picker (`s`): a radio-style list, current mode noted.
/// Resolves to `Confirm { tag: "sidebar-sort", arg: <mode> }`.
pub fn sidebar_sort_menu(current: crate::sidebar::SortMode) -> MenuOverlay {
    use crate::sidebar::SortMode;
    let row = |key: char, label: &str, mode: SortMode| {
        let mut it = item(
            Some(key),
            label,
            MenuChoice::Confirm {
                tag: "sidebar-sort",
                arg: mode.as_str().to_string(),
            },
        );
        if mode == current {
            it = it.note("current");
        }
        it
    };
    let modes = [
        (
            'm',
            "manual — rows stay where you put them",
            SortMode::Manual,
        ),
        ('a', "name — alphabetical", SortMode::Name),
        ('r', "recent — newest first", SortMode::Recent),
        (
            't',
            "attention — what needs you floats up",
            SortMode::Attention,
        ),
        ('l', "live — most-recently-active first", SortMode::Live),
    ];
    let default = modes
        .iter()
        .position(|(_, _, m)| *m == current)
        .unwrap_or(0);
    MenuOverlay::new_with_default(
        MenuKindTag::Confirm,
        "Sort worktrees by",
        modes
            .into_iter()
            .map(|(k, label, mode)| row(k, label, mode))
            .collect(),
        default,
    )
}

/// The dirty-tree variant of [`delete_worktree_menu`], shown whenever one or
/// more targets have uncommitted changes. It is raised EVEN when
/// `confirm_delete` is off — a destructive delete of unsaved work must never be
/// silent. The choices resolve to the same `ConfirmDeleteWorktrees` /
/// `Dismiss` as the clean menu (so the loop's Pick handler is reused untouched),
/// but the title/body shout that uncommitted work will be LOST and name the
/// dirty worktree(s), and the pre-selected default is the SAFE `cancel` rather
/// than a destructive row — a dirty delete is never a single-Enter mistake.
pub fn delete_worktree_menu_dirty(dirty: usize, dirty_csv: &str) -> MenuOverlay {
    let title = format!("Delete {dirty} worktree(s) with UNCOMMITTED changes?");
    MenuOverlay::new_with_default(
        MenuKindTag::Confirm,
        title,
        vec![
            item(
                Some('y'),
                "delete from disk (discard changes)",
                MenuChoice::ConfirmDeleteWorktrees {
                    keep_files: false,
                    force: false,
                },
            )
            .danger(),
            item(
                Some('a'),
                "delete anyway (ignore blocking hooks)",
                MenuChoice::ConfirmDeleteWorktrees {
                    keep_files: false,
                    force: true,
                },
            )
            .danger(),
            item(
                // 'k' is a reserved nav key (cursor-up); use 'f' (files), matching
                // the clean menu and keeping new_with_default's debug-assert happy.
                Some('f'),
                "keep files (safe)",
                MenuChoice::ConfirmDeleteWorktrees {
                    keep_files: true,
                    force: false,
                },
            ),
            item(Some('n'), "cancel", MenuChoice::Dismiss),
        ],
        3,
    )
    .with_body(format!("uncommitted work will be LOST in: {dirty_csv}"))
}

/// Confirm removing a workspace. The pre-selected default is the SAFE
/// "remove from thegn — keep all files" (matching VS Code's "remove folder
/// from workspace", which never touches disk); deleting the branch worktree
/// directories is the explicit danger arm. The home checkout is never deleted
/// either way.
pub fn delete_workspace_menu(display: &str) -> MenuOverlay {
    let title = format!("Remove project '{display}'?");
    MenuOverlay::new_with_default(
        MenuKindTag::Confirm,
        title,
        vec![
            item(
                // 'k' is a reserved nav key (cursor-up); use 'f' (files).
                Some('f'),
                "remove from thegn — keep all files",
                MenuChoice::ConfirmDeleteWorkspace { keep_files: true },
            ),
            item(
                Some('y'),
                "also delete branch worktrees from disk",
                MenuChoice::ConfirmDeleteWorkspace { keep_files: false },
            )
            .danger(),
            item(Some('n'), "cancel", MenuChoice::Dismiss),
        ],
        0,
    )
    .with_body("the home checkout is kept either way")
}

/// A 2-item yes/no confirm built on the same component: `[y]` resolves to
/// `Confirm { tag, arg }`, `[n]` to `Dismiss`; `body` is the non-selectable
/// note row above them.
pub fn confirm_menu(
    title: impl Into<String>,
    body: impl Into<String>,
    tag: &'static str,
    arg: String,
    danger: bool,
) -> MenuOverlay {
    let mut yes = item(Some('y'), "confirm", MenuChoice::Confirm { tag, arg });
    if danger {
        yes = yes.danger();
    }
    MenuOverlay::new(
        MenuKindTag::Confirm,
        title,
        vec![yes, item(Some('n'), "cancel", MenuChoice::Dismiss)],
    )
    .with_body(body)
}

/// One row of [`choice_menu`]: a hotkey, its label, and the arg it confirms
/// with (`None` makes the row a plain dismiss).
pub struct ChoiceRow {
    pub key: Option<char>,
    pub label: String,
    pub arg: Option<String>,
}

/// A multi-row confirm: each row resolves to `Confirm { tag, arg }` (or
/// `Dismiss` for an arg-less row); `body` is the note above the rows.
pub fn choice_menu(
    title: impl Into<String>,
    body: impl Into<String>,
    tag: &'static str,
    rows: Vec<ChoiceRow>,
) -> MenuOverlay {
    let items = rows
        .into_iter()
        .map(|r| {
            let choice = match r.arg {
                Some(arg) => MenuChoice::Confirm { tag, arg },
                None => MenuChoice::Dismiss,
            };
            item(r.key, r.label, choice)
        })
        .collect();
    MenuOverlay::new(MenuKindTag::Confirm, title, items).with_body(body)
}

/// [`confirm_menu`] (always `danger`) with the cursor pre-set on `cancel`, so
/// Enter alone does nothing: the user must move to `confirm` (or press `y`).
pub fn confirm_menu_default_cancel(
    title: impl Into<String>,
    body: impl Into<String>,
    tag: &'static str,
    arg: String,
) -> MenuOverlay {
    let mut m = confirm_menu(title, body, tag, arg, true);
    m.selected = 1;
    m
}

/// Choose a merge method after reviewing the cached blockers.
pub fn pr_merge_menu(number: u64, blockers: &[String]) -> MenuOverlay {
    let danger = !blockers.is_empty();
    let mut items = vec![
        item(
            Some('s'),
            "squash (default)",
            MenuChoice::Confirm {
                tag: "pr-merge",
                arg: "squash".into(),
            },
        ),
        item(
            Some('m'),
            "merge commit",
            MenuChoice::Confirm {
                tag: "pr-merge",
                arg: "merge".into(),
            },
        ),
        item(
            Some('r'),
            "rebase",
            MenuChoice::Confirm {
                tag: "pr-merge",
                arg: "rebase".into(),
            },
        ),
        item(Some('n'), "cancel", MenuChoice::Dismiss),
    ];
    if danger {
        for choice in items.iter_mut().take(3) {
            choice.danger = true;
        }
    }
    let body = if blockers.is_empty() {
        "no known blockers".to_string()
    } else {
        format!("blockers: {}", blockers.join(" · "))
    };
    MenuOverlay::new_with_default(
        MenuKindTag::Confirm,
        format!("merge PR #{number}?"),
        items,
        0,
    )
    .with_body(body)
}

/// The System ▸ Hosts action menu (opened with `m` on a host row): a
/// discoverable list mirroring the per-key accelerators, plus remove. Every
/// item resolves to a `Confirm { tag, arg: host_id }` routed by
/// `crate::handlers::host::intercept_menu_choice`. `remove host` is offered
/// only for runtime-added (DB) hosts — declarative `config.toml` hosts are
/// edited in the file.
pub fn host_actions_menu(name: &str, id: &str, is_db_def: bool) -> MenuOverlay {
    let arg = || id.to_string();
    let mut items = vec![
        item(
            Some('p'),
            "provision",
            MenuChoice::Confirm {
                tag: "host-provision",
                arg: arg(),
            },
        ),
        item(
            Some('r'),
            "re-probe",
            MenuChoice::Confirm {
                tag: "host-reprobe",
                arg: arg(),
            },
        ),
        item(
            Some('c'),
            "grant install consent",
            MenuChoice::Confirm {
                tag: "host-grant",
                arg: arg(),
            },
        ),
        item(
            Some('x'),
            "forget cached state",
            MenuChoice::Confirm {
                tag: "host-rm",
                arg: arg(),
            },
        )
        .danger(),
    ];
    if is_db_def {
        items.push(
            item(
                None,
                "remove host",
                MenuChoice::Confirm {
                    tag: "host-remove",
                    arg: arg(),
                },
            )
            .danger(),
        );
    }
    MenuOverlay::new(MenuKindTag::Confirm, format!("host: {name}"), items)
}

/// A non-local environment (provider/k8s/ssh) could not be brought up and
/// failover is off, so thegn refuses to silently open a host shell. `[r]`
/// retries the bring-up; `[n]`/Esc dismisses (the worktree stays without a pane).
/// `title` names the placement; `body` is the failure reason + how to allow
/// failover. Resolves to `SandboxRetry` or `Dismiss`.
pub fn sandbox_halt_menu(title: impl Into<String>, body: impl Into<String>) -> MenuOverlay {
    MenuOverlay::new(
        MenuKindTag::SandboxHalt,
        title,
        vec![
            item(Some('r'), "retry bring-up", MenuChoice::SandboxRetry),
            item(Some('n'), "dismiss", MenuChoice::Dismiss),
        ],
    )
    .with_body(body)
}

/// The failover **`ask`** variant: same failed-bring-up modal, but with an
/// explicit `[h] run on host` escape hatch beside the retry — the honest middle
/// ground between a hard halt and a silent host drop. Resolves to
/// `SandboxRetry`, `SandboxRunOnHost`, or `Dismiss`.
pub fn sandbox_ask_menu(title: impl Into<String>, body: impl Into<String>) -> MenuOverlay {
    MenuOverlay::new(
        MenuKindTag::SandboxHalt,
        title,
        vec![
            item(Some('r'), "retry bring-up", MenuChoice::SandboxRetry),
            item(Some('h'), "run on host", MenuChoice::SandboxRunOnHost),
            item(Some('n'), "dismiss", MenuChoice::Dismiss),
        ],
    )
    .with_body(body)
}

/// The one-time model-credential question for an unset Sprites env. `[f]`
/// forwards and remembers, `[n]` withholds for this launch only, `[x]` never
/// forwards for this project+provider. `body` names the agents, the fixed env
/// keys and the sandbox; it never contains a credential value.
pub fn model_credentials_menu(
    body: impl Into<String>,
    target: ModelCredentialTarget,
) -> MenuOverlay {
    MenuOverlay::new(
        MenuKindTag::ModelCredentialsConsent,
        "forward model credentials?",
        vec![
            item(
                Some('f'),
                "forward, remember for this project",
                MenuChoice::ModelCredentialsForward(target.clone()),
            ),
            item(
                Some('n'),
                "not now",
                MenuChoice::ModelCredentialsNotNow(target.clone()),
            ),
            item(
                Some('x'),
                "never for this project",
                MenuChoice::ModelCredentialsNever(target),
            )
            .danger(),
        ],
    )
    .with_body(body)
}

/// The **dormant-runtime** variant: a runtime is installed but not running, so
/// beside "run on host" there is a fix the user can take without leaving thegn.
/// `start_argv` is shown in the prompt and carried into the choice so the worker
/// runs the command the user approved.
pub fn sandbox_dormant_menu(
    title: impl Into<String>,
    body: impl Into<String>,
    runtime: &str,
    start_argv: Option<&[String]>,
) -> MenuOverlay {
    let mut items = Vec::new();
    if let Some(argv) = start_argv {
        let start_cmd = argv.join(" ");
        items.push(
            item(
                Some('s'),
                format!("start {runtime}"),
                MenuChoice::SandboxStartRuntime {
                    name: runtime.to_string(),
                    start_argv: Some(argv.to_vec()),
                },
            )
            .note(start_cmd),
        );
    }
    items.push(item(Some('h'), "run on host", MenuChoice::SandboxRunOnHost));
    items.push(item(Some('n'), "cancel", MenuChoice::Dismiss));
    MenuOverlay::new(MenuKindTag::SandboxHalt, title, items).with_body(body)
}

pub fn sandbox_profile_menu(
    current: thegn_core::config::SandboxProfile,
    pinned: bool,
) -> MenuOverlay {
    let options = [
        ("standard", thegn_core::config::SandboxProfile::Hardened),
        ("sealed", thegn_core::config::SandboxProfile::Sealed),
    ];
    let items = options
        .into_iter()
        .enumerate()
        .map(|(index, (arg, profile))| {
            let key = if index == 0 { 's' } else { 'e' };
            item(
                Some(key),
                arg.to_string(),
                MenuChoice::Confirm {
                    tag: "sandbox-profile",
                    arg: arg.to_string(),
                },
            )
            .note(if profile == thegn_core::config::SandboxProfile::Sealed {
                "SSH/provider environments and run-on-host are refused."
            } else {
                thegn_core::sandbox_pin::explain(profile).one_liner
            })
        })
        .chain(pinned.then(|| {
            item(
                Some('c'),
                "clear override",
                MenuChoice::Confirm {
                    tag: "sandbox-profile",
                    arg: "clear".to_string(),
                },
            )
        }))
        .collect();
    let selected = usize::from(current == thegn_core::config::SandboxProfile::Sealed);
    let body = thegn_core::sandbox_pin::explain(current).one_liner;
    let mut menu =
        MenuOverlay::new_with_default(MenuKindTag::Confirm, "Isolation profile", items, selected)
            .with_body(body);
    menu.sync_sandbox_profile_body();
    menu
}

/// Zone rows the palette picker lists before the overflow note.
pub const ZONE_PICK_CAP: usize = 20;
/// The `zone-pick`/`zone-assign` arg meaning "no zone" (unassign).
pub const ZONE_NONE_ARG: &str = "-";

/// The zone picker: one row per zone (the current one noted `current` and
/// pre-selected), an overflow note past [`ZONE_PICK_CAP`] pointing at the CLI,
/// and `(none)` only when the workspace is zoned. No hotkeys: zone names are
/// free text, so letters would collide. Rows resolve to
/// `Confirm { tag: "zone-pick", arg }` (arg = zone name, or `-` for none).
/// A zone literally named `-` is skipped: the arg would read as "none".
pub fn zone_pick_menu(names: &[String], current: Option<&str>) -> MenuOverlay {
    let pick = |arg: &str| MenuChoice::Confirm {
        tag: "zone-pick",
        arg: arg.to_string(),
    };
    let listable: Vec<&String> = names
        .iter()
        .filter(|name| name.as_str() != ZONE_NONE_ARG)
        .collect();
    let mut items: Vec<MenuItem> = Vec::new();
    let mut selected = 0;
    for name in listable.iter().take(ZONE_PICK_CAP) {
        let mut row = item(None, name.as_str(), pick(name));
        if current == Some(name.as_str()) {
            selected = items.len();
            row = row.note("current");
        }
        items.push(row);
    }
    if listable.len() > ZONE_PICK_CAP {
        items.push(item(
            None,
            format!(
                "+{} more: thegn zone assign",
                listable.len() - ZONE_PICK_CAP
            ),
            MenuChoice::Dismiss,
        ));
    }
    if current.is_some() {
        items.push(item(None, "(none)", pick(ZONE_NONE_ARG)).note("unassign"));
    }
    MenuOverlay::new_with_default(
        MenuKindTag::Confirm,
        "Assign workspace to zone",
        items,
        selected,
    )
}

/// The confirm after a zone pick. A change that can only narrow ceilings is a
/// plain confirm; one that may widen them (unassign, or a move between zones)
/// defaults to cancel. Resolves to `Confirm { tag: "zone-assign", arg }`.
pub fn zone_assign_confirm_menu(
    title: impl Into<String>,
    body: impl Into<String>,
    arg: String,
    may_widen: bool,
) -> MenuOverlay {
    if may_widen {
        confirm_menu_default_cancel(title, body, "zone-assign", arg)
    } else {
        confirm_menu(title, body, "zone-assign", arg, false)
    }
}

pub fn keymap_preset_menu() -> MenuOverlay {
    MenuOverlay::new(
        MenuKindTag::KeymapPicker,
        "Choose a keymap",
        vec![
            item(
                Some('d'),
                "thegn defaults",
                MenuChoice::SetKeymapPreset("default".into()),
            )
            .note("Alt/Ctrl chords"),
            item(
                Some('v'),
                "VS Code",
                MenuChoice::SetKeymapPreset("vscode".into()),
            )
            .note("Ctrl+P, Ctrl+Shift+P, Ctrl+B"),
            item(
                Some('i'),
                "JetBrains",
                MenuChoice::SetKeymapPreset("jetbrains".into()),
            )
            .note("Ctrl+Shift+A, Ctrl+E"),
        ],
    )
    .with_body("Familiar shortcuts on top of the defaults. Change later with keymap_preset.")
}

/// Share reach picker (`Alt+Shift+S`): pick *who* the share is for; each reach
/// maps to a provider via `[share] public`/`team`/`peer`. Built from the
/// worktree's configured reaches; the public option is flagged as a caution.
pub fn reach_picker(cfg: &thegn_core::config::ShareConfig) -> MenuOverlay {
    use thegn_core::config::ShareReach;
    let items = cfg
        .configured_reaches()
        .into_iter()
        .map(|r| {
            let (glyph, key, desc) = match r {
                ShareReach::Public => ('\u{1f310}', 'p', "internet — anyone with the link"),
                ShareReach::Team => ('\u{1f465}', 't', "your tailnet / a teammate"),
                ShareReach::Peer => ('\u{1f517}', 'r', "a machine you hand a ticket to"),
            };
            let it = item(
                Some(key),
                format!("{glyph} {} — {desc}", r.as_str()),
                MenuChoice::ShareReach(r),
            )
            .note(cfg.reach_provider(r).as_str());
            if r == ShareReach::Public {
                it.danger()
            } else {
                it
            }
        })
        .collect();
    MenuOverlay::new(MenuKindTag::ShareReach, "Share to…", items)
}

/// Rebase options: continue + skip only while a rebase is conflicted/running.
pub fn rebase_menu(conflicted: bool) -> MenuOverlay {
    let mut items = Vec::new();
    if conflicted {
        items.push(item(
            Some('c'),
            "continue rebase",
            MenuChoice::RebaseContinue,
        ));
        items.push(item(Some('s'), "skip commit", MenuChoice::RebaseSkip));
    }
    items.push(item(Some('a'), "abort rebase", MenuChoice::RebaseAbort).danger());
    MenuOverlay::new(MenuKindTag::Rebase, "rebase", items)
}

/// Reset to a commit: soft/mixed/hard against `sha` (labelled with `short`)
/// plus the nuke-working-tree escape hatch; hard + nuke are danger rows.
pub fn reset_menu(sha: &str, short: &str) -> MenuOverlay {
    let to = format!("to {short}");
    MenuOverlay::new(
        MenuKindTag::Reset,
        "reset",
        vec![
            item(Some('s'), "soft reset", MenuChoice::ResetSoft(sha.into())).note(&to),
            item(Some('m'), "mixed reset", MenuChoice::ResetMixed(sha.into())).note(&to),
            item(Some('h'), "hard reset", MenuChoice::ResetHard(sha.into()))
                .note(&to)
                .danger(),
            item(Some('n'), "nuke working tree", MenuChoice::Nuke)
                .note("reset --hard + clean -fd")
                .danger(),
        ],
    )
}

/// Custom-patch options for the building-patch mode.
pub fn patch_menu() -> MenuOverlay {
    MenuOverlay::new(
        MenuKindTag::Patch,
        "custom patch",
        vec![
            item(Some('a'), "apply patch", MenuChoice::PatchApply),
            item(
                Some('r'),
                "apply patch in reverse",
                MenuChoice::PatchApplyReverse,
            ),
            item(
                Some('i'),
                "move patch out into index",
                MenuChoice::PatchToIndex,
            ),
            item(
                Some('c'),
                "move patch into new commit",
                MenuChoice::PatchNewCommit,
            ),
            item(
                Some('d'),
                "remove patch from original commit",
                MenuChoice::PatchRemoveFromCommit,
            )
            .danger(),
            item(Some('x'), "discard patch (exit)", MenuChoice::PatchReset),
        ],
    )
}

/// Diff-mode options while comparing against `marked`.
pub fn diff_menu(marked: &str) -> MenuOverlay {
    MenuOverlay::new(
        MenuKindTag::Diff,
        "diffing",
        vec![item(Some('x'), "exit diff mode", MenuChoice::DiffExit).note(format!("vs {marked}"))],
    )
}

/// Bisect options: start when inactive; mark good/bad/skip/reset while active.
pub fn bisect_menu(active: bool) -> MenuOverlay {
    let items = if active {
        vec![
            item(Some('g'), "mark commit good", MenuChoice::BisectMarkGood),
            item(Some('b'), "mark commit bad", MenuChoice::BisectMarkBad),
            item(Some('s'), "skip commit", MenuChoice::BisectSkip),
            item(Some('r'), "reset bisect", MenuChoice::BisectReset),
        ]
    } else {
        vec![item(Some('s'), "start bisect", MenuChoice::BisectStart)]
    };
    MenuOverlay::new(MenuKindTag::Bisect, "bisect", items)
}

/// Actions on branch `name`; delete is omitted for the checked-out branch.
pub fn branch_menu(name: &str, is_head: bool) -> MenuOverlay {
    branch_menu_held(name, is_head, false)
}

fn branch_menu_held(name: &str, is_head: bool, held_by_sibling: bool) -> MenuOverlay {
    let mut items = Vec::new();
    if !is_head && !held_by_sibling {
        // Two items, because there is only one honest way to offer this.
        //
        // `force: false` is `git branch -d`, which REFUSES an unmerged branch —
        // so the old single item promising "forces if unmerged" said the
        // opposite of what it did. The refusal then surfaced only as a one-line
        // status that is easy to miss, which reads as the delete doing nothing.
        //
        // Not simply flipping the flag to `true`: this path has no confirm
        // step, so one keystroke would discard unmerged commits. The safe
        // delete keeps the plain key; forcing is a separate, explicit choice.
        items.push(
            item(
                Some('d'),
                format!("delete {name}"),
                MenuChoice::BranchDelete {
                    name: name.into(),
                    force: false,
                },
            )
            .note("refuses if unmerged")
            .danger(),
        );
        items.push(
            item(
                // 'x', not 'D': hotkey matching is case-insensitive, so 'D'
                // collides with the plain delete above — a guardrail test
                // catches it.
                Some('x'),
                format!("force delete {name}"),
                MenuChoice::BranchDelete {
                    name: name.into(),
                    force: true,
                },
            )
            .note("discards unmerged commits")
            .danger(),
        );
    }
    if is_head {
        items.push(item(Some('f'), "force push", MenuChoice::BranchForcePush).danger());
        items.push(item(Some('p'), "push", MenuChoice::BranchPush));
        items.push(item(Some('l'), "pull", MenuChoice::BranchPull));
    }
    items.push(item(
        Some('u'),
        "set upstream",
        MenuChoice::BranchSetUpstream(name.into()),
    ));
    items.push(item(
        Some('r'),
        "rename",
        MenuChoice::BranchRename(name.into()),
    ));
    MenuOverlay::new(MenuKindTag::BranchActions, name, items)
}

/// Merge-conflict options.
pub fn merge_conflict_menu() -> MenuOverlay {
    MenuOverlay::new(
        MenuKindTag::Confirm,
        "merge conflicts",
        vec![
            item(Some('c'), "continue merge", MenuChoice::MergeContinue),
            item(Some('a'), "abort merge", MenuChoice::MergeAbort).danger(),
        ],
    )
}

/// Cherry-pick-conflict options.
pub fn cherry_conflict_menu() -> MenuOverlay {
    MenuOverlay::new(
        MenuKindTag::Confirm,
        "cherry-pick conflicts",
        vec![
            item(
                Some('c'),
                "continue cherry-pick",
                MenuChoice::CherryContinue,
            ),
            item(Some('s'), "skip commit", MenuChoice::CherrySkip),
            item(Some('a'), "abort cherry-pick", MenuChoice::CherryAbort).danger(),
        ],
    )
}

/// Continue/abort while a revert is stopped on conflicts.
pub fn revert_conflict_menu() -> MenuOverlay {
    MenuOverlay::new(
        MenuKindTag::Confirm,
        "revert conflicts",
        vec![
            item(Some('c'), "continue revert", MenuChoice::RevertContinue),
            item(Some('a'), "abort revert", MenuChoice::RevertAbort).danger(),
        ],
    )
}

/// The user's `[[git_commands]]` list from config: each row picks
/// `CustomCommand(i)` for its index.
///
/// The keys come from user config, so one that collides with the menu's own
/// navigation/cancel keys (j/k/q, any case) is dropped: the row stays
/// reachable with j/k + Enter instead of tripping the reserved-hotkey assert.
pub fn custom_commands_menu(cmds: &[(char, String)]) -> MenuOverlay {
    let items = cmds
        .iter()
        .enumerate()
        .map(|(i, (key, label))| {
            let key = (!RESERVED.contains(&key.to_ascii_lowercase())).then_some(*key);
            item(key, label.clone(), MenuChoice::CustomCommand(i))
        })
        .collect();
    MenuOverlay::new(MenuKindTag::CustomCommands, "custom commands", items)
}

/// A yes/no confirm for a computed undo/redo plan: `[y]` resolves to
/// `ConfirmUndo`/`ConfirmRedo` (the loop holds the plan), `[n]` dismisses.
pub fn undo_confirm_menu(body: impl Into<String>, redo: bool) -> MenuOverlay {
    let (tag, title, choice) = if redo {
        (MenuKindTag::RedoConfirm, "redo?", MenuChoice::ConfirmRedo)
    } else {
        (MenuKindTag::UndoConfirm, "undo?", MenuChoice::ConfirmUndo)
    };
    MenuOverlay::new(
        tag,
        title,
        vec![
            item(Some('y'), "confirm", choice).danger(),
            item(Some('n'), "cancel", MenuChoice::Dismiss),
        ],
    )
    .with_body(body)
}

pub fn init_git_menu(path: String) -> MenuOverlay {
    MenuOverlay::new(
        MenuKindTag::Confirm,
        "initialize git repository?".to_string(),
        vec![
            item(
                Some('y'),
                "initialize git repo",
                MenuChoice::ConfirmInitGit { path: path.clone() },
            ),
            item(Some('n'), "cancel", MenuChoice::Dismiss),
        ],
    )
    .with_body(format!("{} is not a git repository", path))
}

/// Confirm creating a brand-new project dir (parent already exists) with a
/// fresh `git init`, then opening it as a workspace.
pub fn create_project_menu(path: String) -> MenuOverlay {
    MenuOverlay::new(
        MenuKindTag::Confirm,
        "create new project?".to_string(),
        vec![
            item(
                Some('y'),
                "create directory + git init",
                MenuChoice::ConfirmCreateProject { path: path.clone() },
            ),
            item(Some('n'), "cancel", MenuChoice::Dismiss),
        ],
    )
    .with_body(format!("{} does not exist yet", path))
}

/// Branch actions including create + merge (the full `m`/`n` menu); merge
/// is omitted for the checked-out branch and delete also for a sibling-held one.
pub fn branch_actions_menu(name: &str, is_head: bool) -> MenuOverlay {
    branch_actions_menu_held(name, is_head, false)
}

pub fn branch_actions_menu_held(name: &str, is_head: bool, held_by_sibling: bool) -> MenuOverlay {
    let mut m = branch_menu_held(name, is_head, held_by_sibling);
    m.items
        .push(item(Some('n'), "new branch", MenuChoice::BranchCreate));
    m.items.push(item(
        Some('g'),
        "fetch all remotes (--prune)",
        MenuChoice::BranchFetch,
    ));
    // Merging a branch another worktree has checked out is valid Git (the merge
    // reads the ref), and in thegn most branches are some worktree's: only
    // DELETE is gated on `held_by_sibling`.
    if !is_head {
        m.items.push(item(
            Some('m'),
            format!("merge {name} into checked-out"),
            MenuChoice::BranchMerge(name.into()),
        ));
    }
    m
}

/// A read-only output popup (captured custom-command output): one row per
/// line, every pick dismisses. Long outputs truncate with a count row.
pub fn output_menu(title: impl Into<String>, text: &str) -> MenuOverlay {
    const CAP: usize = 30;
    // Captured output can reach 1 MiB: count the hidden tail instead of
    // collecting every line. Rows keep their full text; sizing and painting
    // only look at a screen-wide prefix (`cells_capped` / `fit_prefix`).
    let mut lines = text.lines();
    let mut items: Vec<MenuItem> = lines
        .by_ref()
        .take(CAP)
        .map(|l| item(None, l, MenuChoice::Dismiss))
        .collect();
    let more = lines.count();
    if more > 0 {
        items.push(item(
            None,
            format!("… +{more} more lines"),
            MenuChoice::Dismiss,
        ));
    }
    if items.is_empty() {
        items.push(item(None, "(no output)", MenuChoice::Dismiss));
    }
    MenuOverlay::new(MenuKindTag::CustomCommands, title, items)
}

/// Display cells of `text`, but stop scanning once `cap` cells are reached:
/// the result is exact below `cap` and at least `cap` otherwise. Keeps the
/// per-frame sizing of a megabyte-long row proportional to the screen width.
fn cells_capped(text: &str, cap: usize) -> usize {
    use unicode_width::UnicodeWidthChar;
    let mut cells = 0usize;
    for (at, c) in text.char_indices() {
        cells += c.width().unwrap_or(0);
        if cells >= cap {
            return thegn_core::ui_text::text_cells(&text[..at + c.len_utf8()]).max(cap);
        }
    }
    thegn_core::ui_text::text_cells(text)
}

/// The longest prefix of `text` that fits in `cols` cells (zero-width marks
/// stay with their base character; a wide char that would straddle the edge is
/// left out), so painting never clones or re-clips the whole row.
fn fit_prefix(text: &str, cols: usize) -> &str {
    use unicode_width::UnicodeWidthChar;
    let mut cells = 0usize;
    for (at, c) in text.char_indices() {
        let w = c.width().unwrap_or(0);
        if cells + w > cols {
            return &text[..at];
        }
        cells += w;
    }
    text
}

/// Commit-input toggles (item 328) carried by the commit message overlay:
/// Ctrl+N flips hook-skipping, Ctrl+S cycles signing. Rendered as a badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CommitToggles {
    /// `--no-verify`: skip pre-commit / commit-msg hooks.
    pub no_verify: bool,
    /// Signing override: `None` inherit · `Some(true)` `--gpg-sign` ·
    /// `Some(false)` `--no-gpg-sign`.
    pub sign: Option<bool>,
}

impl CommitToggles {
    /// Cycle the signing override: inherit → sign → no-sign → inherit.
    fn cycle_sign(&mut self) {
        self.sign = match self.sign {
            None => Some(true),
            Some(true) => Some(false),
            Some(false) => None,
        };
    }

    /// Compact badge text reflecting the current toggles.
    fn badge(self) -> String {
        let sign = match self.sign {
            None => "sign:auto",
            Some(true) => "sign:on",
            Some(false) => "sign:off",
        };
        let verify = if self.no_verify {
            "hooks:skip"
        } else {
            "hooks:on"
        };
        format!(" {sign} · {verify} ")
    }
}

/// A one-line text input overlay (commit message, stash message, command
/// prompts): printable keys edit, Backspace deletes, Enter submits, Esc (or
/// Ctrl+c) cancels. The loop holds it like the palette — feeds keys through
/// [`InputOverlay::handle_key`], paints it last via [`InputOverlay::render`] —
/// and pairs it with a purpose tag of its own.
#[derive(Debug)]
pub struct InputOverlay {
    pub title: String,
    value: String,
    /// When set, this is the commit-message overlay: Ctrl+S/Ctrl+N drive the
    /// signing / hook toggles (item 328) and the state shows as a badge.
    commit_toggles: Option<CommitToggles>,
}

/// What a key delivered to the input overlay meant.
#[derive(Debug, Clone, PartialEq)]
pub enum InputOutcome {
    Pending,
    Cancel,
    Submit(String),
}

impl InputOverlay {
    pub fn new(title: impl Into<String>, prefill: impl Into<String>) -> Self {
        InputOverlay {
            title: title.into(),
            value: prefill.into(),
            commit_toggles: None,
        }
    }

    /// The commit-message overlay: like [`new`], but Ctrl+S/Ctrl+N drive the
    /// signing / hook toggles (item 328).
    ///
    /// [`new`]: InputOverlay::new
    pub fn new_commit(title: impl Into<String>, prefill: impl Into<String>) -> Self {
        InputOverlay {
            title: title.into(),
            value: prefill.into(),
            commit_toggles: Some(CommitToggles::default()),
        }
    }

    pub fn value(&self) -> &str {
        &self.value
    }

    /// The current commit toggles, if this is the commit overlay.
    pub fn commit_toggles(&self) -> Option<CommitToggles> {
        self.commit_toggles
    }

    pub fn handle_key(&mut self, key: &KeyCode, mods: Modifiers) -> InputOutcome {
        if mods.contains(Modifiers::CTRL) {
            // Commit-overlay toggles (item 328) — consumed, overlay stays open.
            if let Some(t) = &mut self.commit_toggles {
                match key {
                    KeyCode::Char('n' | 'N') => {
                        t.no_verify = !t.no_verify;
                        return InputOutcome::Pending;
                    }
                    KeyCode::Char('s' | 'S') => {
                        t.cycle_sign();
                        return InputOutcome::Pending;
                    }
                    _ => {}
                }
            }
            return match key {
                KeyCode::Char('c' | 'C' | 'g' | 'G') => InputOutcome::Cancel,
                _ => InputOutcome::Pending,
            };
        }
        if mods.contains(Modifiers::ALT) || mods.contains(Modifiers::SUPER) {
            return InputOutcome::Pending;
        }
        if crate::input::is_escape_key(key) {
            return InputOutcome::Cancel;
        }
        match key {
            KeyCode::Enter => InputOutcome::Submit(self.value.clone()),
            KeyCode::Backspace => {
                self.value.pop();
                InputOutcome::Pending
            }
            KeyCode::Char(c) => {
                self.value.push(*c);
                InputOutcome::Pending
            }
            _ => InputOutcome::Pending,
        }
    }

    /// Paint as a one-row centered layer: `❯ value▏`. The commit overlay shows
    /// its signing/hook toggles in the badge (item 328).
    pub fn render(&self, surface: &mut Surface, screen: Rect) {
        let badge = match self.commit_toggles {
            Some(t) => t.badge(),
            None => " input ".into(),
        };
        let title_and_badge =
            thegn_core::ui_text::text_cells(&crate::chrome_text::chrome_safe_text(&self.title))
                + thegn_core::ui_text::text_cells(&badge)
                + 3;
        let spec = LayerSpec {
            title: crate::chrome_text::chrome_safe_text(&self.title).into_owned(),
            badge: Some(badge),
            cols: (thegn_core::ui_text::text_cells(&self.value) + 8)
                .max(title_and_badge)
                .max(40),
            rows: 1,
            anchor: Anchor::Center,
            ..LayerSpec::default()
        };
        let Some(inner) = open_layer(surface, screen, &spec) else {
            return;
        };
        seg::draw_line(
            surface,
            inner.x,
            inner.y,
            inner.cols,
            &Line::segs(vec![
                seg(Tok::Slot(S::Accent), "❯ ").bold(),
                seg(Tok::Slot(S::Text), self.value.clone()),
                crate::seg::caret(),
            ]),
            Tok::Slot(S::Panel),
        );
    }
}

/// A read-only cheatsheet of `(chord, description)` rows for the focused
/// view; every row resolves to `Dismiss`, so any pick just closes it.
pub fn keybinds_menu(view_label: &str, keys: &[(String, String)]) -> MenuOverlay {
    let items = keys
        .iter()
        .map(|(chord, desc)| item(None, desc.clone(), MenuChoice::Dismiss).note(chord.clone()))
        .collect();
    MenuOverlay::new(
        MenuKindTag::Keybinds,
        format!("keybinds — {view_label}"),
        items,
    )
}

#[cfg(test)]
mod dormant_menu_tests {
    use super::*;

    #[test]
    fn the_start_row_appears_only_with_a_command_and_shows_it() {
        let argv = vec!["colima".to_string(), "start".to_string()];
        let with = sandbox_dormant_menu("t", "b", "docker", Some(argv.as_slice()));
        let labels: Vec<_> = with.items.iter().map(|i| i.label.clone()).collect();
        assert!(
            labels.iter().any(|l| l.contains("start docker")),
            "{labels:?}"
        );
        assert!(
            with.items
                .iter()
                .any(|i| i.note.as_deref() == Some("colima start")),
            "the exact command must be visible before it is approved"
        );
        assert!(with.items.iter().any(|i| {
            i.choice
                == (MenuChoice::SandboxStartRuntime {
                    name: "docker".to_string(),
                    start_argv: Some(argv.clone()),
                })
        }));
        assert!(
            labels.iter().any(|l| l.contains("run on host")),
            "{labels:?}"
        );

        // Rootful podman: nothing we can run unattended, so no start row — the
        // modal must not offer an action it cannot take.
        let without = sandbox_dormant_menu("t", "b", "podman-rootful", None);
        let labels: Vec<_> = without.items.iter().map(|i| i.label.clone()).collect();
        assert!(!labels.iter().any(|l| l.starts_with("start")), "{labels:?}");
        assert!(
            labels.iter().any(|l| l.contains("run on host")),
            "{labels:?}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Modifiers = Modifiers::NONE;

    fn three() -> MenuOverlay {
        MenuOverlay::new(
            MenuKindTag::Confirm,
            "t",
            vec![
                item(Some('a'), "alpha", MenuChoice::Dismiss),
                item(Some('b'), "beta", MenuChoice::ConfirmUndo),
                item(Some('c'), "gamma", MenuChoice::ConfirmRedo),
            ],
        )
    }

    fn hotkeys(m: &MenuOverlay) -> Vec<char> {
        m.items()
            .iter()
            .filter_map(|i| i.key)
            .map(|c| c.to_ascii_lowercase())
            .collect()
    }

    fn zone_names(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("z{i}")).collect()
    }

    #[test]
    fn zone_pick_menu_lists_zones_without_hotkeys_and_none_only_when_zoned() {
        let names = vec!["alpha".to_string(), "beta-1".to_string()];
        let unzoned = zone_pick_menu(&names, None);
        let labels: Vec<&str> = unzoned.items().iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, ["alpha", "beta-1"]);
        assert!(hotkeys(&unzoned).is_empty(), "zone rows carry no hotkeys");
        assert_eq!(unzoned.selected(), 0);
        assert_eq!(
            unzoned.items()[1].choice,
            MenuChoice::Confirm {
                tag: "zone-pick",
                arg: "beta-1".into()
            }
        );

        let zoned = zone_pick_menu(&names, Some("beta-1"));
        let labels: Vec<&str> = zoned.items().iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, ["alpha", "beta-1", "(none)"]);
        assert_eq!(zoned.selected(), 1, "cursor starts on the current zone");
        assert_eq!(zoned.items()[1].note.as_deref(), Some("current"));
        assert_eq!(zoned.items()[0].note, None);
        assert_eq!(
            zoned.items()[2].choice,
            MenuChoice::Confirm {
                tag: "zone-pick",
                arg: ZONE_NONE_ARG.into()
            }
        );
    }

    #[test]
    fn zone_pick_menu_caps_rows_and_points_at_the_cli() {
        let names = zone_names(ZONE_PICK_CAP + 3);
        let m = zone_pick_menu(&names, None);
        assert_eq!(m.items().len(), ZONE_PICK_CAP + 1);
        let note = &m.items()[ZONE_PICK_CAP];
        assert_eq!(note.label, "+3 more: thegn zone assign");
        assert_eq!(note.choice, MenuChoice::Dismiss);

        let exact = zone_pick_menu(&zone_names(ZONE_PICK_CAP), None);
        assert_eq!(
            exact.items().len(),
            ZONE_PICK_CAP,
            "no note at exactly the cap"
        );
    }

    #[test]
    fn zone_pick_menu_skips_a_zone_named_like_the_none_sentinel() {
        let names = vec!["-".to_string(), "ok".to_string()];
        let m = zone_pick_menu(&names, None);
        let labels: Vec<&str> = m.items().iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, ["ok"]);
    }

    #[test]
    fn zone_assign_confirm_defaults_to_cancel_only_when_ceilings_may_widen() {
        let mut widen = zone_assign_confirm_menu("t", "b", "-".into(), true);
        assert_eq!(widen.items()[widen.selected()].choice, MenuChoice::Dismiss);
        assert_eq!(
            widen.handle_key(&KeyCode::Enter, NONE),
            MenuOutcome::Pick(MenuChoice::Dismiss),
            "Enter alone must not unassign or move"
        );

        let narrow = zone_assign_confirm_menu("t", "b", "z1".into(), false);
        assert_eq!(
            narrow.items()[narrow.selected()].choice,
            MenuChoice::Confirm {
                tag: "zone-assign",
                arg: "z1".into()
            }
        );
        assert!(!narrow.items()[0].danger);
    }

    #[test]
    fn sandbox_profile_menu_body_tracks_the_highlighted_choice() {
        let mut menu = sandbox_profile_menu(thegn_core::config::SandboxProfile::Hardened, false);
        assert_eq!(
            menu.body.as_deref(),
            Some(
                thegn_core::sandbox_pin::explain(thegn_core::config::SandboxProfile::Hardened)
                    .one_liner
            )
        );
        menu.handle_key(&KeyCode::DownArrow, NONE);
        assert_eq!(
            menu.body.as_deref(),
            Some(
                thegn_core::sandbox_pin::explain(thegn_core::config::SandboxProfile::Sealed)
                    .one_liner
            )
        );
    }

    #[test]
    fn reach_picker_lists_configured_reaches_and_picks() {
        use thegn_core::config::{ShareConfig, ShareProviderKind, ShareReach};
        let cfg = ShareConfig {
            public: ShareProviderKind::Frp,
            team: ShareProviderKind::Tailscale,
            peer: ShareProviderKind::Iroh,
            ..ShareConfig::default()
        };
        let mut m = reach_picker(&cfg);
        // One item per configured reach, in public/team/peer order with p/t/r keys.
        assert_eq!(hotkeys(&m), vec!['p', 't', 'r']);
        // The public item carries its provider as the note and is danger-styled.
        let public = &m.items()[0];
        assert_eq!(public.note.as_deref(), Some("frp"));
        assert!(public.danger, "public reach should be a caution");
        // Hotkey 't' picks the team reach.
        assert_eq!(
            m.handle_key(&KeyCode::Char('t'), NONE),
            MenuOutcome::Pick(MenuChoice::ShareReach(ShareReach::Team))
        );
    }

    #[test]
    fn reach_picker_omits_public_when_disallowed() {
        use thegn_core::config::{ShareConfig, ShareProviderKind};
        let cfg = ShareConfig {
            public: ShareProviderKind::Frp,
            peer: ShareProviderKind::Iroh,
            allow_public: false,
            ..ShareConfig::default()
        };
        let m = reach_picker(&cfg);
        // public dropped (guard), only peer remains.
        assert_eq!(hotkeys(&m), vec!['r']);
    }

    #[test]
    fn commit_overlay_toggles_cycle_signing_and_no_verify() {
        // Item 328: the commit overlay carries signing/hook toggles driven by
        // Ctrl+S / Ctrl+N; a plain input overlay has none.
        let mut ov = InputOverlay::new_commit("commit message", "");
        assert_eq!(ov.commit_toggles(), Some(CommitToggles::default()));

        // Ctrl+N toggles hooks; overlay stays open and the text is untouched.
        assert_eq!(
            ov.handle_key(&KeyCode::Char('n'), Modifiers::CTRL),
            InputOutcome::Pending
        );
        assert!(ov.commit_toggles().unwrap().no_verify);
        assert_eq!(ov.value(), "", "toggle key is not typed into the message");

        // Ctrl+S cycles signing: auto → on → off → auto.
        ov.handle_key(&KeyCode::Char('s'), Modifiers::CTRL);
        assert_eq!(ov.commit_toggles().unwrap().sign, Some(true));
        ov.handle_key(&KeyCode::Char('s'), Modifiers::CTRL);
        assert_eq!(ov.commit_toggles().unwrap().sign, Some(false));
        ov.handle_key(&KeyCode::Char('s'), Modifiers::CTRL);
        assert_eq!(ov.commit_toggles().unwrap().sign, None);

        // Ctrl+C still cancels.
        assert_eq!(
            ov.handle_key(&KeyCode::Char('c'), Modifiers::CTRL),
            InputOutcome::Cancel
        );

        // A plain overlay has no toggles and types normal chars.
        let mut plain = InputOverlay::new("x", "");
        assert!(plain.commit_toggles().is_none());
        plain.handle_key(&KeyCode::Char('a'), NONE);
        assert_eq!(plain.value(), "a");

        // Badge reflects state.
        assert!(
            CommitToggles {
                no_verify: true,
                sign: Some(false)
            }
            .badge()
            .contains("hooks:skip")
        );
        assert!(
            CommitToggles {
                no_verify: false,
                sign: Some(true)
            }
            .badge()
            .contains("sign:on")
        );
    }

    #[test]
    fn jk_and_arrows_move_and_clamp() {
        let mut m = three();
        assert_eq!(m.selected(), 0);
        assert_eq!(
            m.handle_key(&KeyCode::Char('k'), NONE),
            MenuOutcome::Pending
        );
        assert_eq!(m.selected(), 0, "k clamps at the top");
        m.handle_key(&KeyCode::Char('j'), NONE);
        m.handle_key(&KeyCode::DownArrow, NONE);
        assert_eq!(m.selected(), 2);
        assert_eq!(
            m.handle_key(&KeyCode::Char('j'), NONE),
            MenuOutcome::Pending
        );
        assert_eq!(m.selected(), 2, "j clamps at the bottom");
        m.handle_key(&KeyCode::UpArrow, NONE);
        assert_eq!(m.selected(), 1);
    }

    #[test]
    fn enter_picks_the_selected_item() {
        let mut m = three();
        m.handle_key(&KeyCode::Char('j'), NONE);
        assert_eq!(
            m.handle_key(&KeyCode::Enter, NONE),
            MenuOutcome::Pick(MenuChoice::ConfirmUndo)
        );
    }

    #[test]
    fn hotkey_picks_directly_and_case_insensitively() {
        let mut m = three();
        assert_eq!(
            m.handle_key(&KeyCode::Char('c'), NONE),
            MenuOutcome::Pick(MenuChoice::ConfirmRedo)
        );
        assert_eq!(
            m.handle_key(&KeyCode::Char('B'), NONE),
            MenuOutcome::Pick(MenuChoice::ConfirmUndo)
        );
    }

    #[test]
    fn esc_and_q_cancel() {
        let mut m = three();
        assert_eq!(m.handle_key(&KeyCode::Escape, NONE), MenuOutcome::Cancel);
        assert_eq!(
            m.handle_key(&KeyCode::Char('\x1b'), NONE),
            MenuOutcome::Cancel,
            "CSI-u/fixterms Esc decodes as a literal ESC char"
        );
        assert_eq!(m.handle_key(&KeyCode::Char('q'), NONE), MenuOutcome::Cancel);
    }

    #[test]
    fn ctrl_c_and_ctrl_g_cancel_menu() {
        let mut m = three();
        assert_eq!(
            m.handle_key(&KeyCode::Char('c'), Modifiers::CTRL),
            MenuOutcome::Cancel
        );
        assert_eq!(
            m.handle_key(&KeyCode::Char('G'), Modifiers::CTRL),
            MenuOutcome::Cancel
        );
    }

    #[test]
    fn unknown_keys_and_modified_keys_are_pending() {
        let mut m = three();
        assert_eq!(
            m.handle_key(&KeyCode::Char('z'), NONE),
            MenuOutcome::Pending
        );
        assert_eq!(m.handle_key(&KeyCode::Tab, NONE), MenuOutcome::Pending);
        assert_eq!(
            m.handle_key(&KeyCode::Char('a'), Modifiers::CTRL),
            MenuOutcome::Pending,
            "ctrl-chords pass through"
        );
    }

    #[test]
    fn enter_on_an_empty_menu_cancels() {
        let mut m = MenuOverlay::new(MenuKindTag::Confirm, "t", Vec::new());
        assert_eq!(m.handle_key(&KeyCode::Enter, NONE), MenuOutcome::Cancel);
        assert_eq!(
            m.handle_key(&KeyCode::Char('j'), NONE),
            MenuOutcome::Pending
        );
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "duplicate menu hotkey")]
    fn duplicate_hotkeys_debug_assert() {
        let _ = MenuOverlay::new(
            // best-effort: test (should_panic): the constructor is expected to panic on the duplicate hotkey
            MenuKindTag::Confirm,
            "t",
            vec![
                item(Some('a'), "one", MenuChoice::Dismiss),
                item(Some('A'), "two", MenuChoice::Dismiss),
            ],
        );
    }

    #[test]
    fn every_constructor_has_unique_unreserved_hotkeys() {
        let menus = vec![
            rebase_menu(true),
            rebase_menu(false),
            reset_menu("deadbeef", "deadbee"),
            patch_menu(),
            diff_menu("main"),
            bisect_menu(true),
            bisect_menu(false),
            branch_menu("feature", false),
            branch_menu("main", true),
            branch_actions_menu("feature", false),
            branch_actions_menu("main", true),
            undo_confirm_menu("undo: commit?", false),
            undo_confirm_menu("redo: commit?", true),
            output_menu("output", "line one\nline two"),
            merge_conflict_menu(),
            cherry_conflict_menu(),
            custom_commands_menu(&[('t', "run tests".into()), ('z', "fmt".into())]),
            keybinds_menu("commits", &[("C-p".into(), "build patch".into())]),
            confirm_menu(
                "discard?",
                "discards file.rs",
                "discard",
                "file.rs".into(),
                true,
            ),
            delete_worktree_menu(2, "a, b"),
            delete_remote_worktree_menu(1, "a", "Vercel sandbox sandbox-test", false, true),
            delete_remote_worktree_menu_dirty(1, "a", "SSH example.test:/workspace/a", true, false),
            close_or_delete_remote_menu(1, "a", "Vercel sandbox sandbox-test", false, true),
            close_or_delete_remote_menu_dirty(1, "a", "SSH example.test:/workspace/a", true, false),
            close_or_delete_unverified_menu(1, "a"),
            delete_unverified_worktree_menu(1, "a"),
            delete_worktree_menu_dirty(2, "a, b"),
            delete_workspace_menu("myrepo"),
        ];
        for m in &menus {
            assert!(!m.items().is_empty(), "{:?} menu is empty", m.tag);
            let keys = hotkeys(m);
            let mut dedup = keys.clone();
            dedup.sort_unstable();
            dedup.dedup();
            assert_eq!(keys.len(), dedup.len(), "{:?} has duplicate hotkeys", m.tag);
            for k in &keys {
                assert!(
                    !RESERVED.contains(k),
                    "{:?} hands out reserved {k:?}",
                    m.tag
                );
            }
        }
    }

    #[test]
    fn unverified_dormant_worktree_menu_has_no_destructive_choice() {
        let menu = close_or_delete_unverified_menu(1, "app/dormant");
        assert_eq!(menu.items()[0].choice, MenuChoice::ConfirmCloseWorktrees);
        assert!(
            menu.items()
                .iter()
                .all(|item| !matches!(&item.choice, MenuChoice::ConfirmDeleteWorktrees { .. }))
        );
        assert_eq!(menu.items()[1].choice, MenuChoice::Dismiss);
        assert!(
            menu.body()
                .unwrap()
                .contains("refresh placement and pull-back status")
        );
    }

    #[test]
    fn delete_workspace_menu_defaults_to_keep_files() {
        let m = delete_workspace_menu("myrepo");
        // The pre-selected item is the SAFE "remove — keep all files"
        // (matching VS Code's remove-folder-from-workspace, which never
        // touches disk); deleting from disk is the explicit danger arm.
        assert_eq!(m.selected(), 0);
        assert_eq!(
            m.items()[0].choice,
            MenuChoice::ConfirmDeleteWorkspace { keep_files: true }
        );
        assert!(!m.items()[0].danger, "the default row is the safe one");
        assert_eq!(
            m.items()[1].choice,
            MenuChoice::ConfirmDeleteWorkspace { keep_files: false }
        );
        assert!(m.items()[1].danger, "delete-from-disk row is danger-marked");
        assert_eq!(m.items()[2].choice, MenuChoice::Dismiss);
        assert_eq!(hotkeys(&m), vec!['f', 'y', 'n']);
    }

    #[test]
    fn close_or_delete_menu_labels_say_branch_is_kept() {
        let menu = close_or_delete_menu(1, "x");
        let delete = &menu.items()[1];

        assert!(delete.label.contains("branch kept"));
        assert!(!delete.label.contains("delete branch"));
        assert_eq!(
            delete.choice,
            MenuChoice::ConfirmDeleteWorktrees {
                keep_files: false,
                force: false,
            }
        );
    }

    #[test]
    fn delete_worktree_menu_dirty_defaults_to_cancel_and_reuses_choices() {
        let mut m = delete_worktree_menu_dirty(2, "alpha, beta");
        // The SAFE option (cancel) is pre-selected on a dirty tree — a
        // destructive delete of unsaved work is never a single-Enter mistake.
        assert_eq!(m.selected(), 3);
        // Same hotkeys + same choice types as the clean menu, so the loop's
        // Pick handler is reused untouched.
        assert_eq!(hotkeys(&m), vec!['y', 'a', 'f', 'n']);
        assert_eq!(
            m.items()[0].choice,
            MenuChoice::ConfirmDeleteWorktrees {
                keep_files: false,
                force: false,
            }
        );
        assert!(
            m.items()[0].danger,
            "delete-from-disk row stays danger-marked"
        );
        assert_eq!(
            m.items()[1].choice,
            MenuChoice::ConfirmDeleteWorktrees {
                keep_files: false,
                force: true,
            }
        );
        assert!(m.items()[1].danger, "force row stays danger-marked");
        assert_eq!(
            m.items()[2].choice,
            MenuChoice::ConfirmDeleteWorktrees {
                keep_files: true,
                force: false,
            }
        );
        assert!(!m.items()[2].danger, "keep-files row is not danger");
        assert_eq!(m.items()[3].choice, MenuChoice::Dismiss);
        // Hotkey 'y' picks the destructive delete; 'n' dismisses.
        assert_eq!(
            m.handle_key(&KeyCode::Char('y'), NONE),
            MenuOutcome::Pick(MenuChoice::ConfirmDeleteWorktrees {
                keep_files: false,
                force: false,
            })
        );
        assert_eq!(
            delete_worktree_menu_dirty(1, "x").handle_key(&KeyCode::Char('n'), NONE),
            MenuOutcome::Pick(MenuChoice::Dismiss)
        );
    }

    #[test]
    fn delete_worktree_menu_preselects_keep_files() {
        let mut menu = delete_worktree_menu(1, "x");
        // The non-destructive arm is the pre-selected default, so Enter alone
        // never deletes a clean worktree's files.
        assert_eq!(menu.selected(), 2);
        assert_eq!(
            menu.items()[2].choice,
            MenuChoice::ConfirmDeleteWorktrees {
                keep_files: true,
                force: false,
            }
        );
        assert!(!menu.items()[2].danger, "keep-files row is not danger");
        assert_eq!(
            menu.handle_key(&KeyCode::Enter, NONE),
            MenuOutcome::Pick(MenuChoice::ConfirmDeleteWorktrees {
                keep_files: true,
                force: false,
            })
        );
    }

    #[test]
    fn delete_worktree_menu_says_branch_is_kept() {
        let menu = delete_worktree_menu(1, "feat-x");
        let delete = &menu.items()[0];
        assert!(delete.label.contains("branch kept"));
        assert!(!delete.label.contains("delete from disk"));
        let body = menu.body.clone().unwrap_or_default();
        assert!(
            body.contains("the branch and its commits are kept") && body.contains("feat-x"),
            "body names the kept branch: {body:?}"
        );
    }

    #[test]
    fn remote_delete_dialog_render_names_vercel_sandbox_and_pullback() {
        let menu =
            delete_remote_worktree_menu(1, "app/feature", "Vercel sandbox sandbox-42", false, true);
        let mut surface = Surface::new(110, 24);
        menu.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 110,
                rows: 24,
            },
        );
        let rendered = surface.screen_chars_to_string();
        assert!(
            rendered.contains("Vercel sandbox sandbox-42"),
            "{rendered:?}"
        );
        assert!(rendered.contains("pull back commits, then destroy sandbox"));
        assert!(rendered.contains("keep sandbox running (cancel delete)"));
        assert_eq!(
            menu.items()[0].choice,
            MenuChoice::ConfirmDeleteWorktrees {
                keep_files: false,
                force: false,
            }
        );
        assert_eq!(menu.items()[2].choice, MenuChoice::Dismiss);
    }

    #[test]
    fn remote_delete_dialog_render_names_ssh_host_and_path() {
        let menu = delete_remote_worktree_menu(
            1,
            "app/feature",
            "SSH example.test:/workspace/app-feature",
            false,
            false,
        );
        let mut surface = Surface::new(110, 24);
        menu.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 110,
                rows: 24,
            },
        );
        let rendered = surface.screen_chars_to_string();
        assert!(
            rendered.contains("SSH example.test:/workspace/app-feature"),
            "{rendered:?}"
        );
        assert!(rendered.contains("delete remote checkout and sandbox"));
        assert!(rendered.contains("keep sandbox running (cancel delete)"));
    }

    #[test]
    fn remote_delete_dialog_warns_about_unpulled_sandbox_commits() {
        let menu =
            delete_remote_worktree_menu(1, "app/feature", "Vercel sandbox sandbox-42", true, true);
        let mut surface = Surface::new(200, 24);
        menu.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 200,
                rows: 24,
            },
        );
        let rendered = surface.screen_chars_to_string();
        assert!(
            rendered.contains("WARNING: sandbox commits have not been pulled back"),
            "{rendered:?}"
        );
    }

    /// The unpulled-commits warning must survive an 80-column terminal: it
    /// used to trail names and placement on one body row and was clipped,
    /// leaving "skip pull-back; destroy sandbox" with no visible warning.
    #[test]
    fn remote_delete_unpulled_warning_is_visible_on_a_narrow_terminal() {
        let names = "app/feature-one, app/feature-two";
        let placement = "Vercel sandbox sandbox-42, Vercel sandbox sandbox-43";
        let menus = [
            delete_remote_worktree_menu(2, names, placement, true, true),
            delete_remote_worktree_menu_dirty(2, names, placement, true, true),
            close_or_delete_remote_menu(2, names, placement, true, true),
            close_or_delete_remote_menu_dirty(2, names, placement, true, true),
        ];
        for menu in menus {
            let mut surface = Surface::new(80, 24);
            menu.render(
                &mut surface,
                Rect {
                    x: 0,
                    y: 0,
                    cols: 80,
                    rows: 24,
                },
            );
            let rendered = surface.screen_chars_to_string();
            assert!(
                rendered.contains(UNPULLED_WARNING),
                "{}: warning clipped: {rendered}",
                menu.title
            );
            assert_eq!(menu.body(), Some(UNPULLED_WARNING));
            assert!(
                menu.body_lines()
                    .iter()
                    .any(|line| line.contains("sandbox-42")),
                "placement details kept: {:?}",
                menu.body_lines()
            );
        }
        let pulled = close_or_delete_remote_menu(2, names, placement, false, true);
        assert!(!pulled.body().unwrap_or_default().contains("WARNING"));
        assert!(pulled.body_lines().is_empty());
    }

    #[test]
    fn remote_delete_short_terminal_keeps_warning_and_target_details_visible() {
        let menus = [
            delete_remote_worktree_menu(1, "app/x", "Vercel sandbox sb-1", true, true),
            delete_remote_worktree_menu_dirty(1, "app/x", "Vercel sandbox sb-1", true, true),
            close_or_delete_remote_menu(1, "app/x", "Vercel sandbox sb-1", true, true),
            close_or_delete_remote_menu_dirty(1, "app/x", "Vercel sandbox sb-1", true, true),
        ];
        for menu in menus {
            let mut surface = Surface::new(160, 8);
            menu.render(
                &mut surface,
                Rect {
                    x: 0,
                    y: 0,
                    cols: 160,
                    rows: 8,
                },
            );
            let rendered = surface.screen_chars_to_string();
            assert!(rendered.contains(UNPULLED_WARNING), "{rendered:?}");
            assert!(rendered.contains("app/x"), "{rendered:?}");
            assert!(rendered.contains("Vercel sandbox sb-1"), "{rendered:?}");
            if menu.title.contains("UNCOMMITTED") {
                assert!(
                    rendered.contains("uncommitted work will be LOST"),
                    "{rendered:?}"
                );
            }
        }
    }

    /// Bidi/format controls measure zero cells raw but paint as one
    /// replacement cell each; sizing by the raw text clipped the worktree
    /// names that followed them out of a delete confirmation.
    #[test]
    fn content_cols_measures_sanitized_text_so_controls_cannot_clip_names() {
        let names = format!("{}, victim-tail", "\u{202e}".repeat(60));
        let menu = close_or_delete_menu(2, &names);
        let mut surface = Surface::new(120, 24);
        menu.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 120,
                rows: 24,
            },
        );
        let rendered = surface.screen_chars_to_string();
        assert!(rendered.contains("victim-tail"), "name clipped: {rendered}");
        assert!(!rendered.contains('\u{202e}'), "{rendered:?}");
    }

    #[test]
    fn rebase_menu_gates_continue_and_skip_on_conflict() {
        assert_eq!(hotkeys(&rebase_menu(true)), vec!['c', 's', 'a']);
        assert_eq!(hotkeys(&rebase_menu(false)), vec!['a']);
    }

    #[test]
    fn reset_menu_carries_sha_and_marks_danger() {
        let m = reset_menu("deadbeef", "deadbee");
        assert_eq!(hotkeys(&m), vec!['s', 'm', 'h', 'n']);
        assert_eq!(
            m.items()[0].choice,
            MenuChoice::ResetSoft("deadbeef".into())
        );
        assert_eq!(
            m.items()[1].choice,
            MenuChoice::ResetMixed("deadbeef".into())
        );
        assert_eq!(
            m.items()[2].choice,
            MenuChoice::ResetHard("deadbeef".into())
        );
        assert_eq!(m.items()[3].choice, MenuChoice::Nuke);
        let danger: Vec<bool> = m.items().iter().map(|i| i.danger).collect();
        assert_eq!(danger, vec![false, false, true, true]);
        assert_eq!(m.items()[0].note.as_deref(), Some("to deadbee"));
    }

    #[test]
    fn patch_and_diff_menus_have_expected_hotkeys() {
        assert_eq!(hotkeys(&patch_menu()), vec!['a', 'r', 'i', 'c', 'd', 'x']);
        let d = diff_menu("main");
        assert_eq!(hotkeys(&d), vec!['x']);
        assert_eq!(d.items()[0].note.as_deref(), Some("vs main"));
    }

    #[test]
    fn bisect_menu_swaps_start_for_marks_when_active() {
        assert_eq!(hotkeys(&bisect_menu(false)), vec!['s']);
        assert_eq!(hotkeys(&bisect_menu(true)), vec!['g', 'b', 's', 'r']);
        assert_eq!(
            bisect_menu(false).items()[0].choice,
            MenuChoice::BisectStart
        );
    }

    #[test]
    fn branch_menu_skips_delete_on_head_and_flags_danger() {
        let m = branch_menu("feature", false);
        assert_eq!(hotkeys(&m), vec!['d', 'x', 'u', 'r']);
        assert!(m.items()[0].danger, "delete is danger");
        assert!(m.items()[1].danger, "force delete is danger");
        // 'd' is the SAFE delete — `git branch -d`, which refuses an unmerged
        // branch. It used to carry a note claiming it forced, which was the
        // opposite of what it did.
        assert_eq!(
            m.items()[0].choice,
            MenuChoice::BranchDelete {
                name: "feature".into(),
                force: false,
            }
        );
        // 'x' is the explicit force. Separate from 'd' because this path has no
        // confirm step, so escalating silently would discard unmerged commits
        // on one keystroke.
        assert_eq!(
            m.items()[1].choice,
            MenuChoice::BranchDelete {
                name: "feature".into(),
                force: true,
            }
        );
        assert!(
            m.items()
                .iter()
                .any(|item| { item.choice == MenuChoice::BranchSetUpstream("feature".into()) })
        );
        let head = branch_menu("main", true);
        assert_eq!(hotkeys(&head), vec!['f', 'p', 'l', 'u', 'r']);
        assert!(
            head.items()
                .iter()
                .any(|item| item.choice == MenuChoice::BranchForcePush && item.danger)
        );
    }

    #[test]
    fn sibling_held_branch_menu_omits_delete_but_keeps_merge() {
        let held = branch_actions_menu_held("feature", false, true);
        assert!(
            !held
                .items()
                .iter()
                .any(|item| matches!(&item.choice, MenuChoice::BranchDelete { .. }))
        );
        assert!(
            held.items()
                .iter()
                .any(|item| matches!(&item.choice, MenuChoice::BranchMerge(_))),
            "merging a sibling-held branch is valid git"
        );
        let free = branch_actions_menu_held("feature", false, false);
        assert!(
            free.items()
                .iter()
                .any(|item| matches!(&item.choice, MenuChoice::BranchDelete { .. }))
        );
        let current = branch_actions_menu_held("main", true, false);
        assert!(!current.items().iter().any(|item| matches!(
            &item.choice,
            MenuChoice::BranchDelete { .. } | MenuChoice::BranchMerge(_)
        )));
    }

    #[test]
    fn conflict_menus_continue_and_abort() {
        let m = merge_conflict_menu();
        assert_eq!(hotkeys(&m), vec!['c', 'a']);
        assert_eq!(m.items()[1].choice, MenuChoice::MergeAbort);
        let c = cherry_conflict_menu();
        assert_eq!(hotkeys(&c), vec!['c', 's', 'a']);
        assert_eq!(c.items()[0].choice, MenuChoice::CherryContinue);
    }

    #[test]
    fn custom_commands_menu_indexes_the_config_list() {
        let m = custom_commands_menu(&[('t', "run tests".into()), ('z', "fmt".into())]);
        assert_eq!(hotkeys(&m), vec!['t', 'z']);
        assert_eq!(m.items()[0].choice, MenuChoice::CustomCommand(0));
        assert_eq!(m.items()[1].choice, MenuChoice::CustomCommand(1));
        assert_eq!(m.items()[1].label, "fmt");
    }

    /// A `[[git_commands]]` key of j/k/q (any case) is user config, not a
    /// constructor bug: it must not panic the debug-build reserved-key assert,
    /// and j/k/q must keep navigating/cancelling while the row stays pickable.
    #[test]
    fn custom_commands_menu_drops_reserved_config_hotkeys() {
        let mut m = custom_commands_menu(&[
            ('j', "jest".into()),
            ('J', "jump".into()),
            ('K', "kill".into()),
            ('q', "quick".into()),
            ('t', "test".into()),
        ]);
        assert_eq!(hotkeys(&m), vec!['t']);
        assert_eq!(m.items().len(), 5);
        assert_eq!(
            m.handle_key(&KeyCode::Char('J'), NONE),
            MenuOutcome::Pending,
            "uppercase reserved navigation key must not run a configured command"
        );
        assert_eq!(m.selected(), 0);
        assert_eq!(
            m.handle_key(&KeyCode::Char('j'), NONE),
            MenuOutcome::Pending
        );
        assert_eq!(m.selected(), 1);
        assert_eq!(
            m.handle_key(&KeyCode::Enter, NONE),
            MenuOutcome::Pick(MenuChoice::CustomCommand(1))
        );
        assert_eq!(m.handle_key(&KeyCode::Char('q'), NONE), MenuOutcome::Cancel);
    }

    /// A list taller than the layer scrolls so the selected row is painted:
    /// before, rows past the layer height were never drawn, so j walked the
    /// cursor onto invisible rows and Enter picked an unseen item.
    #[test]
    fn render_scrolls_to_keep_the_selected_row_visible() {
        let names: Vec<String> = (0..20).map(|n| format!("zone-{n:02}")).collect();
        let mut m = zone_pick_menu(&names, None);
        for _ in 0..19 {
            m.handle_key(&KeyCode::Char('j'), NONE);
        }
        assert_eq!(m.selected(), 19);
        let mut surface = Surface::new(60, 10);
        m.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 60,
                rows: 10,
            },
        );
        let rendered = surface.screen_chars_to_string();
        assert!(rendered.contains("❯ zone-19"), "{rendered}");
        assert!(!rendered.contains("zone-00"), "{rendered}");
    }

    /// Wide (CJK/emoji) labels are sized by terminal cells, not chars, so the
    /// menu is wide enough to show the whole label next to its note.
    #[test]
    fn content_cols_counts_wide_label_cells() {
        let m = branch_menu("功能分支功能分支", false);
        let row = m
            .items()
            .iter()
            .map(|it| {
                2 + it.key.map_or(0, |key| {
                    thegn_core::ui_text::text_cells(&format!(" {key} ")) + 1
                }) + thegn_core::ui_text::text_cells(&it.label)
                    + it.note.as_ref().map_or(0, |n| 2 + n.chars().count())
            })
            .max()
            .unwrap();
        assert!(m.content_cols() >= row, "{} < {row}", m.content_cols());
    }

    #[test]
    fn custom_command_wide_hotkey_keeps_the_full_rendered_label() {
        let label = "1234567890123456789";
        let menu = custom_commands_menu(&[('界', label.into())]);
        let mut surface = Surface::new(60, 12);
        menu.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 60,
                rows: 12,
            },
        );
        let rendered = surface.screen_chars_to_string();
        assert!(
            rendered.contains(" 界 "),
            "wide hotkey chip missing: {rendered:?}"
        );
        assert!(rendered.contains(label), "label was clipped: {rendered:?}");
    }

    #[test]
    fn menu_render_keeps_title_clear_of_badge_and_sanitizes_newlines() {
        let title = "012345678901234567890123456789012345";
        let mut menu = custom_commands_menu(&[]);
        menu.title = title.into();
        let mut surface = Surface::new(80, 12);
        menu.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 12,
            },
        );
        let rendered = surface.screen_chars_to_string();
        assert!(
            rendered.contains(title),
            "title was covered by badge: {rendered:?}"
        );
        assert!(rendered.contains("menu"), "badge missing: {rendered:?}");

        menu.title = "bad\nline".into();
        let mut surface = Surface::new(50, 12);
        menu.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 50,
                rows: 12,
            },
        );
        let rendered = surface.screen_chars_to_string();
        assert!(
            rendered.contains("bad�line"),
            "title not sanitized: {rendered:?}"
        );
    }

    #[test]
    fn custom_commands_menu_keeps_reserved_key_rows_enter_selectable() {
        let mut m = custom_commands_menu(&[('J', "safe command".into())]);
        assert_eq!(m.items()[0].key, None);
        assert_eq!(m.items()[0].label, "safe command");
        assert_eq!(
            m.handle_key(&KeyCode::Enter, NONE),
            MenuOutcome::Pick(MenuChoice::CustomCommand(0))
        );
    }

    #[test]
    fn keybinds_menu_is_a_dismiss_only_cheatsheet() {
        let m = keybinds_menu(
            "commits",
            &[
                ("C-p".into(), "build patch".into()),
                ("W".into(), "diff mode".into()),
            ],
        );
        assert_eq!(m.tag, MenuKindTag::Keybinds);
        assert!(m.title.contains("commits"));
        assert!(!m.items().is_empty());
        for it in m.items() {
            assert_eq!(it.choice, MenuChoice::Dismiss);
            assert!(it.key.is_none());
            assert!(it.note.is_some(), "chord shown as the note");
        }
    }

    #[test]
    fn branch_actions_menu_extends_branch_menu_with_create_and_merge() {
        let m = branch_actions_menu("feature", false);
        // 'x' is the force delete, added beside the plain 'd'. The two are
        // separate items on purpose: 'd' is `git branch -d` and refuses an
        // unmerged branch, and this path has no confirm step, so forcing has to
        // be the user's explicit choice rather than a silent escalation.
        assert_eq!(hotkeys(&m), vec!['d', 'x', 'u', 'r', 'n', 'g', 'm']);
        assert!(m.items().iter().all(|item| !matches!(
            &item.choice,
            MenuChoice::BranchForcePush | MenuChoice::BranchPush | MenuChoice::BranchPull
        )));
        assert_eq!(
            m.items().last().unwrap().choice,
            MenuChoice::BranchMerge("feature".into())
        );
        let head = branch_actions_menu("main", true);
        assert_eq!(hotkeys(&head), vec!['f', 'p', 'l', 'u', 'r', 'n', 'g']);
        assert!(
            head.items()
                .iter()
                .any(|item| item.choice == MenuChoice::BranchForcePush)
        );
        assert!(
            head.items()
                .iter()
                .any(|item| item.choice == MenuChoice::BranchPush)
        );
        assert!(
            head.items()
                .iter()
                .any(|item| item.choice == MenuChoice::BranchPull)
        );
        assert_eq!(head.items().last().unwrap().choice, MenuChoice::BranchFetch);
    }

    #[test]
    fn undo_confirm_menu_carries_the_plan_polarity() {
        let mut u = undo_confirm_menu("undo: commit?", false);
        assert_eq!(u.tag, MenuKindTag::UndoConfirm);
        assert_eq!(
            u.handle_key(&KeyCode::Char('y'), NONE),
            MenuOutcome::Pick(MenuChoice::ConfirmUndo)
        );
        let mut r = undo_confirm_menu("redo?", true);
        assert_eq!(r.tag, MenuKindTag::RedoConfirm);
        assert_eq!(
            r.handle_key(&KeyCode::Enter, NONE),
            MenuOutcome::Pick(MenuChoice::ConfirmRedo)
        );
    }

    #[test]
    fn output_menu_is_dismiss_only_and_truncates() {
        let m = output_menu("output", "a\nb");
        assert_eq!(m.items().len(), 2);
        assert!(m.items().iter().all(|i| i.choice == MenuChoice::Dismiss));
        let long: String = (0..50).map(|i| format!("l{i}\n")).collect();
        let m = output_menu("output", &long);
        assert_eq!(m.items().len(), 31);
        assert!(m.items().last().unwrap().label.contains("+20 more"));
        let empty = output_menu("output", "");
        assert_eq!(empty.items().len(), 1);
        assert!(empty.items()[0].label.contains("no output"));
    }

    #[test]
    fn output_menu_huge_lines_keep_text_but_bound_per_frame_work() {
        // A captured popup can hold up to 1 MiB on one line (minified JSON):
        // the row keeps its full text, while sizing and painting only look at
        // a screen-wide prefix.
        let huge = "é".repeat(1 << 19);
        let m = output_menu("output", &format!("{huge}\nshort"));
        assert_eq!(m.items().len(), 2);
        assert_eq!(m.items()[0].label, huge);
        assert_eq!(m.items()[1].label, "short");
        assert!(m.content_cols_for(80) <= 80 + 8);
        assert_eq!(cells_capped(&huge, 80), 80);
        assert_eq!(fit_prefix(&huge, 80).chars().count(), 80);
        assert_eq!(cells_capped("abc", 80), 3);
        assert_eq!(fit_prefix("abc", 80), "abc");
        // A wide char straddling the edge is left out, not split.
        assert_eq!(fit_prefix("a界", 2), "a");
    }

    #[test]
    fn output_menu_renders_suffix_after_zero_width_marks() {
        let line = format!("{}FAILED", "e\u{301}".repeat(256));
        let m = output_menu("output", &line);
        let mut surface = Surface::new(300, 10);
        m.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 300,
                rows: 10,
            },
        );
        assert!(surface.screen_chars_to_string().contains("FAILED"));
    }

    #[test]
    fn output_menu_wide_screen_shows_long_row_and_grows_on_resize() {
        let line = format!("{}ENDMARK", "x".repeat(600));
        let m = output_menu("output", &line);
        let draw = |cols: usize| {
            let mut surface = Surface::new(cols, 10);
            m.render(
                &mut surface,
                Rect {
                    x: 0,
                    y: 0,
                    cols,
                    rows: 10,
                },
            );
            surface.screen_chars_to_string()
        };
        assert!(!draw(100).contains("ENDMARK"));
        assert!(draw(700).contains("ENDMARK"));
    }

    #[test]
    fn input_overlay_edits_submits_and_cancels() {
        let mut i = InputOverlay::new("commit message", "fix");
        assert_eq!(i.value(), "fix");
        assert_eq!(
            i.handle_key(&KeyCode::Char('!'), NONE),
            InputOutcome::Pending
        );
        assert_eq!(i.value(), "fix!");
        i.handle_key(&KeyCode::Backspace, NONE);
        assert_eq!(i.value(), "fix");
        assert_eq!(
            i.handle_key(&KeyCode::Enter, NONE),
            InputOutcome::Submit("fix".into())
        );
        assert_eq!(i.handle_key(&KeyCode::Escape, NONE), InputOutcome::Cancel);
        assert_eq!(
            i.handle_key(&KeyCode::Char('c'), Modifiers::CTRL),
            InputOutcome::Cancel
        );
        assert_eq!(
            i.handle_key(&KeyCode::Char('\x1b'), NONE),
            InputOutcome::Cancel,
            "CSI-u/fixterms Esc must cancel, not edit the text"
        );
        assert_eq!(i.value(), "fix");
        // Other ctrl-chords pass through without editing.
        assert_eq!(
            i.handle_key(&KeyCode::Char('x'), Modifiers::CTRL),
            InputOutcome::Pending
        );
        assert_eq!(i.value(), "fix");
    }

    #[test]
    fn input_overlay_renders_title_badge_and_value() {
        let i = InputOverlay::new("stash message", "wip stuff");
        let mut s = Surface::new(80, 24);
        i.render(
            &mut s,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
        );
        let text = s.screen_chars_to_string();
        assert!(text.contains("stash message"), "{text:?}");
        assert!(text.contains("input"), "badge drawn");
        assert!(text.contains("wip stuff"), "value drawn");
        assert!(text.contains('❯'), "prompt marker drawn");
        // Tiny screens refuse without panicking.
        let mut tiny = Surface::new(6, 3);
        i.render(
            &mut tiny,
            Rect {
                x: 0,
                y: 0,
                cols: 6,
                rows: 3,
            },
        );
    }

    #[test]
    fn input_overlay_sizes_wide_value_and_keeps_caret_visible() {
        let value = "界".repeat(20);
        let input = InputOverlay::new("commit message", value.clone());
        let mut surface = Surface::new(80, 12);
        input.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 12,
            },
        );
        let rendered = surface.screen_chars_to_string();
        assert!(
            rendered.contains(value.as_str()),
            "wide value was clipped: {rendered:?}"
        );
        assert!(rendered.contains('▏'), "caret was clipped: {rendered:?}");
    }

    #[test]
    fn short_confirmation_screen_keeps_confirm_and_cancel_visible() {
        let menu = confirm_menu_default_cancel(
            "Unfamiliar account?",
            "Target worktree",
            "test-confirm",
            "payload".into(),
        )
        .with_body_lines(vec![
            "Path: /repo/branch".into(),
            "Tracker account: home".into(),
            "Warning: team AGE is unfamiliar".into(),
            "Extra context line".into(),
        ]);
        let mut surface = Surface::new(50, 7);
        menu.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 50,
                rows: 7,
            },
        );
        let rendered = surface.screen_chars_to_string();
        assert!(rendered.contains("confirm"), "{rendered:?}");
        assert!(rendered.contains("cancel"), "{rendered:?}");
    }

    #[test]
    fn confirm_menu_yields_tagged_confirm_or_dismiss() {
        let mut m = confirm_menu(
            "discard?",
            "discards file.rs",
            "discard",
            "file.rs".into(),
            true,
        );
        assert_eq!(m.tag, MenuKindTag::Confirm);
        assert!(m.items()[0].danger, "danger yes row");
        assert_eq!(
            m.handle_key(&KeyCode::Char('y'), NONE),
            MenuOutcome::Pick(MenuChoice::Confirm {
                tag: "discard",
                arg: "file.rs".into(),
            })
        );
        assert_eq!(
            m.handle_key(&KeyCode::Char('n'), NONE),
            MenuOutcome::Pick(MenuChoice::Dismiss)
        );
    }

    #[test]
    fn live_usage_consent_is_readable_on_narrow_terminal_and_enter_cancels() {
        let mut menu =
            confirm_menu_default_cancel("Live usage consent", "", "usage-network", String::new())
                .with_body_lines([
                    "Claude token goes to api.anthropic.com.".into(),
                    "Antigravity token goes to Google's quota API.".into(),
                    "Codex app-server queries OpenAI for quota.".into(),
                    "Requests run once per usage poll (60s minimum).".into(),
                    "Claude OAuth is intended for native apps;".into(),
                    "third-party token routing is unsupported.".into(),
                ]);
        assert_eq!(menu.selected(), 1);
        assert_eq!(
            menu.handle_key(&KeyCode::Enter, NONE),
            MenuOutcome::Pick(MenuChoice::Dismiss)
        );

        let mut menu =
            confirm_menu_default_cancel("Live usage consent", "", "usage-network", String::new())
                .with_body_lines([
                    "Claude token goes to api.anthropic.com.".into(),
                    "Antigravity token goes to Google's quota API.".into(),
                    "Codex app-server queries OpenAI for quota.".into(),
                    "Requests run once per usage poll (60s minimum).".into(),
                    "Claude OAuth is intended for native apps;".into(),
                    "third-party token routing is unsupported.".into(),
                ]);
        let mut surface = Surface::new(52, 12);
        menu.render(
            &mut surface,
            Rect {
                x: 0,
                y: 0,
                cols: 52,
                rows: 12,
            },
        );
        let rendered = surface.screen_chars_to_string();
        assert!(rendered.contains("api.anthropic.com"), "{rendered:?}");
        assert!(rendered.contains("OpenAI for quota"), "{rendered:?}");
        assert!(rendered.contains("60s minimum"), "{rendered:?}");
        assert!(rendered.contains("third-party token"), "{rendered:?}");
        assert_eq!(
            menu.handle_key(&KeyCode::Char('n'), NONE),
            MenuOutcome::Pick(MenuChoice::Dismiss)
        );
    }

    #[test]
    fn host_actions_menu_gates_remove_on_db_hosts() {
        // A config host offers p/r/c/x but not remove.
        let cfg_host = host_actions_menu("build-box", "host:build-box", false);
        let tags: Vec<&str> = cfg_host
            .items()
            .iter()
            .filter_map(|i| match &i.choice {
                MenuChoice::Confirm { tag, .. } => Some(*tag),
                _ => None,
            })
            .collect();
        assert_eq!(
            tags,
            vec!["host-provision", "host-reprobe", "host-grant", "host-rm"]
        );

        // A DB-added host adds the removal item, carrying the host id.
        let db_host = host_actions_menu("laptop", "host:laptop", true);
        let remove = db_host
            .items()
            .iter()
            .find(|i| {
                matches!(
                    &i.choice,
                    MenuChoice::Confirm {
                        tag: "host-remove",
                        ..
                    }
                )
            })
            .expect("db host offers remove");
        assert!(remove.danger, "remove is destructive");
        assert_eq!(
            remove.choice,
            MenuChoice::Confirm {
                tag: "host-remove",
                arg: "host:laptop".into(),
            }
        );
    }

    #[test]
    fn keymap_preset_menu_offers_three_presets() {
        // Construction asserts hotkeys don't collide / hit reserved j/k/q.
        let mut m = keymap_preset_menu();
        assert_eq!(m.tag, MenuKindTag::KeymapPicker);
        assert_eq!(m.items().len(), 3);
        assert_eq!(
            m.handle_key(&KeyCode::Char('v'), NONE),
            MenuOutcome::Pick(MenuChoice::SetKeymapPreset("vscode".into()))
        );
        let mut m2 = keymap_preset_menu();
        assert_eq!(
            m2.handle_key(&KeyCode::Char('i'), NONE),
            MenuOutcome::Pick(MenuChoice::SetKeymapPreset("jetbrains".into()))
        );
        let mut m3 = keymap_preset_menu();
        assert_eq!(
            m3.handle_key(&KeyCode::Char('d'), NONE),
            MenuOutcome::Pick(MenuChoice::SetKeymapPreset("default".into()))
        );
    }

    #[test]
    fn render_draws_title_items_badge_and_marker_into_surface() {
        let mut m = reset_menu("deadbeef", "deadbee");
        m.handle_key(&KeyCode::Char('j'), NONE); // marker on row 1
        let mut s = Surface::new(80, 24);
        m.render(
            &mut s,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
        );
        let text = s.screen_chars_to_string();
        assert!(text.contains("reset"), "layer title drawn: {text:?}");
        assert!(text.contains("menu"), "badge drawn");
        assert!(text.contains("soft reset"), "item label drawn");
        assert!(text.contains("nuke working tree"), "last item drawn");
        assert!(text.contains("to deadbee"), "note drawn");
        assert!(text.contains('❯'), "selected-row marker drawn");
        assert!(text.contains(" s "), "hotkey chip drawn");
    }

    /// Every menu overlay must render legibly: the title, item labels, the body
    /// note, and — the regression guard — the hotkey chips and the layer badge,
    /// which used the inverse `chip` on the dark `raise` surface (near-black on
    /// near-black). Covers both a selected and unselected row.
    #[test]
    fn menu_overlay_text_is_legible() {
        let mut m = confirm_menu(
            "Delete worktree?",
            "removes alpha from disk",
            "del",
            "0".into(),
            true,
        );
        m.handle_key(&KeyCode::Char('j'), NONE); // move the selection
        let mut s = Surface::new(80, 24);
        m.render(
            &mut s,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
        );
        let v = crate::seg::text_contrast_violations(&mut s, 3.0);
        assert!(v.is_empty(), "low-contrast text in menu overlay: {v:?}");
    }

    #[test]
    fn render_includes_the_confirm_body_row() {
        let m = confirm_menu("discard?", "discards file.rs", "discard", "x".into(), false);
        let mut s = Surface::new(80, 24);
        m.render(
            &mut s,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
        );
        let text = s.screen_chars_to_string();
        assert!(text.contains("discard?"), "title drawn");
        assert!(text.contains("discards file.rs"), "body row drawn");
        assert!(text.contains("confirm") && text.contains("cancel"));
    }

    #[test]
    fn render_survives_tiny_screens() {
        let m = patch_menu();
        let mut s = Surface::new(6, 3);
        m.render(
            &mut s,
            Rect {
                x: 0,
                y: 0,
                cols: 6,
                rows: 3,
            },
        ); // open_layer refuses; must not panic
    }

    #[test]
    fn pr_merge_menu_defaults_to_squash_and_offers_rebase() {
        let mut menu = pr_merge_menu(7, &[]);
        assert!(matches!(
            menu.handle_key(&KeyCode::Enter, NONE),
            MenuOutcome::Pick(MenuChoice::Confirm { tag: "pr-merge", arg }) if arg == "squash"
        ));
        let mut menu = pr_merge_menu(7, &[]);
        assert!(matches!(
            menu.handle_key(&KeyCode::Char('r'), NONE),
            MenuOutcome::Pick(MenuChoice::Confirm { tag: "pr-merge", arg }) if arg == "rebase"
        ));
        let blocked = pr_merge_menu(7, &["unit tests failing".into()]);
        let body = blocked.body.as_deref().unwrap_or_default();
        assert!(body.contains("unit tests failing"));
        assert!(
            !body.contains('\n'),
            "menu body must occupy one row: {body:?}"
        );
        assert!(blocked.items().iter().take(3).all(|item| item.danger));
    }
}
