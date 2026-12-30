//! Dialogs: the forms and confirmations of the sidebar (new worktree, close a
//! worktree, file it in a folder, rename, add or remove a project).
//!
//! One model serves all of them: a title, a few lines of text, **fields**
//! (text, choice, toggle), an optional **pick list** (folders, templates) that
//! the first text field filters, and **buttons**. The model is pure — a key
//! press is a function of the dialog and answers a [`Step`] — and so is its
//! geometry ([`Dialog::geom`]), which the view paints and the pointer hits.
//!
//! Rules every dialog follows:
//!
//! - **Button 0 is always Cancel**, and a dialog with no fields starts with it
//!   focused: Enter on a fresh confirmation cancels. A destructive answer takes
//!   a deliberate move to its button.
//! - Escape always cancels. Every key is swallowed while a dialog is open.
//! - While a request is in flight ([`Dialog::busy`]) nothing but Escape works,
//!   so a second Enter cannot send it twice.
//! - A refused request leaves the dialog open with the reason in
//!   [`Dialog::error`], on the line above the buttons.

use thegn_gfx::Rect;
use thegn_term::input::{Key, Mods};

use super::KeyInput;
use super::search::{KeyEdit, edit_for_key};
use crate::net::RenameTarget;
use crate::net::session_actions::ActionArgs;
use crate::sidebar_state::matches_filter;
use crate::ui::text_input::{Edit, TextInput};

/// A form field.
#[derive(Clone, Debug, PartialEq)]
pub enum Field {
    /// A line of text.
    Text {
        /// The label above it.
        label: String,
        /// The editor.
        input: TextInput,
        /// Shown while empty.
        placeholder: String,
        /// Whether it accepts input.
        enabled: bool,
    },
    /// One of a few options.
    Choice {
        /// The label.
        label: String,
        /// The options.
        options: Vec<String>,
        /// The current one.
        index: usize,
    },
    /// A switch.
    Toggle {
        /// The label.
        label: String,
        /// On or off.
        on: bool,
    },
}

/// A button's weight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// The usual answer.
    Primary,
    /// A destructive answer.
    Danger,
    /// Everything else, Cancel included.
    Plain,
}

/// A dialog button.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Button {
    /// Its label.
    pub label: String,
    /// Its weight.
    pub role: Role,
    /// Whether it can be pressed.
    pub enabled: bool,
}

/// What a pick list entry means.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickValue {
    /// An existing folder.
    Folder(String),
    /// A folder to create with this name.
    NewFolder(String),
    /// Take the worktree out of its folder.
    Unfile,
    /// A worktree template.
    Template(String),
    /// A named register (`crate::registers`), or `+`, the system clipboard.
    Register(char),
}

/// One pick list entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickItem {
    /// The label.
    pub label: String,
    /// A quiet word on the right.
    pub hint: String,
    /// What choosing it means.
    pub value: PickValue,
}

/// A filtered list the user picks one entry of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pick {
    /// Every entry.
    pub all: Vec<PickItem>,
    /// The entries matching the filter (plus "create" when allowed).
    pub items: Vec<PickItem>,
    /// The selected entry.
    pub selected: usize,
    /// The first visible entry.
    pub top: usize,
    /// Typing a name that matches nothing offers to create it.
    pub allow_new: bool,
}

/// What is known of a worktree's pinned isolation profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SandboxCurrent {
    /// Pinned to this profile (its wire name).
    Pinned(String),
    /// Nothing pinned: the configured profile applies.
    Unpinned,
    /// The read failed or was refused: the pin is not known.
    Unknown,
}

/// The "leave it as it is" entry's prefix (the picker opens on it when the
/// current value is not a pin).
pub const SANDBOX_KEEP: &str = "no change";

impl SandboxCurrent {
    fn sealed(&self) -> bool {
        matches!(self, Self::Pinned(p) if crate::app::drawer_ops::is_sealed(p))
    }

    /// The dialog's "Current:" line.
    fn line(&self) -> String {
        match self {
            Self::Pinned(p) => format!("Current: {p}"),
            Self::Unpinned => "Current: not pinned (the configured profile applies)".into(),
            Self::Unknown => "Current: unknown (it could not be read)".into(),
        }
    }

    /// The current value in a few words.
    fn short(&self) -> String {
        match self {
            Self::Pinned(p) => p.clone(),
            Self::Unpinned => "inherit".into(),
            Self::Unknown => "unknown".into(),
        }
    }

    /// Whether choosing `label` may lower isolation: standard or clear on a
    /// sealed pin, and either on a pin that is not known.
    pub fn weakened_by(&self, label: &str) -> bool {
        matches!(label, "standard" | "clear override")
            && (self.sealed() || matches!(self, Self::Unknown))
    }
}

/// The picker's options and the one it opens on.
fn sandbox_options(current: &SandboxCurrent) -> (Vec<String>, usize) {
    let own = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
    match current {
        SandboxCurrent::Pinned(p) => (
            own(&["standard", "sealed", "clear override"]),
            usize::from(crate::app::drawer_ops::is_sealed(p)),
        ),
        SandboxCurrent::Unpinned => (
            own(&[
                "no change (inherits the configured profile)",
                "standard",
                "sealed",
            ]),
            0,
        ),
        SandboxCurrent::Unknown => (
            own(&[
                "no change (the current profile is unknown)",
                "standard",
                "sealed",
                "clear override",
            ]),
            0,
        ),
    }
}

/// Rows of a pick list shown at once.
pub const PICK_ROWS: usize = 7;

impl Pick {
    /// A list over `all`.
    pub fn new(all: Vec<PickItem>, allow_new: bool) -> Self {
        let mut p = Self {
            items: all.clone(),
            all,
            selected: 0,
            top: 0,
            allow_new,
        };
        p.filter("");
        p
    }

    /// Show the entries matching `query`; selection returns to the first.
    pub fn filter(&mut self, query: &str) {
        let q = query.trim();
        let mut items: Vec<PickItem> = self
            .all
            .iter()
            .filter(|i| matches_filter(q, &i.label))
            .cloned()
            .collect();
        let exact = self
            .all
            .iter()
            .any(|i| matches!(&i.value, PickValue::Folder(n) if n.eq_ignore_ascii_case(q)));
        if self.allow_new && !q.is_empty() && !exact {
            items.insert(
                0,
                PickItem {
                    label: format!("Create folder “{q}”"),
                    hint: "new".into(),
                    value: PickValue::NewFolder(q.to_string()),
                },
            );
        }
        self.items = items;
        self.selected = 0;
        self.top = 0;
    }

    /// Move the selection by `delta`, wrapping, and keep it in view.
    pub fn step(&mut self, delta: isize) {
        if self.items.is_empty() {
            return;
        }
        let n = self.items.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(n) as usize;
        self.reveal();
    }

    /// Scroll so the selection is visible.
    pub fn reveal(&mut self) {
        if self.selected < self.top {
            self.top = self.selected;
        } else if self.selected >= self.top + PICK_ROWS {
            self.top = self.selected + 1 - PICK_ROWS;
        }
    }

    /// The selected entry.
    pub fn chosen(&self) -> Option<&PickItem> {
        self.items.get(self.selected)
    }
}

/// What a dialog is for, and so what its buttons do.
#[derive(Clone, Debug, PartialEq)]
pub enum Purpose {
    /// Create a worktree (`roots`: the projects the Project choice lists).
    NewWorktree {
        /// The project roots, in the choice's order.
        roots: Vec<String>,
        /// The template the form was reached through.
        template: Option<String>,
    },
    /// Close (button 1) or delete (button 2) a worktree.
    CloseWorktree {
        /// The worktree.
        path: String,
    },
    /// Forget a project.
    RemoveProject {
        /// Its root.
        root: String,
    },
    /// Register a project.
    NewProject,
    /// Rename something.
    Rename(RenameTarget),
    /// File a worktree in a folder.
    FolderPick {
        /// The worktree.
        worktree: String,
    },
    /// Choose a worktree template.
    TemplatePick {
        /// The project the worktree will be created in.
        repo_root: String,
    },
    /// Confirm a push or pull for one selected worktree.
    GitSync {
        worktree: String,
        branch: String,
        remote: String,
        op: thegn_proto::control_dto::GitSyncOp,
    },
    /// Confirm deleting worktree files after the user chose Delete files.
    DeleteWorktree { path: String },
    /// Confirm killing the focused session.
    KillSession { session: String },
    /// Confirm discarding these files' worktree changes (which cannot be
    /// undone); each carries the content id the user was shown.
    DiscardFiles {
        /// The worktree.
        worktree: String,
        /// The files, with the blob each was observed at.
        files: Vec<crate::surfaces::diff_bar::Discard>,
    },
    /// Say what a discard left alone and why; nothing to confirm.
    DiscardReport,
    /// The Info report, read-only; one button closes it.
    InfoReport,
    /// Confirm cancelling a CI run.
    CancelCiRun {
        /// The worktree whose provider owns the run.
        worktree: String,
        /// The run.
        run_id: String,
    },
    /// Confirm exporting a replay, retaining its identity until the answer.
    ExportCast {
        /// The cast captured when confirmation opened.
        cast: std::sync::Arc<crate::surfaces::replay::Cast>,
        /// Whether it is the open replay, which must still be on screen to export.
        from_replay: bool,
    },
    /// Choose a register to paste into the focused pane.
    PasteRegister,
    /// Choose the register that keeps `text`, the selection as it was when the
    /// picker opened.
    YankRegister { text: String },
    /// Pick (or clear) the isolation profile pinned to a registered worktree.
    SandboxProfile {
        /// The worktree's path, as the daemon registered it.
        worktree: String,
        /// Its branch, for the confirmation text.
        branch: String,
        /// What was read of its pin when the picker opened.
        current: SandboxCurrent,
    },
    /// Confirm a change that lowers a worktree's isolation; the request to
    /// send once confirmed.
    SandboxConfirm {
        /// The worktree's path.
        worktree: String,
        /// The catalog action's arguments.
        args: ActionArgs,
    },
}

/// Which element has the keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Focus {
    /// Field `n`.
    Field(usize),
    /// The pick list.
    List,
    /// Button `n`.
    Button(usize),
}

/// What a key did to the dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Nothing happened.
    Idle,
    /// Something changed: repaint.
    Changed,
    /// Button `n` was pressed.
    Press(usize),
    /// Cancelled.
    Cancel,
    /// Text for the system clipboard (copy or cut).
    Copy(String),
    /// The user asked to paste: read the clipboard and answer with
    /// [`Dialog::insert`].
    Paste,
}

/// An open dialog.
#[derive(Clone, Debug, PartialEq)]
pub struct Dialog {
    /// The heading.
    pub title: String,
    /// Explanatory lines under it.
    pub lines: Vec<String>,
    /// The form.
    pub fields: Vec<Field>,
    /// The pick list the first text field filters.
    pub pick: Option<Pick>,
    /// The buttons; button 0 is Cancel.
    pub buttons: Vec<Button>,
    /// Who has the keyboard.
    pub focus: Focus,
    /// What it is for.
    pub purpose: Purpose,
    /// A request is in flight ("Creating worktree…").
    pub busy: Option<String>,
    /// Why the last request was refused.
    pub error: Option<String>,
}

/// Why a branch name is refused, in git's terms (the daemon has the last word).
pub fn branch_problem(name: &str) -> Option<&'static str> {
    let n = name.trim();
    if n.is_empty() {
        Some("a branch name is required")
    } else if n.starts_with('-')
        || n.starts_with('/')
        || n.ends_with('/')
        || n.ends_with('.')
        || n.ends_with(".lock")
    {
        Some("that is not a valid branch name")
    } else if n.contains("..")
        || n.contains("//")
        || n.contains("@{")
        || n.chars()
            .any(|c| c.is_whitespace() || c.is_control() || "~^:?*[\\".contains(c))
    {
        Some("a branch name has no spaces or ~ ^ : ? * [ \\ .. @{")
    } else {
        None
    }
}

fn text(label: &str, value: &str, placeholder: &str) -> Field {
    Field::Text {
        label: label.into(),
        input: TextInput::with_text(value),
        placeholder: placeholder.into(),
        enabled: true,
    }
}

fn button(label: &str, role: Role, enabled: bool) -> Button {
    Button {
        label: label.into(),
        role,
        enabled,
    }
}

fn cancel() -> Button {
    button("Cancel", Role::Plain, true)
}

impl Dialog {
    /// A destructive focused-session confirmation. Cancel is focused by default.
    pub fn confirm_kill_session(session: &str) -> Self {
        let mut d = Self {
            title: "Kill focused session?".into(),
            lines: vec![format!("Session: {session}")],
            fields: Vec::new(),
            pick: None,
            buttons: vec![cancel(), button("Kill session", Role::Danger, true)],
            focus: Focus::Button(0),
            purpose: Purpose::KillSession {
                session: session.into(),
            },
            busy: None,
            error: None,
        };
        d.sync();
        d
    }

    /// A git mutation confirmation. Cancel is focused by default.
    pub fn confirm_git_sync(
        worktree: &str,
        branch: &str,
        remote: &str,
        op: thegn_proto::control_dto::GitSyncOp,
    ) -> Self {
        let verb = match op {
            thegn_proto::control_dto::GitSyncOp::Pull => "Pull",
            thegn_proto::control_dto::GitSyncOp::Push => "Push",
            thegn_proto::control_dto::GitSyncOp::Fetch => "Fetch",
        };
        let mut d = Self {
            title: format!("Confirm git {verb}"),
            lines: vec![
                format!("Worktree: {worktree}"),
                format!("Branch: {branch}"),
                format!("Remote: {remote}"),
            ],
            fields: Vec::new(),
            pick: None,
            buttons: vec![cancel(), button(verb, Role::Primary, true)],
            focus: Focus::Button(0),
            purpose: Purpose::GitSync {
                worktree: worktree.into(),
                branch: branch.into(),
                remote: remote.into(),
                op,
            },
            busy: None,
            error: None,
        };
        d.sync();
        d
    }

    /// The confirmation names every file and its disposition, says it cannot
    /// be undone, and starts on Cancel: Enter on a fresh dialog discards
    /// nothing.
    pub fn confirm_discard(worktree: &str, files: &[crate::surfaces::diff_bar::Discard]) -> Self {
        let n = files.len();
        let mut lines = vec![
            "This cannot be undone.".to_string(),
            format!(
                "{n} file{} in {worktree} will be discarded:",
                if n == 1 { "" } else { "s" }
            ),
        ];
        for f in files {
            lines.push(if f.untracked {
                format!("{} (untracked: it will be deleted)", f.path)
            } else {
                format!(
                    "{} (tracked: restored from HEAD; refused if it has staged changes)",
                    f.path
                )
            });
        }
        let verb = if n == 1 {
            "Discard file".to_string()
        } else {
            format!("Discard {n} files")
        };
        let mut d = Self {
            title: "Discard changes?".into(),
            lines,
            fields: Vec::new(),
            pick: None,
            buttons: vec![cancel(), button(&verb, Role::Danger, true)],
            focus: Focus::Button(0),
            purpose: Purpose::DiscardFiles {
                worktree: worktree.into(),
                files: files.to_vec(),
            },
            busy: None,
            error: None,
        };
        d.sync();
        d
    }

    /// The confirmation for cancelling a CI run: Cancel (button 0) keeps it
    /// running, so Enter on a fresh dialog stops nothing.
    pub fn confirm_cancel_run(worktree: &str, run_id: &str, name: &str) -> Self {
        let mut d = Self {
            title: "Cancel this CI run?".into(),
            lines: vec![
                format!("Run: {name}"),
                format!("Id: {run_id}"),
                "Jobs that are running will be stopped.".into(),
            ],
            fields: Vec::new(),
            pick: None,
            buttons: vec![
                button("Keep running", Role::Plain, true),
                button("Cancel run", Role::Danger, true),
            ],
            focus: Focus::Button(0),
            purpose: Purpose::CancelCiRun {
                worktree: worktree.into(),
                run_id: run_id.into(),
            },
            busy: None,
            error: None,
        };
        d.sync();
        d
    }

    /// Confirm writing a copy of a GUI recording. Cancel is focused by default.
    pub fn confirm_export_cast(
        cast: std::sync::Arc<crate::surfaces::replay::Cast>,
        from_replay: bool,
    ) -> Self {
        let recording = cast.name.clone();
        let mut d = Self {
            title: "Export this recording?".into(),
            lines: vec![
                format!("Recording: {recording}"),
                "A separate copy will be saved beside the recordings.".into(),
            ],
            fields: Vec::new(),
            pick: None,
            buttons: vec![cancel(), button("Export cast", Role::Primary, true)],
            focus: Focus::Button(0),
            purpose: Purpose::ExportCast { cast, from_replay },
            busy: None,
            error: None,
        };
        d.sync();
        d
    }

    /// What a discard did: the count, then each file the daemon left alone
    /// with its reason. One button, which closes it.
    pub fn discard_report(discarded: usize, skipped: &[(String, String)]) -> Self {
        const SHOWN: usize = 8;
        let mut lines = vec![format!(
            "Discarded {discarded} file{}; {} left alone:",
            if discarded == 1 { "" } else { "s" },
            skipped.len()
        )];
        for (path, why) in skipped.iter().take(SHOWN) {
            lines.push(format!("{path}: {why}"));
        }
        if skipped.len() > SHOWN {
            lines.push(format!("and {} more", skipped.len() - SHOWN));
        }
        let mut d = Self {
            title: "Some files were not discarded".into(),
            lines,
            fields: Vec::new(),
            pick: None,
            buttons: vec![button("Close", Role::Plain, true)],
            focus: Focus::Button(0),
            purpose: Purpose::DiscardReport,
            busy: None,
            error: None,
        };
        d.sync();
        d
    }

    /// The Info report: the lines already formatted, one button which closes it.
    pub fn info_report(title: &str, lines: Vec<String>) -> Self {
        let mut d = Self {
            title: title.into(),
            lines,
            fields: Vec::new(),
            pick: None,
            buttons: vec![button("Close", Role::Plain, true)],
            focus: Focus::Button(0),
            purpose: Purpose::InfoReport,
            busy: None,
            error: None,
        };
        d.sync();
        d
    }

    pub fn confirm_delete_worktree(path: &str, branch: &str, unpushed: usize) -> Self {
        let mut d = Self {
            title: "Delete worktree files?".into(),
            lines: vec![
                format!("Worktree: {path}"),
                format!("Branch: {branch}"),
                format!("Unpushed commits: {unpushed}"),
            ],
            fields: Vec::new(),
            pick: None,
            buttons: vec![cancel(), button("Delete files", Role::Danger, true)],
            focus: Focus::Button(0),
            purpose: Purpose::DeleteWorktree { path: path.into() },
            busy: None,
            error: None,
        };
        d.sync();
        d
    }

    /// The new-worktree form. `projects` are `(root, name)` pairs and
    /// `current` the one chosen first; `base` is offered (editable) only when
    /// the daemon takes one; `template` is the template the form came through.
    pub fn new_worktree(
        projects: &[(String, String)],
        current: usize,
        base: Option<&str>,
        with_base: bool,
        template: Option<&str>,
    ) -> Self {
        let mut fields = vec![text("Branch", "", "feature/short-name")];
        if with_base {
            fields.push(text("Base", base.unwrap_or(""), "the repository default"));
        }
        if projects.len() > 1 {
            fields.push(Field::Choice {
                label: "Project".into(),
                options: projects.iter().map(|(_, n)| n.clone()).collect(),
                index: current.min(projects.len() - 1),
            });
        }
        fields.push(Field::Toggle {
            label: "Open it when created".into(),
            on: true,
        });
        fields.push(Field::Toggle {
            label: "Start a shell in it".into(),
            on: true,
        });
        let mut lines = Vec::new();
        if let Some(t) = template {
            lines.push(format!("From the template “{t}”."));
        }
        let mut d = Self {
            title: if template.is_some() {
                "New worktree from template".into()
            } else {
                "New worktree".into()
            },
            lines,
            fields,
            pick: None,
            buttons: vec![cancel(), button("Create", Role::Primary, false)],
            focus: Focus::Field(0),
            purpose: Purpose::NewWorktree {
                roots: projects.iter().map(|(r, _)| r.clone()).collect(),
                template: template.map(str::to_string),
            },
            busy: None,
            error: None,
        };
        d.sync();
        d
    }

    /// Ask before closing `branch`'s worktree. Closing keeps the files;
    /// deleting them is the explicit, never-default answer.
    pub fn close_worktree(path: &str, branch: &str, dirty: u32) -> Self {
        let mut lines = vec![
            format!("Close the worktree for {branch}?"),
            "Closing keeps its files on disk.".to_string(),
        ];
        if dirty > 0 {
            lines.push(format!(
                "It has {dirty} uncommitted change{}.",
                if dirty == 1 { "" } else { "s" }
            ));
        }
        Self {
            title: "Close worktree".into(),
            lines,
            fields: Vec::new(),
            pick: None,
            buttons: vec![
                cancel(),
                button("Close", Role::Plain, true),
                button("Delete files…", Role::Danger, true),
            ],
            focus: Focus::Button(0),
            purpose: Purpose::CloseWorktree {
                path: path.to_string(),
            },
            busy: None,
            error: None,
        }
    }

    /// Ask before forgetting the project `name`.
    pub fn remove_project(root: &str, name: &str) -> Self {
        Self {
            title: "Remove project".into(),
            lines: vec![
                format!("Remove {name} from thegn?"),
                "Its files and worktrees stay on disk.".to_string(),
            ],
            fields: Vec::new(),
            pick: None,
            buttons: vec![cancel(), button("Remove project", Role::Danger, true)],
            focus: Focus::Button(0),
            purpose: Purpose::RemoveProject {
                root: root.to_string(),
            },
            busy: None,
            error: None,
        }
    }

    /// The add-a-project form.
    pub fn new_project() -> Self {
        let mut d = Self {
            title: "New project".into(),
            lines: vec!["Add a git repository by its directory.".to_string()],
            fields: vec![text("Directory", "", "/path/to/repository")],
            pick: None,
            buttons: vec![cancel(), button("Add project", Role::Primary, false)],
            focus: Focus::Field(0),
            purpose: Purpose::NewProject,
            busy: None,
            error: None,
        };
        d.sync();
        d
    }

    /// The rename form for `target`, currently called `current`.
    pub fn rename(target: RenameTarget, current: &str) -> Self {
        let what = match &target {
            RenameTarget::Worktree(_) => "worktree",
            RenameTarget::Folder { .. } => "folder",
            RenameTarget::Project(_) => "project",
        };
        let mut d = Self {
            title: format!("Rename {what}"),
            lines: Vec::new(),
            fields: vec![text("Name", current, "a new name")],
            pick: None,
            buttons: vec![cancel(), button("Rename", Role::Primary, false)],
            focus: Focus::Field(0),
            purpose: Purpose::Rename(target),
            busy: None,
            error: None,
        };
        d.sync();
        d
    }

    /// The move-to-folder picker for `worktree`, currently in `current`.
    pub fn folder_pick(
        worktree: &str,
        name: &str,
        current: Option<&str>,
        folders: &[String],
    ) -> Self {
        let mut all = Vec::new();
        if current.is_some() {
            all.push(PickItem {
                label: "No folder".into(),
                hint: "unfile".into(),
                value: PickValue::Unfile,
            });
        }
        for f in folders {
            let here = current == Some(f.as_str());
            all.push(PickItem {
                label: f.clone(),
                hint: if here {
                    "current".into()
                } else {
                    String::new()
                },
                value: PickValue::Folder(f.clone()),
            });
        }
        let mut d = Self {
            title: format!("Move {name} to a folder"),
            lines: Vec::new(),
            fields: vec![text("Folder", "", "type to filter, or name a new folder")],
            pick: Some(Pick::new(all, true)),
            buttons: vec![cancel(), button("Move", Role::Primary, false)],
            focus: Focus::Field(0),
            purpose: Purpose::FolderPick {
                worktree: worktree.to_string(),
            },
            busy: None,
            error: None,
        };
        d.sync();
        d
    }

    /// The isolation-profile picker for one registered worktree: the TUI's
    /// menu (standard, sealed, and clearing the override), same notes, opened
    /// on the worktree's CURRENT value as the daemon reported it. "Clear
    /// override" is offered only when a pin is known to exist; when the pin
    /// was not read, nothing is chosen for the user (the preselected entry is
    /// "no change") and the current value is said to be unknown.
    pub fn sandbox_profile(worktree: &str, branch: &str, current: SandboxCurrent) -> Self {
        let (options, index) = sandbox_options(&current);
        let mut d = Self {
            title: "Isolation profile".into(),
            lines: vec![
                format!("Worktree: {branch}"),
                current.line(),
                "standard: Accident guard, not a hostile-agent boundary.".into(),
                "sealed: SSH/provider environments and run-on-host are refused.".into(),
                "clear override: Remove the worktree override and inherit the configured profile."
                    .into(),
            ],
            fields: vec![Field::Choice {
                label: "Profile".into(),
                options,
                index,
            }],
            pick: None,
            buttons: vec![cancel(), button("Apply", Role::Primary, true)],
            focus: Focus::Field(0),
            purpose: Purpose::SandboxProfile {
                worktree: worktree.into(),
                branch: branch.into(),
                current,
            },
            busy: None,
            error: None,
        };
        d.sync();
        d
    }

    /// The confirmation a change that weakens isolation needs. Cancel is
    /// focused: Enter on a fresh dialog changes nothing.
    pub fn sandbox_confirm(
        worktree: &str,
        branch: &str,
        args: ActionArgs,
        current: &SandboxCurrent,
        to: &str,
    ) -> Self {
        let mut d = Self {
            title: "Weaken isolation?".into(),
            lines: vec![
                format!("Worktree: {branch}"),
                format!("{} → {to}", current.short()),
                "Applies to new panes; restart open panes.".into(),
            ],
            fields: Vec::new(),
            pick: None,
            buttons: vec![cancel(), button("Weaken isolation", Role::Danger, true)],
            focus: Focus::Button(0),
            purpose: Purpose::SandboxConfirm {
                worktree: worktree.into(),
                args,
            },
            busy: None,
            error: None,
        };
        d.sync();
        d
    }

    /// The text of the option the Choice called `label` is on.
    pub fn choice_text(&self, label: &str) -> Option<&str> {
        self.fields.iter().find_map(|f| match f {
            Field::Choice {
                label: l,
                options,
                index,
            } if l == label => options.get(*index).map(String::as_str),
            _ => None,
        })
    }

    /// The "paste from register" picker over `items` (see
    /// `crate::registers::paste_items`).
    pub fn paste_register(items: Vec<PickItem>) -> Self {
        let mut d = Self {
            title: "Paste from register".into(),
            lines: vec!["Pastes into the focused pane only, never into synced panes.".into()],
            fields: vec![text("Register", "", "type to filter")],
            pick: Some(Pick::new(items, false)),
            buttons: vec![cancel(), button("Paste", Role::Primary, false)],
            focus: Focus::Field(0),
            purpose: Purpose::PasteRegister,
            busy: None,
            error: None,
        };
        d.sync();
        d
    }

    /// The "copy selection to register" picker over `items`; `text` is the
    /// selection to keep.
    pub fn yank_register(items: Vec<PickItem>, selection: String) -> Self {
        let chars = selection.chars().count();
        let mut d = Self {
            title: "Copy selection to register".into(),
            lines: vec![format!(
                "{chars} characters. A register already holding text is overwritten."
            )],
            fields: vec![text("Register", "", "type to filter")],
            pick: Some(Pick::new(items, false)),
            buttons: vec![cancel(), button("Copy", Role::Primary, false)],
            focus: Focus::Field(0),
            purpose: Purpose::YankRegister { text: selection },
            busy: None,
            error: None,
        };
        d.sync();
        d
    }

    /// The template picker for a new worktree in `repo_root`.
    pub fn template_pick(repo_root: &str, templates: &[String]) -> Self {
        let all = templates
            .iter()
            .map(|t| PickItem {
                label: t.clone(),
                hint: String::new(),
                value: PickValue::Template(t.clone()),
            })
            .collect();
        let mut d = Self {
            title: "New worktree from template".into(),
            lines: Vec::new(),
            fields: vec![text("Template", "", "type to filter")],
            pick: Some(Pick::new(all, false)),
            buttons: vec![cancel(), button("Choose", Role::Primary, false)],
            focus: Focus::Field(0),
            purpose: Purpose::TemplatePick {
                repo_root: repo_root.to_string(),
            },
            busy: None,
            error: None,
        };
        d.sync();
        d
    }

    // ---- reading the form --------------------------------------------------

    /// The text of the field called `label`.
    pub fn text_of(&self, label: &str) -> Option<&str> {
        self.fields.iter().find_map(|f| match f {
            Field::Text {
                label: l, input, ..
            } if l == label => Some(input.text()),
            _ => None,
        })
    }

    /// The index chosen in the Choice called `label`.
    pub fn choice_of(&self, label: &str) -> Option<usize> {
        self.fields.iter().find_map(|f| match f {
            Field::Choice {
                label: l, index, ..
            } if l == label => Some(*index),
            _ => None,
        })
    }

    /// Whether the Toggle called `label` is on.
    pub fn toggle_of(&self, label: &str) -> Option<bool> {
        self.fields.iter().find_map(|f| match f {
            Field::Toggle { label: l, on } if l == label => Some(*on),
            _ => None,
        })
    }

    /// Whether the primary button can be pressed.
    pub fn primary(&self) -> Option<usize> {
        self.buttons
            .iter()
            .position(|b| b.role == Role::Primary && b.enabled)
    }

    // ---- keeping the form consistent -----------------------------------------

    /// Recompute what depends on the fields: which buttons are enabled.
    pub fn sync(&mut self) {
        let filled = |d: &Self, label: &str| d.text_of(label).is_some_and(|t| !t.trim().is_empty());
        let ok = match &self.purpose {
            Purpose::NewWorktree { .. } => self
                .text_of("Branch")
                .is_some_and(|b| branch_problem(b).is_none()),
            Purpose::NewProject => filled(self, "Directory"),
            Purpose::Rename(_) => filled(self, "Name"),
            Purpose::FolderPick { .. }
            | Purpose::TemplatePick { .. }
            | Purpose::PasteRegister
            | Purpose::YankRegister { .. } => {
                self.pick.as_ref().is_some_and(|p| p.chosen().is_some())
            }
            Purpose::CloseWorktree { .. }
            | Purpose::RemoveProject { .. }
            | Purpose::GitSync { .. }
            | Purpose::DeleteWorktree { .. }
            | Purpose::DiscardFiles { .. }
            | Purpose::CancelCiRun { .. }
            | Purpose::ExportCast { .. }
            | Purpose::DiscardReport
            | Purpose::InfoReport
            | Purpose::SandboxProfile { .. }
            | Purpose::SandboxConfirm { .. }
            | Purpose::KillSession { .. } => true,
        };
        let idle = self.busy.is_none();
        for b in self.buttons.iter_mut().filter(|b| b.role == Role::Primary) {
            b.enabled = ok && idle;
        }
    }

    /// The elements the keyboard visits, in order.
    pub fn order(&self) -> Vec<Focus> {
        let mut v: Vec<Focus> = self
            .fields
            .iter()
            .enumerate()
            .filter(|(_, f)| !matches!(f, Field::Text { enabled: false, .. }))
            .map(|(i, _)| Focus::Field(i))
            .collect();
        if self.pick.as_ref().is_some_and(|p| !p.items.is_empty()) {
            v.push(Focus::List);
        }
        v.extend(
            self.buttons
                .iter()
                .enumerate()
                .filter(|(_, b)| b.enabled)
                .map(|(i, _)| Focus::Button(i)),
        );
        v
    }

    /// Move focus to the next (or previous) element, wrapping.
    pub fn cycle(&mut self, forward: bool) {
        let order = self.order();
        if order.is_empty() {
            return;
        }
        let at = order.iter().position(|f| *f == self.focus);
        let n = order.len();
        let next = match (at, forward) {
            (Some(i), true) => (i + 1) % n,
            (Some(i), false) => (i + n - 1) % n,
            (None, true) => 0,
            (None, false) => n - 1,
        };
        self.focus = order[next];
    }

    fn step_fields(&mut self, down: bool) -> bool {
        let fields: Vec<usize> = self
            .order()
            .into_iter()
            .filter_map(|f| {
                if let Focus::Field(i) = f {
                    Some(i)
                } else {
                    None
                }
            })
            .collect();
        let Focus::Field(cur) = self.focus else {
            return false;
        };
        let Some(at) = fields.iter().position(|i| *i == cur) else {
            return false;
        };
        let to = if down { at + 1 } else { at.wrapping_sub(1) };
        match fields.get(to) {
            Some(i) => {
                self.focus = Focus::Field(*i);
                true
            }
            None => false,
        }
    }

    fn flip(&mut self, i: usize, forward: bool) -> bool {
        match self.fields.get_mut(i) {
            Some(Field::Toggle { on, .. }) => {
                *on = !*on;
                true
            }
            Some(Field::Choice { options, index, .. }) if !options.is_empty() => {
                let n = options.len();
                *index = if forward {
                    (*index + 1) % n
                } else {
                    (*index + n - 1) % n
                };
                true
            }
            _ => false,
        }
    }

    fn text_changed(&mut self) {
        self.error = None;
        let query = self.fields.iter().find_map(|f| {
            if let Field::Text { input, .. } = f {
                Some(input.text().to_string())
            } else {
                None
            }
        });
        if let (Some(p), Some(q)) = (self.pick.as_mut(), query) {
            p.filter(&q);
        }
        self.sync();
    }

    // ---- input -----------------------------------------------------------------

    /// The index of the focused field when it is an enabled text field: the
    /// one a keystroke or an IME composition lands in.
    pub fn editing_field(&self) -> Option<usize> {
        self.editing()
    }

    /// Whether a text field has the focus (and the dialog is not in flight).
    pub fn is_editing(&self) -> bool {
        self.busy.is_none() && self.editing().is_some()
    }

    /// Show the IME's composition at the focused text field's caret (`None`
    /// ends it). Only the focused field ever holds one.
    pub fn set_preedit(&mut self, p: Option<crate::ui::text_input::Preedit>) {
        let at = if self.busy.is_none() {
            self.editing()
        } else {
            None
        };
        for (i, f) in self.fields.iter_mut().enumerate() {
            if let Field::Text { input, .. } = f {
                input.set_preedit(if Some(i) == at { p.clone() } else { None });
            }
        }
    }

    fn editing(&self) -> Option<usize> {
        match self.focus {
            Focus::Field(i)
                if matches!(self.fields.get(i), Some(Field::Text { enabled: true, .. })) =>
            {
                Some(i)
            }
            _ => None,
        }
    }

    /// Apply an editing operation to the focused text field.
    pub fn edit(&mut self, e: Edit) -> Step {
        let Some(i) = self.editing() else {
            return Step::Idle;
        };
        let Some(Field::Text { input, .. }) = self.fields.get_mut(i) else {
            return Step::Idle;
        };
        let out = input.apply(e);
        if out.changed {
            self.text_changed();
        }
        match out.clipboard {
            Some(t) => Step::Copy(t),
            None => Step::Changed,
        }
    }

    /// Text the clipboard (or an IME) delivered.
    pub fn insert(&mut self, text: &str, paste: bool) -> Step {
        if self.busy.is_some() {
            return Step::Idle;
        }
        let t: String = text.chars().filter(|c| !c.is_control()).collect();
        self.edit(if paste {
            Edit::Paste(t)
        } else {
            Edit::Insert(t)
        })
    }

    fn activate(&mut self) -> Step {
        match self.focus {
            Focus::Button(i) => match self.buttons.get(i) {
                Some(b) if b.enabled => Step::Press(i),
                _ => Step::Idle,
            },
            Focus::Field(i)
                if matches!(
                    self.fields.get(i),
                    Some(Field::Toggle { .. } | Field::Choice { .. })
                ) =>
            {
                self.flip(i, true);
                Step::Changed
            }
            Focus::Field(_) | Focus::List => self.primary().map_or(Step::Idle, Step::Press),
        }
    }

    /// Whether `k` presses a button or flips a field: Enter anywhere, a plain
    /// Space on a button, toggle or choice. An autorepeat of it is ignored.
    pub fn activated_by(&self, k: &KeyInput) -> bool {
        let plain = !k.mods.contains(Mods::CTRL)
            && !k.mods.contains(Mods::ALT)
            && !k.mods.contains(Mods::SUPER);
        match k.key {
            Some(Key::Enter) => true,
            Some(Key::Char(' ')) if plain => match self.focus {
                Focus::Button(_) => true,
                Focus::Field(i) => matches!(
                    self.fields.get(i),
                    Some(Field::Choice { .. } | Field::Toggle { .. })
                ),
                Focus::List => false,
            },
            _ => false,
        }
    }

    /// A key press. Escape cancels; Tab / Shift+Tab move focus; Enter presses
    /// the focused button, flips a toggle, or submits from a field; the arrows
    /// move through fields, the pick list and the buttons.
    pub fn on_key(&mut self, k: &KeyInput) -> Step {
        if self.busy.is_some() {
            return if k.key == Some(Key::Escape) {
                Step::Cancel
            } else {
                Step::Idle
            };
        }
        let shift = k.mods.contains(Mods::SHIFT);
        let plain = !k.mods.contains(Mods::CTRL)
            && !k.mods.contains(Mods::ALT)
            && !k.mods.contains(Mods::SUPER);
        let in_pick = self.pick.is_some() && !matches!(self.focus, Focus::Button(_));
        match k.key {
            Some(Key::Escape) => return Step::Cancel,
            Some(Key::Tab) => {
                self.cycle(!shift);
                return Step::Changed;
            }
            Some(Key::Enter) => return self.activate(),
            Some(Key::Up | Key::Down) if in_pick => {
                let down = k.key == Some(Key::Down);
                if let Some(p) = self.pick.as_mut() {
                    p.step(if down { 1 } else { -1 });
                }
                self.sync();
                return Step::Changed;
            }
            Some(Key::PageUp | Key::PageDown) if in_pick => {
                let down = k.key == Some(Key::PageDown);
                if let Some(p) = self.pick.as_mut() {
                    p.step(if down {
                        PICK_ROWS as isize
                    } else {
                        -(PICK_ROWS as isize)
                    });
                }
                return Step::Changed;
            }
            Some(Key::Up | Key::Down) => {
                let down = k.key == Some(Key::Down);
                if matches!(self.focus, Focus::Button(_)) {
                    // From the buttons, up returns to the last field.
                    if !down
                        && let Some(last) = self
                            .order()
                            .into_iter()
                            .rev()
                            .find(|f| !matches!(f, Focus::Button(_)))
                    {
                        self.focus = last;
                    }
                } else if !self.step_fields(down) && down {
                    // Past the last field, down goes on to the buttons.
                    self.cycle(true);
                }
                return Step::Changed;
            }
            Some(Key::Left | Key::Right) if plain => {
                let fwd = k.key == Some(Key::Right);
                match self.focus {
                    Focus::Button(i) => {
                        let order: Vec<usize> = self
                            .order()
                            .into_iter()
                            .filter_map(|f| {
                                if let Focus::Button(b) = f {
                                    Some(b)
                                } else {
                                    None
                                }
                            })
                            .collect();
                        if let Some(at) = order.iter().position(|b| *b == i) {
                            let n = order.len();
                            self.focus = Focus::Button(
                                order[if fwd { (at + 1) % n } else { (at + n - 1) % n }],
                            );
                        }
                        return Step::Changed;
                    }
                    Focus::Field(i)
                        if matches!(
                            self.fields.get(i),
                            Some(Field::Choice { .. } | Field::Toggle { .. })
                        ) =>
                    {
                        self.flip(i, fwd);
                        return Step::Changed;
                    }
                    _ => {}
                }
            }
            Some(Key::Char(' ')) if plain => match self.focus {
                Focus::Button(i) => {
                    return match self.buttons.get(i) {
                        Some(b) if b.enabled => Step::Press(i),
                        _ => Step::Idle,
                    };
                }
                Focus::Field(i)
                    if matches!(
                        self.fields.get(i),
                        Some(Field::Choice { .. } | Field::Toggle { .. })
                    ) =>
                {
                    self.flip(i, true);
                    return Step::Changed;
                }
                _ => {}
            },
            _ => {}
        }
        match edit_for_key(k) {
            Some(KeyEdit::Edit(e)) => self.edit(e),
            Some(KeyEdit::Paste) => Step::Paste,
            None => Step::Idle,
        }
    }

    /// Put the dialog in flight: the buttons go inert and `what` shows.
    pub fn begin(&mut self, what: &str) {
        self.busy = Some(what.to_string());
        self.error = None;
        self.sync();
    }

    /// The request was refused: show why and let the user fix it.
    pub fn fail(&mut self, why: String) {
        self.busy = None;
        self.error = Some(why);
        self.sync();
    }

    // ---- geometry ------------------------------------------------------------------

    /// This dialog's layout in `window` at `scale`.
    pub fn geom(&self, window: Rect, scale: f32) -> DialogGeom {
        geom(self, window, scale)
    }
}

// ---- layout -----------------------------------------------------------------------

const W: f32 = 480.0;
const PAD: f32 = 20.0;
const TITLE_H: f32 = 28.0;
const LINE_H: f32 = 20.0;
const LABEL_H: f32 = 18.0;
const FIELD_H: f32 = 32.0;
const TOGGLE_H: f32 = 28.0;
const GAP: f32 = 10.0;
const ROW_H: f32 = 28.0;
const STATUS_H: f32 = 22.0;
const BUTTON_H: f32 = 34.0;
/// The least space left between the box and the window's edge (logical px).
const EDGE: f32 = 8.0;
/// A label glyph's width as the buttons budget it (logical px): the model has
/// no text measurer, so the layout reserves a generous per-character width
/// and stacks the buttons when an equal share of the row would be narrower.
const BUTTON_CHAR_W: f32 = 6.5;
/// A body-text glyph's width as the wrapping budgets it (logical px): the
/// 13 px body face is about 0.55 em on average and 0.8 em at its widest, so
/// this errs wide and a line wraps a little early rather than ever being cut.
const LINE_CHAR_W: f32 = 9.0;
/// Space a button reserves around its label (logical px, both sides together).
const BUTTON_PAD_W: f32 = 20.0;
/// A stacked button's height and the gap between stacked buttons (logical px):
/// a little tighter than the row's, because a window narrow enough to stack in
/// is usually short too.
const STACK_BUTTON_H: f32 = 28.0;
const BUTTON_STACK_GAP: f32 = 4.0;
/// The most a short window squeezes a dialog's vertical spacing (1.0 = not at
/// all). Below this the type no longer fits its bands.
const MIN_SQUEEZE: f32 = 0.3;

/// The pick list's rows.
#[derive(Clone, Debug, PartialEq)]
pub struct ListGeom {
    /// The list's whole area.
    pub area: Rect,
    /// The visible rows, top to bottom (`first + i` is the entry's index).
    pub rows: Vec<Rect>,
    /// The index of the first visible entry.
    pub first: usize,
}

/// Where everything in a dialog goes (physical px).
#[derive(Clone, Debug, PartialEq)]
pub struct DialogGeom {
    /// The whole box.
    pub panel: Rect,
    /// The heading.
    pub title: Rect,
    /// One rect per displayed line of text (see [`Self::text`]).
    pub lines: Vec<Rect>,
    /// The text lines as displayed: each of [`Dialog::lines`] wrapped to the
    /// box's width, so that what a confirmation says it will destroy is never
    /// cut with an ellipsis. In a window too short for all of them the tail
    /// goes (and says how much), never the head: the sentences that matter
    /// come first.
    pub text: Vec<String>,
    /// Per field: its label band and its control.
    pub fields: Vec<(Rect, Rect)>,
    /// The pick list, if any.
    pub list: Option<ListGeom>,
    /// The error / progress line.
    pub status: Rect,
    /// The buttons, left to right.
    pub buttons: Vec<Rect>,
    /// What of the dialog is drawn and clickable. In a window too short for
    /// all of it that is [`Self::panel`], with the contents scrolled so that
    /// the focused control is inside; otherwise it is the whole window.
    pub clip: Rect,
}

/// `text` broken into lines of at most `cols` characters, at spaces where it
/// can and inside a word (a long path) where it cannot.
pub fn wrap_text(text: &str, cols: usize) -> Vec<String> {
    let cols = cols.max(1);
    let mut out = Vec::new();
    let mut line = String::new();
    let mut len = 0usize;
    for word in text.split(' ') {
        let mut word = word;
        loop {
            let wlen = word.chars().count();
            let sep = usize::from(len > 0);
            if len + sep + wlen <= cols {
                if sep == 1 {
                    line.push(' ');
                }
                line.push_str(word);
                len += sep + wlen;
                break;
            }
            if len > 0 {
                out.push(std::mem::take(&mut line));
                len = 0;
                continue;
            }
            // A word longer than a whole line: cut it at the line's width.
            let cut: String = word.chars().take(cols).collect();
            out.push(cut.clone());
            word = &word[cut.len()..];
        }
    }
    if !line.is_empty() || out.is_empty() {
        out.push(line);
    }
    out
}

/// The width (logical px) a button needs to show its whole label.
fn button_min_w(b: &Button) -> f32 {
    b.label.chars().count() as f32 * BUTTON_CHAR_W + BUTTON_PAD_W
}

/// Whether the buttons share one row in `inner` physical px, or stack because
/// an equal share of the row would cut a label short. Pure in the dialog and
/// the width, so the layout, the hit test and the drawing agree.
fn buttons_stack(d: &Dialog, inner: f32, gap: f32, s: f32) -> bool {
    let n = d.buttons.len();
    if n < 2 {
        return false;
    }
    let share = (inner - gap * (n as f32 - 1.0)) / n as f32;
    d.buttons.iter().any(|b| button_min_w(b) * s > share)
}

/// A band of `natural` logical px at vertical scale `v`, never shorter than
/// `floor` logical px at the real scale `s`: spacing squeezes, the type does
/// not, so a squeezed band still holds the line of text it is for.
fn band(natural: f32, floor: f32, v: f32, s: f32) -> f32 {
    (natural * v).max(floor * s).round()
}

/// Logical height floors: one line of the type each band holds (Title 20,
/// Body 18, Label 16) plus air where a field draws a box around its text.
const MIN_TITLE_H: f32 = 20.0;
const MIN_LINE_H: f32 = 18.0;
const MIN_LABEL_H: f32 = 16.0;
const MIN_FIELD_H: f32 = 24.0;
const MIN_TOGGLE_H: f32 = 22.0;
const MIN_ROW_H: f32 = 22.0;
const MIN_STATUS_H: f32 = 16.0;
const MIN_BUTTON_H: f32 = 24.0;

fn field_height(f: &Field, v: f32, s: f32) -> f32 {
    match f {
        Field::Text { .. } | Field::Choice { .. } => {
            band(LABEL_H, MIN_LABEL_H, v, s) + band(FIELD_H, MIN_FIELD_H, v, s)
        }
        Field::Toggle { .. } => band(TOGGLE_H, MIN_TOGGLE_H, v, s),
    }
}

/// Lay `d` out in `window`. Pure, so the hit test and the drawing agree. The
/// box never leaves the window: a long pick list loses rows before the box
/// does.
fn geom(d: &Dialog, window: Rect, s: f32) -> DialogGeom {
    let w = (W * s).min((window.w - 32.0 * s).max(0.0)).round();
    let x = (window.x + (window.w - w) / 2.0).round();
    let pad = (PAD * s).round();
    let inner = (w - 2.0 * pad).max(0.0);
    let gap_h = (GAP * s).round();
    let edge = (EDGE * s).round();
    let stacked = buttons_stack(d, inner, gap_h, s);
    let n_buttons = d.buttons.len();
    let status_shown = !(stacked && d.error.is_none() && d.busy.is_none());
    // Everything above and below the pick list, at vertical scale `v`: the
    // title, text lines, fields, status line, buttons and the box's padding.
    let cols = (inner / (LINE_CHAR_W * s)).floor().max(8.0) as usize;
    let mut text: Vec<String> = d.lines.iter().flat_map(|l| wrap_text(l, cols)).collect();
    let fixed_at = |v: f32, n_lines: usize| -> f32 {
        let gap = (GAP * v).round();
        let btn_h = band(
            if stacked { STACK_BUTTON_H } else { BUTTON_H },
            MIN_BUTTON_H,
            v,
            s,
        );
        let buttons_h = if stacked {
            n_buttons as f32 * btn_h + (n_buttons as f32 - 1.0) * (BUTTON_STACK_GAP * v).round()
        } else {
            btn_h
        };
        // Stacking is for cramped windows: the error / progress line only
        // takes its row while it has something to say.
        let (status_h, status_gap) = if status_shown {
            (band(STATUS_H, MIN_STATUS_H, v, s), gap)
        } else {
            (0.0, 0.0)
        };
        2.0 * (PAD * v).round()
            + band(TITLE_H, MIN_TITLE_H, v, s)
            + n_lines as f32 * band(LINE_H, MIN_LINE_H, v, s)
            + if n_lines == 0 { 0.0 } else { gap }
            + d.fields
                .iter()
                .map(|f| field_height(f, v, s) + gap)
                .sum::<f32>()
            + status_h
            + status_gap
            + buttons_h
    };
    // A window too short for the fields, toggles and buttons squeezes the
    // vertical spacing (never the type) instead of pushing them out of the
    // box: down to `MIN_SQUEEZE` of their size, where the text still fits its
    // band.
    let avail = (window.h - 2.0 * edge).max(0.0);
    // Too many lines for even the tightest squeeze: the tail goes, with a
    // line saying so.
    let mut omitted = 0;
    while text.len() > 3 && fixed_at(s * MIN_SQUEEZE, text.len()) > avail {
        text.pop();
        omitted += 1;
    }
    if omitted > 0 {
        let at = text.len() - 1;
        text[at] = format!("…and {} more lines", omitted + 1);
    }
    // The bands have floors, so spacing alone gives: take the least squeeze
    // (in 5% steps) at which everything fits, else the most.
    let k = (0..)
        .map(|i| 1.0 - 0.05 * i as f32)
        .take_while(|k| *k >= MIN_SQUEEZE - f32::EPSILON)
        .find(|k| fixed_at(s * k, text.len()) <= avail)
        .unwrap_or(MIN_SQUEEZE);
    let v = s * k;
    let gap = (GAP * v).round();
    let vpad = (PAD * v).round();
    let stack_gap = (BUTTON_STACK_GAP * v).round();
    let btn_h = band(
        if stacked { STACK_BUTTON_H } else { BUTTON_H },
        MIN_BUTTON_H,
        v,
        s,
    );
    let buttons_h = if stacked {
        n_buttons as f32 * btn_h + (n_buttons as f32 - 1.0) * stack_gap
    } else {
        btn_h
    };
    let status_h = if status_shown {
        band(STATUS_H, MIN_STATUS_H, v, s)
    } else {
        0.0
    };
    let fixed = fixed_at(v, text.len());
    let row_h = (ROW_H * v).max(MIN_ROW_H * s).round();
    let least = fixed
        + if d.pick.is_some() {
            row_h + gap
        } else {
            0.0
        };
    // Too short even squeezed: every pixel counts, so the margin goes too.
    let (edge, avail) = if least > avail {
        (0.0, window.h.floor())
    } else {
        (edge, avail)
    };
    let room = (avail - fixed).max(0.0);
    let want = d
        .pick
        .as_ref()
        .map_or(0, |p| p.items.len().clamp(1, PICK_ROWS));
    let fit = ((room - gap) / row_h).floor().max(1.0) as usize;
    let rows_n = if d.pick.is_some() { want.min(fit) } else { 0 };
    let list_h = if rows_n > 0 {
        rows_n as f32 * row_h + gap
    } else {
        0.0
    };
    let content_h = (fixed + list_h).round();
    let h = (fixed + list_h).min(avail).round();
    let y = (window.y + 80.0 * s)
        .round()
        .min(window.y + window.h - edge - h)
        .max(window.y);

    let mut cy = y + vpad;
    let title_h = band(TITLE_H, MIN_TITLE_H, v, s);
    let title = Rect::new(x + pad, cy, inner, title_h);
    cy += title_h;
    let line_h = band(LINE_H, MIN_LINE_H, v, s);
    let mut lines = Vec::new();
    for _ in &text {
        lines.push(Rect::new(x + pad, cy.round(), inner, line_h));
        cy += line_h;
    }
    if !text.is_empty() {
        cy += gap;
    }
    let mut fields = Vec::new();
    let mut list = None;
    for (i, f) in d.fields.iter().enumerate() {
        match f {
            Field::Text { .. } | Field::Choice { .. } => {
                let label_h = band(LABEL_H, MIN_LABEL_H, v, s);
                let label = Rect::new(x + pad, cy.round(), inner, label_h);
                let control = Rect::new(
                    x + pad,
                    (cy + label_h).round(),
                    inner,
                    band(FIELD_H, MIN_FIELD_H, v, s),
                );
                fields.push((label, control));
            }
            Field::Toggle { .. } => {
                let row = Rect::new(
                    x + pad,
                    cy.round(),
                    inner,
                    band(TOGGLE_H, MIN_TOGGLE_H, v, s),
                );
                fields.push((row, row));
            }
        }
        cy += field_height(f, v, s) + gap;
        // The list sits directly under the first (filter) field.
        if i == 0
            && rows_n > 0
            && let Some(p) = &d.pick
        {
            let mut first = p.top.min(p.items.len().saturating_sub(rows_n));
            // A window too short for the usual rows still shows the selection.
            if p.selected < first {
                first = p.selected;
            } else if p.selected >= first + rows_n {
                first = p.selected + 1 - rows_n;
            }
            let area = Rect::new(x + pad, cy.round(), inner, (rows_n as f32 * row_h).round());
            let rows = (0..rows_n.min(p.items.len().saturating_sub(first)))
                .map(|r| {
                    Rect::new(
                        area.x,
                        (area.y + r as f32 * row_h).round(),
                        area.w,
                        row_h.round(),
                    )
                })
                .collect();
            list = Some(ListGeom { area, rows, first });
            cy += rows_n as f32 * row_h + gap;
        }
    }
    let status = Rect::new(x + pad, cy.round(), inner, status_h);
    let buttons = if stacked {
        // One full-width button per line, in button order from the top, the
        // last sitting on the box's bottom padding.
        let top = (y + content_h - vpad - buttons_h).round();
        (0..n_buttons)
            .map(|i| Rect::new(x + pad, top + i as f32 * (btn_h + stack_gap), inner, btn_h))
            .collect()
    } else {
        let by = (y + content_h - vpad - btn_h).round();
        let n = n_buttons.max(1) as f32;
        let bw = ((inner - gap_h * (n - 1.0)) / n).floor().max(0.0);
        (0..n_buttons)
            .map(|i| Rect::new(x + pad + i as f32 * (bw + gap_h), by, bw, btn_h))
            .collect()
    };
    let mut g = DialogGeom {
        panel: Rect::new(x, y, w, h),
        title,
        lines,
        text,
        fields,
        list,
        status,
        buttons,
        clip: window,
    };
    if content_h > h {
        g.clip = g.panel;
        g.scroll_to_focus(d, gap, content_h - h);
    }
    g
}

impl DialogGeom {
    /// Move the contents up by the least that shows the focused control (and
    /// its label, if both fit), at most `max`.
    fn scroll_to_focus(&mut self, d: &Dialog, gap: f32, max: f32) {
        let p = self.panel;
        let focused = match d.focus {
            Focus::Field(i) => self.fields.get(i).map(|(label, control)| {
                let bottom = control.y + control.h;
                let both = bottom - label.y <= p.h;
                (if both { label.y } else { control.y }, bottom)
            }),
            Focus::List => self.list.as_ref().and_then(|l| {
                let at = d.pick.as_ref()?.selected.checked_sub(l.first)?;
                l.rows.get(at).map(|r| (r.y, r.y + r.h))
            }),
            Focus::Button(i) => self.buttons.get(i).map(|r| (r.y, r.y + r.h)),
        };
        let Some((top, bottom)) = focused else {
            return;
        };
        let dy = (bottom + gap - (p.y + p.h))
            .min(top - p.y)
            .min(max)
            .max(0.0)
            .round();
        self.title.y -= dy;
        self.status.y -= dy;
        for r in self.lines.iter_mut().chain(&mut self.buttons) {
            r.y -= dy;
        }
        for (label, control) in &mut self.fields {
            label.y -= dy;
            control.y -= dy;
        }
        if let Some(l) = &mut self.list {
            l.area.y -= dy;
            for r in &mut l.rows {
                r.y -= dy;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(k: Key) -> KeyInput {
        KeyInput {
            key: Some(k),
            text: None,
            mods: Mods::NONE,
        }
    }

    fn typed(c: char) -> KeyInput {
        KeyInput {
            key: Some(Key::Char(c)),
            text: Some(c.to_string()),
            mods: Mods::NONE,
        }
    }

    fn type_str(d: &mut Dialog, s: &str) {
        for c in s.chars() {
            d.on_key(&typed(c));
        }
    }

    fn projects() -> Vec<(String, String)> {
        vec![("/r/a".into(), "a".into()), ("/r/b".into(), "b".into())]
    }

    #[test]
    fn activated_by_is_enter_anywhere_and_space_off_text_fields() {
        let mut d = Dialog::new_worktree(&projects(), 1, None, true, None);
        assert_eq!(d.focus, Focus::Field(0));
        assert!(d.activated_by(&key(Key::Enter)));
        assert!(!d.activated_by(&typed(' ')), "a space typed into a field");
        assert!(!d.activated_by(&key(Key::Backspace)));
        let choice = d
            .fields
            .iter()
            .position(|f| matches!(f, Field::Choice { .. }))
            .expect("the project is a choice");
        for focus in [Focus::Field(choice), Focus::Button(0)] {
            d.focus = focus;
            assert!(d.activated_by(&typed(' ')));
            assert!(d.activated_by(&key(Key::Enter)));
            assert!(!d.activated_by(&key(Key::Right)), "arrows keep repeating");
        }
    }

    #[test]
    fn branch_names_are_checked_the_way_git_would() {
        assert_eq!(branch_problem(""), Some("a branch name is required"));
        assert_eq!(branch_problem("  "), Some("a branch name is required"));
        for ok in ["feature/x", "tg/merry-stream", "fix_1.2", "ünï"] {
            assert_eq!(branch_problem(ok), None, "{ok}");
        }
        for bad in [
            "a b",
            "-x",
            "x.lock",
            "a..b",
            "a//b",
            "a:b",
            "x/",
            "/x",
            "a~1",
            "q?",
            "a@{1}",
            "tab\there",
        ] {
            assert!(branch_problem(bad).is_some(), "{bad}");
        }
    }

    #[test]
    fn the_new_worktree_form_needs_a_valid_branch_before_it_can_create() {
        let mut d = Dialog::new_worktree(&projects(), 1, None, true, None);
        assert_eq!(d.focus, Focus::Field(0));
        assert_eq!(d.primary(), None, "an empty branch cannot be created");
        type_str(&mut d, "tg/new");
        assert_eq!(d.primary(), Some(1));
        assert_eq!(
            d.choice_of("Project"),
            Some(1),
            "the current project is chosen first"
        );
        assert_eq!(
            d.on_key(&key(Key::Enter)),
            Step::Press(1),
            "Enter in a field submits"
        );
        d.on_key(&key(Key::Left));
        d.on_key(&typed(' '));
        assert_eq!(
            d.primary(),
            None,
            "a space inside the name makes it invalid again"
        );
        assert_eq!(d.on_key(&key(Key::Enter)), Step::Idle);
    }

    #[test]
    fn a_confirmation_starts_on_cancel_and_deleting_takes_a_deliberate_move() {
        let mut d = Dialog::close_worktree("/r/a/x", "tg/x", 3);
        assert_eq!(d.focus, Focus::Button(0));
        assert!(d.lines.iter().any(|l| l.contains("3 uncommitted changes")));
        assert_eq!(
            d.clone().on_key(&key(Key::Enter)),
            Step::Press(0),
            "button 0 is Cancel"
        );
        assert_eq!(d.buttons[0].label, "Cancel");
        assert_eq!(d.buttons[2].role, Role::Danger);
        d.on_key(&key(Key::Right));
        d.on_key(&key(Key::Right));
        assert_eq!(d.focus, Focus::Button(2));
        assert_eq!(d.on_key(&key(Key::Enter)), Step::Press(2));
        let mut d = Dialog::close_worktree("/r/a/x", "tg/x", 0);
        assert_eq!(d.on_key(&key(Key::Escape)), Step::Cancel);
        assert!(!d.lines.iter().any(|l| l.contains("uncommitted")));
    }

    #[test]
    fn a_dialog_in_flight_ignores_everything_but_escape() {
        let mut d = Dialog::new_worktree(&projects(), 0, None, false, None);
        type_str(&mut d, "x");
        d.begin("Creating worktree…");
        assert_eq!(d.primary(), None, "the buttons go inert");
        assert_eq!(d.on_key(&key(Key::Enter)), Step::Idle);
        assert_eq!(d.on_key(&typed('y')), Step::Idle);
        assert_eq!(d.insert("zz", true), Step::Idle);
        assert_eq!(d.text_of("Branch"), Some("x"));
        assert_eq!(d.on_key(&key(Key::Escape)), Step::Cancel);
        d.fail("branch x already has a worktree".into());
        assert_eq!(d.error.as_deref(), Some("branch x already has a worktree"));
        assert_eq!(
            d.primary(),
            Some(1),
            "after a refusal it can be fixed and sent again"
        );
        d.on_key(&typed('2'));
        assert_eq!(d.error, None, "editing clears the old refusal");
    }

    #[test]
    fn tab_visits_fields_then_buttons_and_toggles_flip_with_space() {
        let mut d = Dialog::new_worktree(&projects(), 0, None, false, None);
        type_str(&mut d, "x");
        // Fields: Branch, Project, two toggles; then Cancel and Create.
        let mut seen = vec![d.focus];
        for _ in 0..6 {
            d.on_key(&key(Key::Tab));
            seen.push(d.focus);
        }
        assert_eq!(
            seen,
            [
                Focus::Field(0),
                Focus::Field(1),
                Focus::Field(2),
                Focus::Field(3),
                Focus::Button(0),
                Focus::Button(1),
                Focus::Field(0)
            ]
        );
        let shift_tab = KeyInput {
            key: Some(Key::Tab),
            text: None,
            mods: Mods::SHIFT,
        };
        d.on_key(&shift_tab);
        assert_eq!(d.focus, Focus::Button(1));
        d.focus = Focus::Field(2);
        assert_eq!(d.toggle_of("Open it when created"), Some(true));
        d.on_key(&typed(' '));
        assert_eq!(d.toggle_of("Open it when created"), Some(false));
        d.focus = Focus::Field(1);
        d.on_key(&key(Key::Right));
        assert_eq!(d.choice_of("Project"), Some(1));
        d.on_key(&key(Key::Right));
        assert_eq!(d.choice_of("Project"), Some(0), "wraps");
    }

    #[test]
    fn the_base_field_exists_only_when_the_daemon_takes_a_base() {
        let with = Dialog::new_worktree(&projects(), 0, Some("main"), true, None);
        assert_eq!(with.text_of("Base"), Some("main"));
        let without = Dialog::new_worktree(&projects(), 0, Some("main"), false, None);
        assert_eq!(without.text_of("Base"), None);
        let single = Dialog::new_worktree(&projects()[..1], 0, None, false, None);
        assert_eq!(
            single.choice_of("Project"),
            None,
            "one project needs no choice"
        );
    }

    #[test]
    fn the_folder_picker_filters_offers_to_create_and_marks_the_current_folder() {
        let folders = vec!["agents".to_string(), "wip".to_string()];
        let mut d = Dialog::folder_pick("/r/a/x", "x", Some("wip"), &folders);
        let labels = |d: &Dialog| {
            d.pick
                .as_ref()
                .unwrap()
                .items
                .iter()
                .map(|i| i.label.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(labels(&d), ["No folder", "agents", "wip"]);
        assert_eq!(d.pick.as_ref().unwrap().items[2].hint, "current");
        assert_eq!(d.primary(), Some(1));
        type_str(&mut d, "ag");
        assert_eq!(labels(&d), ["Create folder “ag”", "agents"]);
        type_str(&mut d, "ents");
        assert_eq!(labels(&d), ["agents"], "an exact match offers no duplicate");
        d.on_key(&key(Key::Backspace));
        d.on_key(&key(Key::Backspace));
        d.on_key(&key(Key::Backspace));
        d.on_key(&key(Key::Backspace));
        d.on_key(&key(Key::Backspace));
        d.on_key(&key(Key::Backspace));
        d.on_key(&key(Key::Backspace));
        assert_eq!(
            labels(&d),
            ["No folder", "agents", "wip"],
            "clearing the filter restores the list"
        );
        // Arrows move the list from the filter field; Enter picks.
        d.on_key(&key(Key::Down));
        assert_eq!(
            d.pick.as_ref().unwrap().chosen().map(|i| i.label.as_str()),
            Some("agents")
        );
        assert_eq!(d.on_key(&key(Key::Enter)), Step::Press(1));
        // With no current folder there is nothing to unfile.
        let d = Dialog::folder_pick("/r/a/x", "x", None, &folders);
        assert_eq!(d.pick.as_ref().unwrap().items.len(), 2);
        // No entry matches: the primary button is inert.
        let mut d = Dialog::template_pick("/r/a", &["rust-crate".to_string()]);
        type_str(&mut d, "zzz");
        assert_eq!(d.primary(), None);
    }

    #[test]
    fn the_pick_selection_wraps_and_stays_in_view() {
        let all: Vec<PickItem> = (0..20)
            .map(|i| PickItem {
                label: format!("f{i}"),
                hint: String::new(),
                value: PickValue::Folder(format!("f{i}")),
            })
            .collect();
        let mut p = Pick::new(all, false);
        p.step(-1);
        assert_eq!(p.selected, 19);
        assert_eq!(p.top, 19 + 1 - PICK_ROWS);
        p.step(1);
        assert_eq!((p.selected, p.top), (0, 0));
        p.step(PICK_ROWS as isize);
        assert_eq!(p.selected, PICK_ROWS);
        assert_eq!(p.top, 1);
    }

    #[test]
    fn rename_and_new_project_need_text() {
        let mut d = Dialog::rename(
            RenameTarget::Folder {
                repo_root: "/r".into(),
                name: "old".into(),
            },
            "old",
        );
        assert_eq!(d.title, "Rename folder");
        assert_eq!(d.text_of("Name"), Some("old"));
        assert_eq!(d.primary(), Some(1));
        d.on_key(&KeyInput {
            key: Some(Key::Char('a')),
            text: None,
            mods: Mods::CTRL,
        });
        d.on_key(&key(Key::Backspace));
        assert_eq!(d.text_of("Name"), Some(""));
        assert_eq!(d.primary(), None);
        let mut p = Dialog::new_project();
        assert_eq!(p.primary(), None);
        p.insert("/home/me/app", true);
        assert_eq!(p.primary(), Some(1));
    }

    #[test]
    fn copying_from_a_field_hands_the_text_to_the_shell() {
        let mut d = Dialog::new_project();
        d.insert("/p", true);
        d.on_key(&KeyInput {
            key: Some(Key::Char('a')),
            text: None,
            mods: Mods::CTRL,
        });
        assert_eq!(
            d.on_key(&KeyInput {
                key: Some(Key::Char('c')),
                text: None,
                mods: Mods::CTRL
            }),
            Step::Copy("/p".into())
        );
    }

    fn contains(outer: &Rect, r: &Rect) -> bool {
        r.x >= outer.x - 0.5
            && r.y >= outer.y - 0.5
            && r.x + r.w <= outer.x + outer.w + 0.5
            && r.y + r.h <= outer.y + outer.h + 0.5
    }

    fn overlaps(a: &Rect, b: &Rect) -> bool {
        a.x < b.x + b.w - 0.5
            && b.x < a.x + a.w - 0.5
            && a.y < b.y + b.h - 0.5
            && b.y < a.y + a.h - 0.5
    }

    #[test]
    fn wrapping_breaks_at_spaces_then_inside_a_word_and_loses_nothing() {
        assert_eq!(wrap_text("aaa bbb ccc", 7), ["aaa bbb", "ccc"]);
        assert_eq!(wrap_text("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap_text("", 5), [""]);
        let long = "one two path/with/a/very/long/name/that/never/fits end";
        for cols in [5, 9, 20, 80] {
            let joined: String = wrap_text(long, cols).concat().replace(' ', "");
            assert_eq!(joined, long.replace(' ', ""), "cols {cols}");
        }
    }

    #[test]
    fn what_a_confirmation_destroys_is_wrapped_never_cut() {
        let files: Vec<_> = (0..3)
            .map(|i| crate::surfaces::diff_bar::Discard {
                path: format!("crates/thegn-host/src/daemon/very/deep/module/file_{i}.rs"),
                untracked: false,
                blob: "b".into(),
            })
            .collect();
        let d = Dialog::confirm_discard("/home/demo/code/thegn/some-worktree", &files);
        for (w, h) in [(1600.0, 1000.0), (800.0, 600.0), (480.0, 480.0)] {
            for s in [1.0f32, 1.5, 2.65] {
                let g = d.geom(Rect::new(0.0, 0.0, w * s, h * s), s);
                assert_eq!(g.lines.len(), g.text.len());
                let all = g.text.join(" ");
                assert!(all.contains("This cannot be undone."), "{w}x{h}@{s}: {all}");
                assert!(
                    all.contains("will be discarded:"),
                    "{w}x{h}@{s}: the sentence that says what is destroyed: {all}"
                );
                assert!(!all.contains('…'), "{w}x{h}@{s}: nothing was cut: {all}");
                for f in &files {
                    assert!(
                        g.text
                            .concat()
                            .replace(' ', "")
                            .contains(&f.path.replace(' ', "")),
                        "{w}x{h}@{s}: {} in full",
                        f.path
                    );
                }
            }
        }
    }

    #[test]
    fn every_dialog_fits_its_window_without_overlaps_at_every_size_and_scale() {
        let many: Vec<String> = (0..30).map(|i| format!("folder-{i}")).collect();
        let dialogs = vec![
            Dialog::new_worktree(&projects(), 0, Some("main"), true, Some("rust-crate")),
            Dialog::close_worktree("/r/a/x", "tg/x", 2),
            Dialog::remove_project("/r/a", "a"),
            Dialog::confirm_discard(
                "/home/demo/code/thegn/a-worktree-with-a-rather-long-name",
                &(0..9)
                    .map(|i| crate::surfaces::diff_bar::Discard {
                        path: format!("crates/thegn-host/src/daemon/very/deep/module/file_{i}.rs"),
                        untracked: i == 2,
                        blob: "b".into(),
                    })
                    .collect::<Vec<_>>(),
            ),
            Dialog::confirm_cancel_run("/r/a/x", "123456789", "ci / test and a long workflow name"),
            Dialog::confirm_kill_session("agent-2c91-with-a-long-session-identifier"),
            Dialog::confirm_delete_worktree("/r/a/a-worktree-with-a-rather-long-name", "tg/x", 3),
            Dialog::new_project(),
            Dialog::folder_pick("/r/a/x", "x", Some("wip"), &many),
        ];
        for d in &dialogs {
            for (w, h) in [
                (1600.0, 1000.0),
                (800.0, 500.0),
                (480.0, 360.0),
                (320.0, 260.0),
            ] {
                for s in [1.0f32, 1.5, 2.65] {
                    let win = Rect::new(0.0, 0.0, w * s, h * s);
                    let g = d.geom(win, s);
                    assert!(
                        contains(&win, &g.panel),
                        "{} {w}x{h}@{s}: panel {:?}",
                        d.title,
                        g.panel
                    );
                    let mut parts: Vec<Rect> = vec![g.title, g.status];
                    parts.extend(g.lines.iter().copied());
                    parts.extend(g.fields.iter().map(|f| f.1));
                    parts.extend(g.buttons.iter().copied());
                    if let Some(l) = &g.list {
                        parts.extend(l.rows.iter().copied());
                        assert!(!l.rows.is_empty(), "{} keeps at least a row", d.title);
                    }
                    // The window is only ever too short for the box itself in the
                    // smallest cases; everything is inside the box when it fits.
                    if g.panel.h > 0.0 && h >= 500.0 {
                        for p in &parts {
                            assert!(
                                contains(&g.panel, p),
                                "{} {w}x{h}@{s}: {p:?} outside {:?}",
                                d.title,
                                g.panel
                            );
                        }
                        for (i, a) in parts.iter().enumerate() {
                            for b in &parts[i + 1..] {
                                assert!(
                                    !overlaps(a, b),
                                    "{} {w}x{h}@{s}: {a:?} overlaps {b:?}",
                                    d.title
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn the_buttons_share_the_row_equally_and_cancel_is_first() {
        let d = Dialog::close_worktree("/r/a/x", "tg/x", 0);
        let g = d.geom(Rect::new(0.0, 0.0, 1600.0, 1000.0), 1.0);
        assert_eq!(g.buttons.len(), 3);
        assert!(g.buttons[0].x < g.buttons[1].x && g.buttons[1].x < g.buttons[2].x);
        assert!((g.buttons[0].w - g.buttons[2].w).abs() < 1.0);
        assert!(
            g.buttons.iter().all(|b| b.y == g.buttons[0].y),
            "one row when it fits"
        );
    }

    #[test]
    fn a_narrow_window_stacks_the_buttons_instead_of_cutting_their_labels() {
        let d = Dialog::close_worktree("/r/a/x", "tg/x", 0);
        for s in [1.0f32, 2.0, 2.65] {
            // 360 logical px: the width the three labels used to truncate at.
            let win = Rect::new(0.0, 0.0, 360.0 * s, 700.0 * s);
            let g = d.geom(win, s);
            assert!(
                g.buttons.windows(2).all(|w| w[1].y > w[0].y + w[0].h - 0.5),
                "{s}: stacked top to bottom, not overlapping: {:?}",
                g.buttons
            );
            assert!(
                g.buttons
                    .iter()
                    .all(|b| (b.x - g.buttons[0].x).abs() < 0.5
                        && (b.w - g.buttons[0].w).abs() < 0.5),
                "{s}: all full width"
            );
            for (b, r) in d.buttons.iter().zip(&g.buttons) {
                assert!(
                    r.w >= button_min_w(b) * s,
                    "{s}: {} gets {} for {}",
                    b.label,
                    r.w,
                    button_min_w(b) * s
                );
                assert!(contains(&g.panel, r), "{s}: {r:?} inside {:?}", g.panel);
            }
        }
    }

    #[test]
    fn the_close_dialog_stacks_without_overlap_in_a_360_by_247_window() {
        // The pixel golden's window: 955x654 physical at 2.65, a short and narrow one.
        let mut d = Dialog::close_worktree("/r/a/x", "tg/x", 4);
        let win = Rect::new(0.0, 0.0, 955.0, 654.0);
        let g = d.geom(win, 2.65);
        let mut parts: Vec<Rect> = g.lines.clone();
        parts.push(g.title);
        parts.extend(g.buttons.iter().copied());
        for p in &parts {
            assert!(contains(&g.panel, p), "{p:?} outside {:?}", g.panel);
        }
        for (i, a) in parts.iter().enumerate() {
            for b in &parts[i + 1..] {
                assert!(!overlaps(a, b), "{a:?} overlaps {b:?}");
            }
        }
        // A refusal takes its row back (and the box grows or clamps to the window).
        d.error = Some("refused".into());
        assert!(d.geom(win, 2.65).status.h > 0.0);
    }

    #[test]
    fn no_dialog_shows_a_label_in_less_than_it_needs_at_any_width() {
        let many: Vec<String> = (0..4).map(|i| format!("folder-{i}")).collect();
        let dialogs = vec![
            Dialog::new_worktree(&projects(), 0, Some("main"), true, Some("rust-crate")),
            Dialog::close_worktree("/r/a/x", "tg/x", 2),
            Dialog::remove_project("/r/a", "a"),
            Dialog::new_project(),
            Dialog::folder_pick("/r/a/x", "x", Some("wip"), &many),
        ];
        for d in &dialogs {
            for logical_w in (200..=700).step_by(20) {
                let s = 1.0f32;
                let g = d.geom(Rect::new(0.0, 0.0, logical_w as f32 * s, 900.0 * s), s);
                for (b, r) in d.buttons.iter().zip(&g.buttons) {
                    // Below this the box itself is narrower than one label: nothing to stack.
                    let alone = button_min_w(b) * s + 2.0 * PAD * s + 32.0 * s;
                    assert!(
                        r.w >= button_min_w(b) * s || (logical_w as f32) < alone,
                        "{} @{logical_w}: {} gets {}",
                        d.title,
                        b.label,
                        r.w
                    );
                }
            }
        }
    }

    #[test]
    fn two_short_buttons_keep_their_row_where_three_long_ones_would_stack() {
        let narrow = Rect::new(0.0, 0.0, 400.0, 700.0);
        let two = Dialog::remove_project("/r/a", "a").geom(narrow, 1.0);
        assert_eq!(two.buttons[0].y, two.buttons[1].y);
        let three = Dialog::close_worktree("/r/a/x", "tg/x", 0)
            .geom(Rect::new(0.0, 0.0, 330.0, 700.0), 1.0);
        assert!(three.buttons[1].y > three.buttons[0].y);
    }
}
