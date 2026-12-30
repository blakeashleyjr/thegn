//! The sidebar's behaviour beyond moving the selection: creating, closing,
//! filing, renaming, pinning and reordering worktrees and projects, the
//! filter-as-you-type line, the row context menu, and the dialogs they use.
//!
//! This is the one place that knows which of those the connected daemon can
//! do. Two ride verbs it has (`worktrees.create`, `folders.assign`); the rest
//! need `sidebar.v1`. An action the daemon cannot do is refused up front with
//! the verb it needs ([`App::refuse`]), never sent to fail.
//!
//! Everything that takes the keyboard or the pointer while a dialog or menu is
//! open goes through [`App::overlay_key`], [`App::overlay_press`],
//! [`App::overlay_move`] and [`App::overlay_wheel`]: the app calls them first
//! and they say whether they consumed the event.

use thegn_term::input::Key;
use thegn_ui_core::prefs::{MAX_KEY_LEN, MAX_KEYS};

use super::dialog::{Dialog, Focus as DialogFocus, PickValue, Purpose, Step, branch_problem};
use super::menu::{Menu, MenuAction, MenuItem, MenuStep};
use super::search::{KeyEdit, edit_for_key};
use super::{App, Drag, Effect, Focus, KeyInput, PointerButton};
use crate::actions::{IN_BROWSER, SidebarKey, UiAction, hints};
use crate::hit::Hit;
use crate::layout;
use crate::model::{RowKey, RowKind, repo_name};
use crate::net::{Affects, NetCmd, RenameTarget, SidebarCmd, SidebarOp};
use crate::sidebar_state::{
    MovePlan, Refusal, SidebarDetail, next_attention, plan_drop, plan_step,
};
use crate::ui::hash::InputHasher;
use crate::ui::text_input::{Edit, TextInput};

/// A worktree about to be created: open it once the daemon lists it.
#[derive(Clone, Debug)]
struct OpenAfter {
    repo_root: String,
    branch: String,
    /// The path the daemon answered with, when it did.
    path: Option<String>,
    open: bool,
    shell: bool,
}

/// A row being dragged.
#[derive(Clone, Debug)]
pub(super) struct RowDrag {
    from: usize,
    press_y: f32,
    active: bool,
    over: Option<usize>,
    plan: Option<Result<MovePlan, Refusal>>,
}

/// What the view draws of a drag in progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DragView {
    /// The row being dragged.
    pub from: usize,
    /// The row under the pointer.
    pub over: Option<usize>,
    /// Whether releasing here would move it.
    pub ok: bool,
}

/// The sidebar's own state.
#[derive(Debug, Default)]
pub struct SidebarUi {
    /// The daemon's `sidebar` topic, once published.
    pub detail: Option<SidebarDetail>,
    /// The filter line.
    pub filter: TextInput,
    /// The filter line has the keyboard.
    pub filter_editing: bool,
    next_op: u64,
    /// The request the open dialog waits for.
    pending: Option<u64>,
    open_after: Option<OpenAfter>,
    pub(super) drag: Option<RowDrag>,
}

/// What a worktree-targeting action acts on.
struct Target {
    path: String,
    branch: String,
    repo_root: String,
    folder: Option<String>,
    pinned: bool,
    dirty: u32,
}

fn is_home(branch: &str) -> bool {
    branch == "main" || branch == "master"
}

/// The verb and phrase of an action the daemon may not support.
fn needs(verb: &str) -> String {
    format!("needs {verb} (sidebar.v1)")
}

fn busy_label(cmd: &SidebarCmd) -> &'static str {
    match cmd {
        SidebarCmd::CreateWorktree { .. } => "Creating worktree…",
        SidebarCmd::AssignFolder { .. } => "Moving…",
        SidebarCmd::RemoveWorktree { .. } => "Closing worktree…",
        SidebarCmd::Rename { .. } => "Renaming…",
        SidebarCmd::Pin { .. } => "Pinning…",
        SidebarCmd::Move(_) => "Moving…",
        SidebarCmd::AddProject { .. } => "Adding project…",
        SidebarCmd::RemoveProject { .. } => "Removing project…",
    }
}

impl App {
    // ---- what is open --------------------------------------------------------

    /// Whether a dialog or menu is open (it owns every key and click).
    pub fn overlay_open(&self) -> bool {
        self.dialog.is_some() || self.menu.is_some()
    }

    /// A hash of what the dialog's or menu's hit regions depend on, so a map
    /// painted for one is never taken for the other's.
    pub fn overlay_stamp(&self) -> u64 {
        let mut h = InputHasher::new();
        if let Some(d) = &self.dialog {
            h.put(&(d.lines.len(), d.fields.len(), d.buttons.len()));
            // A dialog taller than its window scrolls to its focus.
            h.put(&d.focus);
            h.put(&d.pick.as_ref().map(|p| (p.items.len(), p.top, p.selected)));
        }
        if let Some(m) = &self.menu {
            h.f32(m.anchor.0).f32(m.anchor.1).put(&m.items.len());
        }
        h.finish()
    }

    /// The element of the dialog that has the keyboard, as a hit (for the
    /// focus ring).
    pub fn overlay_focus(&self) -> Option<Hit> {
        let d = self.dialog.as_ref()?;
        Some(match d.focus {
            DialogFocus::Field(i) => Hit::DialogField(i),
            DialogFocus::Button(i) => Hit::DialogButton(i),
            DialogFocus::List => {
                let g = d.geom(self.layout().window, self.scale);
                let first = g.list.as_ref().map_or(0, |l| l.first);
                Hit::DialogItem(
                    d.pick
                        .as_ref()
                        .map_or(0, |p| p.selected)
                        .saturating_sub(first),
                )
            }
        })
    }

    /// The filter line is showing (typing in it, or holding a filter).
    pub fn filter_active(&self) -> bool {
        self.sb.filter_editing || !self.sb.filter.text().is_empty()
    }

    /// What the view draws of a drag in progress.
    pub fn drag_view(&self) -> Option<DragView> {
        let d = self.sb.drag.as_ref().filter(|d| d.active)?;
        Some(DragView {
            from: d.from,
            over: d.over,
            ok: matches!(d.plan, Some(Ok(_))),
        })
    }

    /// Whether the daemon publishes the sidebar's detail (badges, pins, folders).
    pub fn sidebar_detail_available(&self) -> bool {
        self.sb.detail.is_some()
    }

    // ---- capability --------------------------------------------------------------

    /// Say why `what` cannot be done on this daemon.
    fn refuse(&mut self, what: &str, verb: &str) {
        self.notice = Some(format!(
            "{what} is not available on this daemon ({})",
            needs(verb)
        ));
        self.damage.statusbar = true;
        self.urgent = true;
    }

    fn say(&mut self, text: String) {
        self.notice = Some(text);
        self.damage.statusbar = true;
        self.urgent = true;
    }

    /// Pin or unpin a worktree for this seat: saved with the client's
    /// settings, never sent to the daemon.
    fn toggle_seat_pin(&mut self, path: String, on: bool, fx: &mut Vec<Effect>) {
        let pins = &mut self.surfaces.prefs.pinned_worktrees;
        if !on {
            pins.retain(|p| *p != path);
        } else if !pins.contains(&path) {
            // What the settings file would refuse to load is not added.
            if path.len() > MAX_KEY_LEN {
                return self.say("that worktree's path is too long to pin".into());
            }
            if pins.len() >= MAX_KEYS {
                return self.say(format!("cannot pin more than {MAX_KEYS} worktrees"));
            }
            pins.push(path.clone());
        }
        fx.push(Effect::PersistConfig {
            cfg: Box::new(self.surfaces.prefs.clone()),
            edited: None,
        });
        self.rebuild_rows();
        self.say(SidebarCmd::Pin { path, on }.done_label());
    }

    // ---- targets -----------------------------------------------------------------

    fn selected_index(&self) -> Option<usize> {
        let s = self.selected.as_ref()?;
        self.rows.iter().position(|r| &r.key == s)
    }

    fn target_worktree(&self) -> Option<Target> {
        let path = match self.selected.as_ref() {
            Some(RowKey::Worktree(p)) => Some(p.clone()),
            _ => self.panel_worktree(),
        }?;
        let w = self.worktrees.iter().find(|w| w.path == path)?;
        let d = self.sb.detail.as_ref().and_then(|d| d.get(&path));
        let pinned =
            d.is_some_and(|d| d.pinned) || self.surfaces.prefs.pinned_worktrees.contains(&path);
        Some(Target {
            branch: w.branch.clone(),
            repo_root: w.repo_root.clone(),
            folder: d.and_then(|d| d.folder.clone()),
            pinned,
            dirty: d.map_or(0, |d| d.dirty),
            path,
        })
    }

    fn target_repo(&self) -> Option<String> {
        let here = match self.selected.as_ref() {
            Some(RowKey::Repo(r)) | Some(RowKey::Folder(r, _)) => Some(r.clone()),
            _ => self.target_worktree().map(|t| t.repo_root),
        };
        here.or_else(|| self.worktrees.first().map(|w| w.repo_root.clone()))
    }

    /// The projects, by name: `(root, name)`.
    fn projects(&self) -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = self
            .worktrees
            .iter()
            .map(|w| (w.repo_root.clone(), repo_name(&w.repo_root).to_string()))
            .collect();
        v.sort_by(|a, b| (a.1.to_lowercase(), &a.0).cmp(&(b.1.to_lowercase(), &b.0)));
        v.dedup();
        v
    }

    // ---- actions -----------------------------------------------------------------

    /// The actions of the sidebar that carry state of their own.
    pub(super) fn dispatch_sidebar(&mut self, action: UiAction, fx: &mut Vec<Effect>) {
        let v1 = self.daemon_features.sidebar_v1;
        match action {
            UiAction::NewWorktree => self.new_worktree(None, None, fx),
            UiAction::BranchWorktree => {
                if !v1 {
                    return self.refuse("Branching off a worktree", "worktrees.create with a base");
                }
                match self.target_worktree() {
                    Some(t) => self.new_worktree(Some(t.branch), None, fx),
                    None => self.say("select a worktree to branch off".into()),
                }
            }
            UiAction::NewWorktreeFromTemplate => {
                if !v1 {
                    return self.refuse("New worktree from a template", "worktree templates");
                }
                let templates = self
                    .sb
                    .detail
                    .as_ref()
                    .map(|d| d.templates.clone())
                    .unwrap_or_default();
                if templates.is_empty() {
                    return self.say("No [[worktree_templates]] configured".into());
                }
                match self.target_repo() {
                    Some(root) => self.open_dialog(Dialog::template_pick(&root, &templates)),
                    None => self.say("add a project first".into()),
                }
            }
            UiAction::NewProject => {
                if !v1 {
                    return self.refuse("Adding a project", "workspaces.add");
                }
                self.open_dialog(Dialog::new_project());
            }
            UiAction::DeleteProject => {
                if !v1 {
                    return self.refuse("Removing a project", "workspaces.remove");
                }
                match self.target_repo() {
                    Some(root) => self.open_dialog(Dialog::remove_project(&root, repo_name(&root))),
                    None => self.say("no project to remove".into()),
                }
            }
            UiAction::CloseWorktree => {
                if !v1 {
                    return self.refuse("Closing a worktree", "worktrees.remove");
                }
                match self.target_worktree() {
                    Some(t) if is_home(&t.branch) => {
                        self.say(format!("{} is the home worktree: it stays", t.branch))
                    }
                    Some(t) => {
                        self.open_dialog(Dialog::close_worktree(&t.path, &t.branch, t.dirty))
                    }
                    None => self.say("select a worktree to close".into()),
                }
            }
            UiAction::MoveWorktreeToFolder => match self.target_worktree() {
                Some(t) if is_home(&t.branch) => {
                    self.say("home stays at the top of its project".into())
                }
                Some(t) => {
                    let mut folders: Vec<String> = self
                        .sb
                        .detail
                        .as_ref()
                        .map(|d| {
                            d.folders
                                .iter()
                                .filter(|f| f.repo_root == t.repo_root)
                                .map(|f| f.name.clone())
                                .collect()
                        })
                        .unwrap_or_default();
                    folders.dedup();
                    let name = t.path.rsplit('/').next().unwrap_or(&t.path).to_string();
                    self.open_dialog(Dialog::folder_pick(
                        &t.path,
                        &name,
                        t.folder.as_deref(),
                        &folders,
                    ));
                }
                None => self.say("select a worktree to file".into()),
            },
            UiAction::MoveItemUp | UiAction::MoveItemDown => {
                if !v1 {
                    return self.refuse("Reordering", "sidebar.reorder");
                }
                let up = action == UiAction::MoveItemUp;
                match self.selected_index().map(|i| plan_step(&self.rows, i, up)) {
                    Some(Ok(plan)) => self.send_op(SidebarCmd::Move(plan), false, fx),
                    Some(Err(Refusal::NoChange)) => self.say(if up {
                        "already at the top".into()
                    } else {
                        "already at the bottom".into()
                    }),
                    Some(Err(r)) => self.say(r.why().to_string()),
                    None => {}
                }
            }
            UiAction::RenameItem => {
                if !v1 {
                    return self.refuse("Renaming", "worktrees.rename");
                }
                let dialog = match self.selected.clone() {
                    Some(RowKey::Worktree(p)) => self
                        .worktrees
                        .iter()
                        .find(|w| w.path == p)
                        .map(|w| Dialog::rename(RenameTarget::Worktree(p.clone()), &w.branch)),
                    Some(RowKey::Folder(root, name)) => Some(Dialog::rename(
                        RenameTarget::Folder {
                            repo_root: root,
                            name: name.clone(),
                        },
                        &name,
                    )),
                    Some(RowKey::Repo(root)) => Some(Dialog::rename(
                        RenameTarget::Project(root.clone()),
                        repo_name(&root),
                    )),
                    _ => None,
                };
                match dialog {
                    Some(d) => self.open_dialog(d),
                    None => self.say("select a worktree, folder or project to rename".into()),
                }
            }
            UiAction::TogglePin => match self.target_worktree() {
                // The demo's fake daemon keeps its seeded pins in its own detail.
                Some(t) if self.demo => self.send_op(
                    SidebarCmd::Pin {
                        path: t.path,
                        on: !t.pinned,
                    },
                    false,
                    fx,
                ),
                Some(t) => self.toggle_seat_pin(t.path, !t.pinned, fx),
                None => self.say("select a worktree to pin".into()),
            },
            UiAction::SidebarFilter => self.start_filter(),
            UiAction::SidebarMenu => self.open_menu_at_selection(fx),
            UiAction::CopyWorktreePath => match self.target_worktree() {
                Some(t) => {
                    self.say(format!("copied {}", t.path));
                    fx.push(Effect::WriteClipboard(t.path));
                }
                None => self.say("select a worktree to copy".into()),
            },
            _ => {}
        }
    }

    /// The palette's entries for the sidebar: the actions, and one "go to"
    /// per project.
    pub(super) fn sidebar_palette_actions(&self) -> Vec<UiAction> {
        vec![
            UiAction::NewWorktree,
            UiAction::NewWorktreeFromTemplate,
            UiAction::BranchWorktree,
            UiAction::CloseWorktree,
            UiAction::MoveWorktreeToFolder,
            UiAction::RenameItem,
            UiAction::TogglePin,
            UiAction::MoveItemUp,
            UiAction::MoveItemDown,
            UiAction::NewProject,
            UiAction::DeleteProject,
            UiAction::SidebarFilter,
            UiAction::SidebarMenu,
            UiAction::CopyWorktreePath,
        ]
    }

    fn new_worktree(
        &mut self,
        base: Option<String>,
        template: Option<&str>,
        _fx: &mut Vec<Effect>,
    ) {
        let projects = self.projects();
        let Some(root) = self.target_repo() else {
            return self.say("add a project first (New project)".into());
        };
        let current = projects.iter().position(|p| p.0 == root).unwrap_or(0);
        let d = Dialog::new_worktree(
            &projects,
            current,
            base.as_deref(),
            self.daemon_features.sidebar_v1,
            template,
        );
        self.open_dialog(d);
    }

    // ---- dialogs -------------------------------------------------------------------

    pub(super) fn open_dialog(&mut self, d: Dialog) {
        if self.pair.is_some() {
            return;
        }
        self.palette = None;
        self.menu = None;
        self.sb.pending = None;
        self.dialog = Some(d);
        self.motion.palette_opened(self.now);
        self.input_chrome();
    }

    pub(super) fn close_dialog(&mut self) {
        if self.dialog.take().is_some() {
            self.sb.pending = None;
            self.input_chrome();
        }
    }

    pub(super) fn dialog_key(&mut self, k: &KeyInput, fx: &mut Vec<Effect>) {
        let Some(d) = self.dialog.as_mut() else {
            return;
        };
        let step = d.on_key(k);
        self.dialog_step(step, fx);
    }

    fn dialog_step(&mut self, step: Step, fx: &mut Vec<Effect>) {
        match step {
            Step::Idle => {}
            Step::Changed => self.input_chrome(),
            Step::Cancel => self.close_dialog(),
            Step::Copy(t) => {
                fx.push(Effect::WriteClipboard(t));
                self.input_chrome();
            }
            Step::Paste => fx.push(Effect::ReadClipboard),
            Step::Press(0) => self.close_dialog(),
            Step::Press(i) => self.dialog_press(i, fx),
        }
    }

    /// A button other than Cancel was pressed: build the request its purpose
    /// calls for and send it, leaving the dialog waiting for the answer.
    fn dialog_press(&mut self, i: usize, fx: &mut Vec<Effect>) {
        let Some(d) = self.dialog.clone() else { return };
        let fail = |app: &mut Self, why: &str| {
            if let Some(d) = app.dialog.as_mut() {
                d.fail(why.to_string());
            }
            app.input_chrome();
        };
        if let Purpose::CloseWorktree { path } = &d.purpose
            && i == 2
        {
            let (branch, unpushed) = self
                .rows
                .iter()
                .find_map(|row| match &row.kind {
                    RowKind::Worktree {
                        path: p,
                        branch,
                        badges,
                        ..
                    } if p == path => Some((branch.clone(), badges.ahead as usize)),
                    _ => None,
                })
                .unwrap_or_else(|| ("unknown".into(), 0));
            self.close_dialog();
            self.open_dialog(Dialog::confirm_delete_worktree(path, &branch, unpushed));
            return;
        }
        if let Purpose::GitSync { worktree, op, .. } = &d.purpose {
            if i == 1 {
                self.close_dialog();
                self.start_sync(worktree.clone(), *op, fx);
            }
            return;
        }
        if let Purpose::ExportCast { .. } = &d.purpose {
            if i == 1 {
                self.confirm_cast_export(&d.purpose, fx);
            }
            return;
        }
        if let Purpose::DiscardFiles { worktree, files } = &d.purpose {
            if i == 1 {
                self.send_discard(worktree.clone(), files.clone(), fx);
            }
            return;
        }
        if let Purpose::CancelCiRun { worktree, run_id } = &d.purpose {
            if i == 1 {
                self.send_ci_cancel(worktree.clone(), run_id.clone(), fx);
            }
            return;
        }
        if let Purpose::SandboxProfile {
            worktree,
            branch,
            current,
        } = &d.purpose
        {
            if i == 1 {
                let (worktree, branch, current) =
                    (worktree.clone(), branch.clone(), current.clone());
                let label = d.choice_text("Profile").unwrap_or_default().to_string();
                self.close_dialog();
                self.sandbox_chosen(worktree, branch, current, &label, fx);
            }
            return;
        }
        if let Purpose::SandboxConfirm { worktree, args } = &d.purpose {
            if i == 1 {
                let (worktree, args) = (worktree.clone(), args.clone());
                self.close_dialog();
                self.send_sandbox_profile(worktree, args, fx);
            }
            return;
        }
        if let Purpose::KillSession { session } = &d.purpose {
            if i == 1 {
                let session = session.clone();
                self.close_dialog();
                fx.push(Effect::Net(NetCmd::Kill { session }));
            }
            return;
        }
        if matches!(
            d.purpose,
            Purpose::PasteRegister | Purpose::YankRegister { .. }
        ) {
            if i == 1 && self.register_chosen(&d, fx) {
                self.close_dialog();
            }
            return;
        }
        let cmd = match &d.purpose {
            Purpose::NewWorktree { roots, template } => {
                let branch = d.text_of("Branch").unwrap_or("").trim().to_string();
                if let Some(why) = branch_problem(&branch) {
                    return fail(self, why);
                }
                let Some(root) = roots
                    .get(d.choice_of("Project").unwrap_or(0))
                    .or(roots.first())
                    .cloned()
                else {
                    return fail(self, "there is no project to create it in");
                };
                let base = d
                    .text_of("Base")
                    .map(str::trim)
                    .filter(|b| !b.is_empty())
                    .map(str::to_string);
                self.sb.open_after = Some(OpenAfter {
                    repo_root: root.clone(),
                    branch: branch.clone(),
                    path: None,
                    open: d.toggle_of("Open it when created").unwrap_or(false),
                    shell: d.toggle_of("Start a shell in it").unwrap_or(false),
                });
                SidebarCmd::CreateWorktree {
                    repo_root: root,
                    branch,
                    base,
                    template: template.clone(),
                }
            }
            Purpose::CloseWorktree { path } => SidebarCmd::RemoveWorktree {
                path: path.clone(),
                delete_files: false,
            },
            Purpose::DeleteWorktree { path } => SidebarCmd::RemoveWorktree {
                path: path.clone(),
                delete_files: true,
            },
            Purpose::RemoveProject { root } => SidebarCmd::RemoveProject { root: root.clone() },
            Purpose::NewProject => SidebarCmd::AddProject {
                path: d.text_of("Directory").unwrap_or("").trim().to_string(),
            },
            Purpose::Rename(target) => SidebarCmd::Rename {
                target: target.clone(),
                to: d.text_of("Name").unwrap_or("").trim().to_string(),
            },
            Purpose::FolderPick { worktree } => {
                let folder = match d
                    .pick
                    .as_ref()
                    .and_then(|p| p.chosen())
                    .map(|c| c.value.clone())
                {
                    Some(PickValue::Folder(n) | PickValue::NewFolder(n)) => Some(n),
                    Some(PickValue::Unfile) => None,
                    _ => return fail(self, "choose a folder"),
                };
                SidebarCmd::AssignFolder {
                    worktree: worktree.clone(),
                    folder,
                }
            }
            Purpose::TemplatePick { repo_root } => {
                let Some(PickValue::Template(t)) = d
                    .pick
                    .as_ref()
                    .and_then(|p| p.chosen())
                    .map(|c| c.value.clone())
                else {
                    return fail(self, "choose a template");
                };
                let projects = self.projects();
                let current = projects.iter().position(|p| &p.0 == repo_root).unwrap_or(0);
                let next = Dialog::new_worktree(
                    &projects,
                    current,
                    None,
                    self.daemon_features.sidebar_v1,
                    Some(&t),
                );
                self.open_dialog(next);
                return;
            }
            // Handled above: a sync confirmation never builds a sidebar command.
            Purpose::GitSync { .. } => return,
            // Handled above: confirmation only sends NetCmd::Kill on button 1.
            Purpose::KillSession { .. } => return,
            // Handled above: a discard dialog never builds a sidebar command.
            Purpose::DiscardFiles { .. }
            | Purpose::DiscardReport
            | Purpose::InfoReport
            | Purpose::CancelCiRun { .. } => {
                return;
            }
            Purpose::ExportCast { .. } => return,
            // Handled above: a register picker never builds a sidebar command.
            Purpose::PasteRegister | Purpose::YankRegister { .. } => return,
            // Handled above: the profile pick is a catalog action, not a sidebar one.
            Purpose::SandboxProfile { .. } | Purpose::SandboxConfirm { .. } => return,
        };
        self.send_op(cmd, true, fx);
    }

    /// Send `cmd`. From a dialog the dialog goes in flight and waits for the
    /// answer; otherwise the answer is a status line.
    fn send_op(&mut self, cmd: SidebarCmd, from_dialog: bool, fx: &mut Vec<Effect>) {
        // The last change's reply was lost: do not send another until the
        // lists have been re-read (it may already have happened).
        if self.outcome_blocks(Affects::Sidebar) {
            return;
        }
        if cmd.needs_sidebar_v1() && !self.daemon_features.sidebar_v1 {
            let (what, verb) = ("That", cmd.verb());
            if from_dialog && let Some(d) = self.dialog.as_mut() {
                d.fail(format!("{what} {}", needs(verb)));
                self.input_chrome();
            } else {
                self.refuse(what, verb);
            }
            return;
        }
        self.sb.next_op += 1;
        let id = self.sb.next_op;
        if from_dialog && let Some(d) = self.dialog.as_mut() {
            d.begin(busy_label(&cmd));
            self.sb.pending = Some(id);
            self.input_chrome();
        }
        fx.push(Effect::Net(NetCmd::Sidebar(SidebarOp { id, cmd })));
    }

    /// A sidebar request finished.
    pub(super) fn on_sidebar_result(
        &mut self,
        id: u64,
        what: String,
        result: Result<Option<String>, String>,
        fx: &mut Vec<Effect>,
    ) {
        let waiting = self.sb.pending == Some(id);
        match result {
            Ok(created) => {
                if waiting {
                    self.sb.pending = None;
                    self.dialog = None;
                    self.input_chrome();
                }
                if let (Some(path), Some(a)) = (created, self.sb.open_after.as_mut()) {
                    a.path = Some(path);
                }
                self.say(what);
                self.try_open_after(fx);
            }
            Err(why) => {
                self.sb.open_after = None;
                if waiting && let Some(d) = self.dialog.as_mut() {
                    self.sb.pending = None;
                    d.fail(why);
                    self.input_chrome();
                } else {
                    self.say(why);
                }
            }
        }
    }

    /// Open the worktree just created, once the daemon lists it.
    pub(super) fn try_open_after(&mut self, fx: &mut Vec<Effect>) {
        let Some(a) = self.sb.open_after.clone() else {
            return;
        };
        let found = self
            .worktrees
            .iter()
            .find(|w| {
                a.path.as_deref() == Some(w.path.as_str())
                    || (w.repo_root == a.repo_root && w.branch == a.branch)
            })
            .map(|w| w.path.clone());
        let Some(path) = found else { return };
        self.sb.open_after = None;
        if a.shell {
            self.open_shell(Some(path.clone()), None, fx);
        }
        if a.open || a.shell {
            self.select(RowKey::Worktree(path.clone()), fx);
        }
        if a.open && !a.shell {
            self.show_worktree(&path, fx);
        }
    }

    /// `attention-next` with no pane to jump to: show the next worktree whose
    /// attention tier asks for the user. `false` when none does.
    pub(super) fn attention_worktree(&mut self, fx: &mut Vec<Effect>) -> bool {
        let from = self.panel_worktree();
        let Some(path) = next_attention(&self.rows, from.as_deref()) else {
            return false;
        };
        self.say(format!(
            "needs you: {}",
            path.rsplit('/').next().unwrap_or(&path)
        ));
        self.show_worktree(&path, fx);
        true
    }

    // ---- the filter line ---------------------------------------------------------------

    /// Open the filter line and give it the keyboard.
    pub(super) fn start_filter(&mut self) {
        if self.session.zoom() == thegn_ui_core::center::Grow::Fullscreen {
            // A fullscreen pane takes the window: no sidebar to filter.
            return;
        }
        if !self.sidebar_visible {
            self.sidebar_visible = true;
            self.geometry();
        }
        self.focus = Focus::Sidebar;
        self.sb.filter_editing = true;
        self.input_chrome();
    }

    pub(super) fn clear_filter(&mut self, fx: &mut Vec<Effect>) {
        self.sb.filter = TextInput::new();
        self.sb.filter_editing = false;
        self.filter_changed(fx);
    }

    /// The filter's text changed: rows are rebuilt and the selection moves to
    /// the first match when the one it was on is filtered out.
    fn filter_changed(&mut self, fx: &mut Vec<Effect>) {
        self.rebuild_rows();
        let gone = self
            .selected
            .as_ref()
            .is_none_or(|s| !self.rows.iter().any(|r| &r.key == s));
        let first = self
            .rows
            .iter()
            .find(|r| matches!(r.kind, RowKind::Worktree { .. }))
            .map(|r| r.key.clone());
        if let (true, Some(key)) = (gone, first) {
            self.select(key, fx);
        }
        self.scroll = 0.0;
        self.scroll_target = 0.0;
        self.input_chrome();
    }

    fn filter_key(&mut self, k: &KeyInput, fx: &mut Vec<Effect>) {
        match k.key {
            Some(Key::Escape) => self.clear_filter(fx),
            Some(Key::Enter) => {
                self.sb.filter_editing = false;
                self.input_chrome();
            }
            Some(Key::Down) => self.dispatch(UiAction::Sidebar(SidebarKey::Down), fx),
            Some(Key::Up) => self.dispatch(UiAction::Sidebar(SidebarKey::Up), fx),
            _ => match edit_for_key(k) {
                Some(KeyEdit::Paste) => fx.push(Effect::ReadClipboard),
                Some(KeyEdit::Edit(e)) => self.filter_edit(e, fx),
                None => {}
            },
        }
    }

    fn filter_edit(&mut self, e: Edit, fx: &mut Vec<Effect>) {
        let out = self.sb.filter.apply(e);
        if let Some(t) = out.clipboard {
            fx.push(Effect::WriteClipboard(t));
        }
        if out.changed {
            self.filter_changed(fx);
        } else {
            self.input_chrome();
        }
    }

    // ---- keyboard and text -------------------------------------------------------------

    /// Offer a key to the open dialog or menu, a drag in progress and the
    /// filter line. `true`: consumed.
    pub(super) fn overlay_key(&mut self, k: &KeyInput, fx: &mut Vec<Effect>) -> bool {
        if self.dialog.is_some() {
            self.dialog_key(k, fx);
            return true;
        }
        if self.menu.is_some() {
            self.menu_key(k, fx);
            return true;
        }
        if self.sb.drag.as_ref().is_some_and(|d| d.active) && k.key == Some(Key::Escape) {
            self.cancel_drag();
            return true;
        }
        if self.sb.filter_editing && self.focus == Focus::Sidebar {
            self.filter_key(k, fx);
            return true;
        }
        if self.focus == Focus::Sidebar
            && !self.sb.filter.text().is_empty()
            && k.key == Some(Key::Escape)
        {
            self.clear_filter(fx);
            return true;
        }
        false
    }

    /// Committed IME text for a dialog field or the filter line. `true`: taken.
    pub(super) fn overlay_text(&mut self, text: &str, fx: &mut Vec<Effect>) -> bool {
        if self.dialog.is_some() {
            let step = self
                .dialog
                .as_mut()
                .map_or(Step::Idle, |d| d.insert(text, false));
            self.dialog_step(step, fx);
            return true;
        }
        if self.menu.is_some() {
            return true;
        }
        if self.sb.filter_editing && self.focus == Focus::Sidebar {
            let t: String = text.chars().filter(|c| !c.is_control()).collect();
            self.filter_edit(Edit::Insert(t), fx);
            return true;
        }
        false
    }

    /// Clipboard text for a dialog field or the filter line. `true`: taken.
    pub(super) fn overlay_paste(&mut self, text: &str, fx: &mut Vec<Effect>) -> bool {
        if self.dialog.is_some() {
            let step = self
                .dialog
                .as_mut()
                .map_or(Step::Idle, |d| d.insert(text, true));
            self.dialog_step(step, fx);
            return true;
        }
        if self.sb.filter_editing && self.focus == Focus::Sidebar {
            self.filter_edit(Edit::Paste(text.to_string()), fx);
            return true;
        }
        false
    }

    // ---- pointer -------------------------------------------------------------------------

    /// The pointer moved while a dialog or menu is open: hover feedback.
    /// `true` when one is open (the chrome underneath hears nothing).
    pub(super) fn overlay_move(&mut self, x: f32, y: f32) -> bool {
        if !self.overlay_open() {
            return false;
        }
        let (h, _) = self.hit(x, y);
        self.set_hover(h);
        if let (Some(m), Hit::MenuItem(i)) = (self.menu.as_mut(), h)
            && m.hover(i)
        {
            self.input_chrome();
        }
        true
    }

    /// A wheel notch over an open dialog or menu. `true` when one is open.
    pub(super) fn overlay_wheel(&mut self, dy: f32) -> bool {
        if let Some(d) = self.dialog.as_mut() {
            if let Some(p) = d.pick.as_mut()
                && dy.abs() > 0.0
            {
                p.step(if dy > 0.0 { -1 } else { 1 });
                d.sync();
                self.input_chrome();
            }
            return true;
        }
        self.menu.is_some()
    }

    /// A press while a dialog or menu is open. `true` when one is (it is
    /// consumed: the page underneath never sees it).
    pub(super) fn overlay_press(
        &mut self,
        h: Hit,
        button: PointerButton,
        fx: &mut Vec<Effect>,
    ) -> bool {
        if self.dialog.is_some() {
            if button != PointerButton::Left {
                return true;
            }
            self.dialog_press_at(h, fx);
            return true;
        }
        if self.menu.is_some() {
            match (h, button) {
                (Hit::MenuItem(i), PointerButton::Left) => self.menu_run(i, fx),
                (Hit::MenuBox | Hit::MenuItem(_), _) => {}
                _ => {
                    self.menu = None;
                    self.input_chrome();
                }
            }
            return true;
        }
        false
    }

    fn dialog_press_at(&mut self, h: Hit, fx: &mut Vec<Effect>) {
        let busy = self.dialog.as_ref().is_some_and(|d| d.busy.is_some());
        let (window, scale) = (self.layout().window, self.scale);
        let step = match (self.dialog.as_mut(), h) {
            (Some(d), Hit::DialogButton(i)) if !busy => {
                d.focus = DialogFocus::Button(i);
                if d.buttons.get(i).is_some_and(|b| b.enabled) {
                    Step::Press(i)
                } else {
                    Step::Changed
                }
            }
            (Some(d), Hit::DialogField(i)) if !busy => {
                d.focus = DialogFocus::Field(i);
                // Clicking a switch or a choice flips it; a text field just takes the focus.
                let flip = d.on_key(&KeyInput {
                    key: Some(Key::Char(' ')),
                    text: None,
                    mods: thegn_term::input::Mods::NONE,
                });
                if flip == Step::Changed {
                    Step::Changed
                } else {
                    Step::Idle
                }
            }
            (Some(d), Hit::DialogItem(v)) if !busy => {
                let g = d.geom(window, scale);
                let first = g.list.as_ref().map_or(0, |l| l.first);
                let again = d.pick.as_ref().is_some_and(|p| p.selected == first + v);
                if let Some(p) = d.pick.as_mut() {
                    p.selected = (first + v).min(p.items.len().saturating_sub(1));
                }
                d.focus = DialogFocus::List;
                d.sync();
                // A second click on the chosen entry takes it.
                match d.primary() {
                    Some(b) if again => Step::Press(b),
                    _ => Step::Changed,
                }
            }
            (Some(_), Hit::PaletteOutside) => Step::Cancel,
            _ => Step::Idle,
        };
        self.dialog_step(step, fx);
    }

    // ---- the context menu ------------------------------------------------------------------

    fn menu_key(&mut self, k: &KeyInput, fx: &mut Vec<Effect>) {
        let Some(m) = self.menu.as_mut() else { return };
        match m.on_key(k.key) {
            MenuStep::Idle => {}
            MenuStep::Changed => self.input_chrome(),
            MenuStep::Run(i) => self.menu_run(i, fx),
            MenuStep::Close => {
                self.menu = None;
                self.input_chrome();
            }
        }
    }

    fn menu_run(&mut self, i: usize, fx: &mut Vec<Effect>) {
        // A disabled entry says why it is disabled and leaves the menu open.
        if !self
            .menu
            .as_ref()
            .is_some_and(|m| m.items.get(i).is_some_and(|it| it.enabled))
        {
            return;
        }
        let Some(menu) = self.menu.take() else { return };
        self.input_chrome();
        let Some(item) = menu.items.get(i).filter(|it| it.enabled) else {
            return;
        };
        match item.action.clone() {
            MenuAction::Ui(a) => self.dispatch(a, fx),
            MenuAction::Copy(t) => {
                self.say(format!("copied {t}"));
                fx.push(Effect::WriteClipboard(t));
            }
        }
    }

    /// Open the menu for row `i` at `anchor`, selecting the row first so the
    /// entries act on it.
    pub(super) fn open_row_menu(&mut self, i: usize, anchor: (f32, f32), fx: &mut Vec<Effect>) {
        let Some(row) = self.rows.get(i).cloned() else {
            return;
        };
        self.focus = Focus::Sidebar;
        self.select(row.key.clone(), fx);
        let items = self.menu_items(&row.kind);
        if items.is_empty() {
            return;
        }
        self.palette = None;
        self.menu = Some(Menu::new(anchor, items));
        self.input_chrome();
    }

    fn open_menu_at_selection(&mut self, fx: &mut Vec<Effect>) {
        let Some(i) = self.selected_index() else {
            return;
        };
        let l = self.layout();
        let Some(side) = l.sidebar else { return };
        if self.rows.get(i).is_none() {
            return;
        }
        let list = layout::sidebar_list(side, self.scale);
        let top = list.y + self.sidebar_geometry.top(i);
        let anchor = (
            side.x + side.w * 0.4,
            top + self.sidebar_geometry.height(i) - self.scroll.round(),
        );
        self.open_row_menu(i, anchor, fx);
    }

    fn menu_items(&self, kind: &RowKind) -> Vec<MenuItem> {
        let v1 = self.daemon_features.sidebar_v1;
        let km = self.bindings();
        let hint = |a: &UiAction| hints(km, a, IN_BROWSER, 1);
        let ui = |label: &str, a: UiAction| {
            let h = hint(&a);
            MenuItem::ui(label, a).hint(h)
        };
        match kind {
            RowKind::Worktree {
                path,
                branch,
                badges,
                ..
            } => vec![
                ui("New shell here", UiAction::NewSessionIn(path.clone())),
                ui("Branch off this…", UiAction::BranchWorktree).unless(v1, "needs create base"),
                ui("Move to folder…", UiAction::MoveWorktreeToFolder),
                ui("Rename…", UiAction::RenameItem).unless(v1, "needs worktrees.rename"),
                ui(
                    if badges.pinned { "Unpin" } else { "Pin to top" },
                    UiAction::TogglePin,
                ),
                ui("Move up", UiAction::MoveItemUp)
                    .unless(v1, "needs sidebar.reorder")
                    .gap(),
                ui("Move down", UiAction::MoveItemDown).unless(v1, "needs sidebar.reorder"),
                ui("Copy path", UiAction::CopyWorktreePath).gap(),
                ui("Close worktree…", UiAction::CloseWorktree)
                    .unless(
                        v1 && !is_home(branch),
                        if is_home(branch) {
                            "home stays"
                        } else {
                            "needs worktrees.remove"
                        },
                    )
                    .danger()
                    .gap(),
            ],
            RowKind::Repo { collapsed, .. } => vec![
                ui("New worktree…", UiAction::NewWorktree),
                ui(
                    "New worktree from template…",
                    UiAction::NewWorktreeFromTemplate,
                )
                .unless(v1, "needs templates"),
                ui(
                    if *collapsed { "Unfold" } else { "Fold" },
                    UiAction::Sidebar(SidebarKey::Open),
                ),
                ui("Rename project…", UiAction::RenameItem).unless(v1, "needs worktrees.rename"),
                ui("Remove project…", UiAction::DeleteProject)
                    .unless(v1, "needs workspaces.remove")
                    .danger()
                    .gap(),
            ],
            RowKind::Folder { collapsed, .. } => vec![
                ui(
                    if *collapsed { "Unfold" } else { "Fold" },
                    UiAction::Sidebar(SidebarKey::Open),
                ),
                ui("Rename folder…", UiAction::RenameItem).unless(v1, "needs worktrees.rename"),
            ],
            RowKind::Session { id, .. } => vec![
                ui("Attach", UiAction::Sidebar(SidebarKey::Open)),
                MenuItem {
                    label: "Copy session id".into(),
                    action: MenuAction::Copy(id.clone()),
                    hint: None,
                    enabled: true,
                    reason: None,
                    danger: false,
                    gap_before: false,
                },
            ],
            RowKind::Other { .. } => Vec::new(),
        }
    }

    // ---- folding -----------------------------------------------------------------------------

    /// Fold or unfold the folder on `row` (`collapse_only`: fold, never unfold).
    pub(super) fn toggle_folder(&mut self, root: &str, name: &str, collapse_only: bool) {
        let key = crate::model::folder_key(root, name);
        let was = self.collapsed.contains(&key);
        if was && !collapse_only {
            self.collapsed.remove(&key);
        } else if !was {
            self.collapsed.insert(key);
        }
        self.rebuild_rows();
        self.urgent = true;
    }

    // ---- drag to reorder -----------------------------------------------------------------------

    /// A press on worktree row `i`: arm a reorder drag when the daemon can
    /// reorder. The press itself still selects the row.
    pub(super) fn drag_arm(&mut self, i: usize, y: f32) {
        if !self.daemon_features.sidebar_v1 || self.filter_active() {
            return;
        }
        if matches!(
            self.rows.get(i).map(|r| &r.kind),
            Some(RowKind::Worktree { .. })
        ) {
            self.sb.drag = Some(RowDrag {
                from: i,
                press_y: y,
                active: false,
                over: None,
                plan: None,
            });
            self.drag = Some(Drag::Reorder);
        }
    }

    /// The pointer moved with a reorder drag armed.
    pub(super) fn drag_move(&mut self, x: f32, y: f32) {
        let threshold = self.cell.1.max(8.0) * 0.5;
        let (h, _) = self.hit(x, y);
        let over = if let Hit::SidebarRow(i) = h {
            Some(i)
        } else {
            None
        };
        let Some(d) = self.sb.drag.as_mut() else {
            return;
        };
        if !d.active {
            if (y - d.press_y).abs() < threshold {
                return;
            }
            d.active = true;
        }
        let plan = over.map(|o| plan_drop(&self.rows, d.from, o));
        if d.over != over || d.plan != plan {
            d.over = over;
            d.plan = plan;
            self.damage.sidebar = true;
            self.urgent = true;
        }
    }

    /// The button came up: move the row if the drag was real and allowed.
    pub(super) fn drag_release(&mut self, fx: &mut Vec<Effect>) {
        let Some(d) = self.sb.drag.take() else { return };
        self.damage.sidebar = true;
        self.urgent = true;
        if !d.active {
            return;
        }
        match d.plan {
            Some(Ok(plan)) => self.send_op(SidebarCmd::Move(plan), false, fx),
            Some(Err(Refusal::NoChange)) | None => {}
            Some(Err(r)) => self.say(r.why().to_string()),
        }
    }

    fn cancel_drag(&mut self) {
        self.sb.drag = None;
        self.drag = None;
        self.damage.sidebar = true;
        self.urgent = true;
    }
}

#[cfg(test)]
mod tests;
