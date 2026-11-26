//! The diff surface's git mutations: stage, unstage, hunk and line staging,
//! discard, and switching between the three comparisons.
//!
//! Every entry point (a button click, a key, the panel's rows) goes through
//! [`App::diff_action`] / [`App::begin_git_op`], which ask
//! [`crate::surfaces::diff_bar`] whether the thing is allowed. Nothing is
//! sent while another git operation is running, while the data is stale, or
//! when the plan cannot be made (no fingerprint, no selection, no blob).
//!
//! A discard never goes straight out: it opens the confirmation dialog, and
//! only that dialog's destructive button reaches [`App::send_discard`].

use thegn_proto::control_dto::{GitDiffAgainst, GitDiscardFile};

use super::outcome::Treatment;
use super::reqs::ReqKind;
use super::{App, Effect, NetCmd};
use crate::net::{Affects, MutationError};
use crate::surfaces::Overlay;
use crate::surfaces::diff::{DiffState, FileLoad};
use crate::surfaces::diff_bar::{self, Discard, Env, code};
use crate::surfaces::toast::Level;

/// What [`diff_bar::Env`] borrows, owned so a mutable borrow of the overlay
/// can follow.
pub(crate) struct EnvParts {
    index_v1: bool,
    reviewed_discard: bool,
    stale: bool,
    git_busy: Option<String>,
    staged: Option<Vec<String>>,
}

impl EnvParts {
    /// The borrowed form.
    pub(super) fn env(&self) -> Env<'_> {
        Env {
            index_v1: self.index_v1,
            reviewed_discard: self.reviewed_discard,
            stale: self.stale,
            git_busy: self.git_busy.as_deref(),
            staged: self.staged.as_deref(),
        }
    }
}

impl App {
    /// What the diff buttons depend on outside the diff's own state, for the
    /// open diff's worktree.
    pub(crate) fn diff_env_parts(&self, worktree: &str) -> EnvParts {
        EnvParts {
            index_v1: self.daemon_features.git_index_v1,
            reviewed_discard: self.daemon_features.git_discard_v1,
            stale: self.git_stale(worktree).is_some(),
            git_busy: self.surfaces.git_busy.clone(),
            staged: self.staged_for(worktree),
        }
    }

    /// The open diff and its environment, for a read-only question.
    pub fn with_diff<T>(&self, f: impl FnOnce(&DiffState, &Env<'_>) -> T) -> Option<T> {
        let Some(Overlay::Diff(s)) = &self.surfaces.overlay else {
            return None;
        };
        let parts = self.diff_env_parts(&s.worktree);
        Some(f(s, &parts.env()))
    }

    /// Start a mutation `label`: claim the one mutation slot and return the
    /// request number to send it under. `None` when one is already running
    /// (the user is told) or the data is stale (the user is told why).
    pub(super) fn begin_git_op(&mut self, worktree: &str, label: &str) -> Option<u64> {
        if self.git_in_flight() {
            return None;
        }
        if self.git_stale(worktree).is_some() {
            self.notify(
                Level::Warn,
                &format!(
                    "{label} is off: {}",
                    crate::surfaces::stale::MUTATION_REASON
                ),
            );
            return None;
        }
        self.surfaces.git_busy = Some(label.to_string());
        if let Some(Overlay::Diff(s)) = &mut self.surfaces.overlay {
            s.busy = Some(label.to_string());
        }
        self.input_chrome();
        Some(self.surfaces.reqs.issue(ReqKind::Mutation))
    }

    /// A diff button (or its key) was used. The bar decides whether it may be.
    pub(super) fn diff_action(&mut self, c: u8, fx: &mut Vec<Effect>) {
        let Some((item, worktree)) =
            self.with_diff(|s, env| (diff_bar::item(s, env, c), s.worktree.clone()))
        else {
            return;
        };
        let Some(item) = item else { return };
        if !item.enabled {
            // A key reaches here when the button is off; a click cannot.
            if let Some(why) = item.reason {
                self.notify(Level::Info, &format!("{}: {why}", item.label));
            }
            return;
        }
        match c {
            code::STAGE | code::UNSTAGE => self.diff_stage_file(&worktree, c == code::STAGE, fx),
            code::UNSTAGE_ALL => {
                if let Some(req) = self.begin_git_op(&worktree, "unstage all") {
                    fx.push(Effect::Net(NetCmd::GitUnstage {
                        worktree,
                        paths: Vec::new(),
                        all: true,
                        req,
                    }));
                }
            }
            code::HUNK | code::LINES => self.diff_stage_lines(&worktree, c == code::LINES, fx),
            code::DISCARD => self.diff_discard(&worktree),
            code::COMMIT => self.diff_commit(&worktree, fx),
            code::LAYOUT => {
                if let Some(Overlay::Diff(s)) = &mut self.surfaces.overlay {
                    s.mode = match s.mode {
                        crate::surfaces::diff::DiffMode::Unified => {
                            crate::surfaces::diff::DiffMode::SideBySide
                        }
                        crate::surfaces::diff::DiffMode::SideBySide => {
                            crate::surfaces::diff::DiffMode::Unified
                        }
                    };
                    s.line_top = 0;
                    s.rev = s.rev.wrapping_add(1);
                }
            }
            code::FETCH => {
                self.start_sync(worktree, thegn_proto::control_dto::GitSyncOp::Fetch, fx)
            }
            code::PULL => self.confirm_sync(worktree, thegn_proto::control_dto::GitSyncOp::Pull),
            code::PUSH => self.confirm_sync(worktree, thegn_proto::control_dto::GitSyncOp::Push),
            code::MORE_HUNKS => self.load_more_diff(true, fx),
            code::MORE_FILES => self.load_more_diff(false, fx),
            code::VIEW_BRANCH => self.diff_view(GitDiffAgainst::Base, fx),
            code::VIEW_UNSTAGED => self.diff_view(GitDiffAgainst::Index, fx),
            code::VIEW_STAGED => self.diff_view(GitDiffAgainst::Head, fx),
            _ => {}
        }
        self.input_chrome();
    }

    /// Stage (`stage`) or unstage the selected file, both names of a rename.
    fn diff_stage_file(&mut self, worktree: &str, stage: bool, fx: &mut Vec<Effect>) {
        let Some(Overlay::Diff(s)) = &self.surfaces.overlay else {
            return;
        };
        let Some(file) = s.selected_file() else {
            return;
        };
        let mut paths = vec![file.path.clone()];
        paths.extend(file.old_path.clone());
        let label = if stage { "stage" } else { "unstage" };
        let Some(req) = self.begin_git_op(worktree, label) else {
            return;
        };
        fx.push(Effect::Net(if stage {
            NetCmd::GitStage {
                worktree: worktree.into(),
                paths,
                staged: true,
                req,
            }
        } else {
            NetCmd::GitUnstage {
                worktree: worktree.into(),
                paths,
                all: false,
                req,
            }
        }));
    }

    /// Stage or unstage the selected hunk, or the selected rows of it.
    fn diff_stage_lines(&mut self, worktree: &str, lines: bool, fx: &mut Vec<Effect>) {
        let Some(plan) = self
            .with_diff(|s, env| diff_bar::lines_plan(s, env, lines))
            .and_then(Result::ok)
        else {
            return;
        };
        let label = match (plan.target, lines) {
            (thegn_proto::control_dto::GitStageTarget::Unstaged, true) => "stage lines",
            (thegn_proto::control_dto::GitStageTarget::Unstaged, false) => "stage hunk",
            (thegn_proto::control_dto::GitStageTarget::Staged, true) => "unstage lines",
            (thegn_proto::control_dto::GitStageTarget::Staged, false) => "unstage hunk",
        };
        let Some(req) = self.begin_git_op(worktree, label) else {
            return;
        };
        fx.push(Effect::Net(NetCmd::GitStageLines {
            worktree: worktree.into(),
            path: plan.path,
            target: plan.target,
            diff_id: plan.diff_id,
            hunks: plan.hunks,
            req,
        }));
    }

    /// Commit the index with the message. What is committed is what the
    /// preview shows: with the staged set or its index tree unknown nothing is
    /// sent (the daemon would still refuse an index that moved).
    fn diff_commit(&mut self, worktree: &str, fx: &mut Vec<Effect>) {
        let Some(Overlay::Diff(s)) = &self.surfaces.overlay else {
            return;
        };
        let message = s.message.text().trim().to_string();
        let expected_index_tree = match self.panel.get(worktree) {
            Some(super::PanelState::Ready(data)) => data.index_tree.clone(),
            _ => None,
        };
        if self.staged_for(worktree).is_none() || expected_index_tree.is_none() {
            self.notify(
                Level::Warn,
                "staged set unavailable: wait for git status with an index tree",
            );
            return;
        }
        let Some(req) = self.begin_git_op(worktree, "commit") else {
            return;
        };
        fx.push(Effect::Net(NetCmd::GitCommit {
            worktree: worktree.into(),
            message,
            expected_index_tree,
            req,
        }));
    }

    /// Open the discard confirmation for the diff's selected file.
    fn diff_discard(&mut self, worktree: &str) {
        let Some(Ok(files)) = self.with_diff(diff_bar::discard_plan) else {
            return;
        };
        let safe = matches!(self.panel.get(worktree), Some(super::PanelState::Ready(data))
        if matches!(&data.git, Ok(rows) if rows.iter().any(|row| {
            row.path == files[0].path && (row.code == " M" || row.is_untracked())
        })));
        if !safe {
            self.notify(
                Level::Info,
                "discard is limited to a listed unstaged-only tracked file or an untracked file",
            );
            return;
        }
        self.confirm_discard(worktree, &files);
    }

    /// Open the confirmation for discarding `files`. Nothing is sent from here.
    pub(super) fn confirm_discard(&mut self, worktree: &str, files: &[Discard]) {
        if files.is_empty() || self.git_in_flight() {
            return;
        }
        self.open_dialog(super::dialog::Dialog::confirm_discard(worktree, files));
    }

    /// The confirmation's destructive button: send the discard with the blob
    /// each file was shown at. The dialog stays open, in flight, until the
    /// answer arrives.
    pub(super) fn send_discard(
        &mut self,
        worktree: String,
        files: Vec<Discard>,
        fx: &mut Vec<Effect>,
    ) {
        if !self.daemon_features.git_discard_v1 {
            if let Some(d) = self.dialog.as_mut() {
                d.fail(diff_bar::NEEDS_REVIEWED_DISCARD.into());
            }
            return;
        }
        let Some(req) = self.begin_git_op(&worktree, "discard") else {
            if let Some(d) = self.dialog.as_mut() {
                d.fail("another git operation is running, or the data is stale".into());
            }
            return;
        };
        if let Some(d) = self.dialog.as_mut() {
            d.begin("Discarding…");
        }
        fx.push(Effect::Net(NetCmd::GitDiscard {
            worktree,
            files: files
                .into_iter()
                .map(|f| GitDiscardFile {
                    path: f.path,
                    untracked: f.untracked,
                    expected_blob: f.blob,
                })
                .collect(),
            req,
        }));
    }

    /// The answer to a discard.
    pub(super) fn on_discard_result(
        &mut self,
        req: u64,
        result: Result<thegn_proto::control_dto::GitDiscardReply, MutationError>,
        fx: &mut Vec<Effect>,
    ) {
        let current = self.surfaces.reqs.accepts(ReqKind::Mutation, req);
        let treatment = match &result {
            Err(e) => self.mutation_fault(Affects::Git, "git discard", e, fx),
            Ok(_) => Treatment::Ordinary,
        };
        if current && treatment != Treatment::Unknown {
            self.surfaces.reqs.retire(ReqKind::Mutation);
            self.surfaces.git_busy = None;
            if let Some(Overlay::Diff(s)) = &mut self.surfaces.overlay {
                s.busy = None;
            }
        }
        let in_dialog = matches!(
            self.dialog.as_ref().map(|d| &d.purpose),
            Some(super::dialog::Purpose::DiscardFiles { .. })
        );
        match result {
            Ok(reply) => {
                let skipped: Vec<(String, String)> = reply
                    .skipped
                    .iter()
                    .map(|s| (s.path.clone(), s.reason.clone()))
                    .collect();
                if in_dialog {
                    self.close_dialog();
                }
                if skipped.is_empty() {
                    self.notify(
                        Level::Success,
                        &format!(
                            "discarded {} file{}",
                            reply.discarded,
                            if reply.discarded == 1 { "" } else { "s" }
                        ),
                    );
                } else {
                    self.notify(
                        Level::Warn,
                        &format!(
                            "discarded {}; {} left alone (see the list)",
                            reply.discarded,
                            skipped.len()
                        ),
                    );
                    self.open_dialog(super::dialog::Dialog::discard_report(
                        reply.discarded,
                        &skipped,
                    ));
                }
                self.refetch_diff(fx);
            }
            // A lost reply, work already running, a rate limit or a vanished
            // worktree has been told; the dialog closes either way.
            Err(_) if treatment != Treatment::Ordinary => {
                if in_dialog {
                    self.close_dialog();
                }
            }
            Err(e) => {
                let why = if e.is_unimplemented() {
                    "not supported by this daemon".to_string()
                } else if e.is_precondition() {
                    format!("nothing was discarded: {e}")
                } else {
                    format!("discard failed: {e}")
                };
                if in_dialog && let Some(d) = self.dialog.as_mut() {
                    d.fail(why);
                } else {
                    self.notify(Level::Error, &why);
                }
            }
        }
        self.input_chrome();
    }

    /// Switch the comparison the file list shows, keeping the user's place.
    fn diff_view(&mut self, against: GitDiffAgainst, fx: &mut Vec<Effect>) {
        let Some(Overlay::Diff(s)) = &mut self.surfaces.overlay else {
            return;
        };
        if s.against == against {
            return;
        }
        s.remember_place();
        s.against = against;
        s.clear_selection();
        self.refetch_diff(fx);
    }

    /// Read the file list again (for the open diff's current view), clearing
    /// what the old read fixed: the fingerprint, the files and the selection.
    /// The place remembered beforehand is restored when the list lands.
    pub(super) fn refetch_diff(&mut self, fx: &mut Vec<Effect>) {
        let index = self.daemon_features.git_index_v1;
        let Some(Overlay::Diff(s)) = &mut self.surfaces.overlay else {
            return;
        };
        if s.restore.is_none() {
            s.remember_place();
        }
        s.diff_id.clear();
        s.clear_selection();
        s.files.clear();
        s.selected = 0;
        s.hunk_selected = 0;
        s.line_top = 0;
        s.next_file_offset = None;
        s.file_page_pending = false;
        s.file = FileLoad::Loading;
        s.rev = s.rev.wrapping_add(1);
        let (worktree, against) = (s.worktree.clone(), s.against);
        self.surfaces.reqs.retire(ReqKind::DiffFile);
        let req = self.surfaces.reqs.issue(ReqKind::DiffList);
        fx.push(Effect::Net(if index {
            NetCmd::GitDiffListAgainst {
                worktree,
                against,
                offset: 0,
                req,
            }
        } else {
            NetCmd::GitDiffList {
                worktree,
                offset: 0,
                req,
            }
        }));
    }
}

#[cfg(test)]
mod tests {
    use crate::surfaces::diff_bar::Discard;

    #[test]
    fn the_confirmation_names_the_files_and_starts_on_cancel() {
        let files: Vec<Discard> = (0..9)
            .map(|i| Discard {
                path: format!("src/f{i}.rs"),
                untracked: i == 1,
                blob: format!("b{i}"),
            })
            .collect();
        let d = super::super::dialog::Dialog::confirm_discard("/w/x", &files);
        let text = d.lines.join("\n");
        assert!(text.contains("cannot be undone"));
        // A destructive confirmation names every path (the dialog wraps a long
        // list, it never cuts one): all nine files are in the text.
        for i in 0..9 {
            assert!(
                text.contains(&format!("src/f{i}.rs")),
                "f{i} is named: {text}"
            );
        }
        assert!(!text.contains("more"), "no path is summarised away");
        assert!(text.contains("untracked: it will be deleted"));
        assert!(text.contains("tracked: restored from HEAD"));
        assert_eq!(d.buttons[0].label, "Cancel");
        assert_eq!(d.focus, super::super::dialog::Focus::Button(0));
        assert_eq!(d.buttons[1].role, super::super::dialog::Role::Danger);
        assert_eq!(d.buttons[1].label, "Discard 9 files");
    }
}
