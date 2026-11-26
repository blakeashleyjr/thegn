//! The diff surface's network requests and git-operation state transitions.

use thegn_proto::control_dto::{GitDiffAgainst, GitSyncOp};

use std::collections::HashMap;

use super::reqs::ReqKind;
use super::{App, Effect, NetCmd, NetEvent, PanelState, UiAction};
use super::outcome::Treatment;
use crate::net::{Affects, MutationError};
use crate::surfaces::toast::Level;
use crate::surfaces::{
    Overlay,
    diff::{DiffState, FileLoad},
};

impl App {
    pub(super) fn dispatch_git_action(&mut self, action: &UiAction, fx: &mut Vec<Effect>) {
        let worktree = self.panel_worktree();
        let Some(worktree) = worktree else {
            self.notify(
                Level::Warn,
                "git action unavailable: select a worktree first",
            );
            return;
        };
        if !matches!(action, UiAction::ShowDiff | UiAction::GitFetch)
            && self.git_stale(&worktree).is_some()
        {
            self.notify(
                Level::Warn,
                "git data is stale; wait for a live panel update",
            );
            return;
        }
        match action {
            UiAction::Rollback | UiAction::ShowDiff => {
                let rollback = matches!(action, UiAction::Rollback);
                if rollback && !self.daemon_features.git_index_v1 {
                    self.notify(
                        Level::Warn,
                        "rollback unavailable: this daemon does not support reviewed git changes",
                    );
                    return;
                }
                self.close_overlay();
                let against = if rollback {
                    GitDiffAgainst::Index
                } else {
                    GitDiffAgainst::Base
                };
                let mut diff = DiffState::new(worktree.clone());
                diff.against = against;
                self.surfaces.overlay = Some(Overlay::Diff(Box::new(diff)));
                self.motion
                    .palette_opened(self.now);
                // A new surface: nothing it was waiting for under the last one
                // may land in it.
                self.surfaces.reqs.retire(ReqKind::DiffFile);
                let req = self.surfaces.reqs.issue(ReqKind::DiffList);
                if self.daemon_features.git_index_v1 {
                    fx.push(Effect::Net(NetCmd::GitDiffListAgainst {
                        worktree,
                        against,
                        offset: 0,
                        req,
                    }));
                } else {
                    fx.push(Effect::Net(NetCmd::GitDiffList {
                        worktree,
                        offset: 0,
                        req,
                    }));
                }
                self.input_chrome();
            }
            UiAction::GitFetch => self.start_sync(worktree, GitSyncOp::Fetch, fx),
            UiAction::GitPull => self.confirm_sync(worktree, GitSyncOp::Pull),
            UiAction::GitPush => self.confirm_sync(worktree, GitSyncOp::Push),
            UiAction::GitUnstageAll => self.panel_unstage_all(fx),
            _ => {}
        }
    }

    pub(super) fn start_sync(&mut self, worktree: String, op: GitSyncOp, fx: &mut Vec<Effect>) {
        if op != GitSyncOp::Fetch && self.git_stale(&worktree).is_some() {
            self.notify(
                Level::Warn,
                "git data is stale; wait for a live panel update",
            );
            return;
        }
        if self.git_in_flight() {
            return;
        }
        let label = format!("{op:?}").to_lowercase();
        self.surfaces.git_busy = Some(label.clone());
        if let Some(Overlay::Diff(s)) = &mut self.surfaces.overlay {
            s.busy = Some(label);
        }
        let req = self.surfaces.reqs.issue(ReqKind::Mutation);
        fx.push(Effect::Net(NetCmd::GitSync { worktree, op, req }));
        self.input_chrome();
    }

    /// A git operation is already running. While it is, nothing else that
    /// mutates is sent, and the user is told why rather than left to wonder.
    pub(super) fn git_in_flight(&mut self) -> bool {
        let Some(op) = self.surfaces.git_busy.clone() else {
            return false;
        };
        self.notify(
            Level::Info,
            &format!("git {op} is still running; wait for it to finish"),
        );
        true
    }

    /// Open the confirmation for a push or pull. Nothing is sent from here:
    /// the dialog's non-default button is the only way on.
    pub(super) fn confirm_sync(&mut self, worktree: String, op: GitSyncOp) {
        if self.git_in_flight() {
            return;
        }
        let branch = self
            .worktrees
            .iter()
            .find(|wt| wt.path == worktree)
            .map(|wt| wt.branch.as_str())
            .unwrap_or("unknown branch");
        self.open_dialog(super::dialog::Dialog::confirm_git_sync(
            &worktree, branch, "origin", op,
        ));
    }

    pub(super) fn on_git_event(&mut self, event: NetEvent, fx: &mut Vec<Effect>) {
        match event {
            NetEvent::GitDiffList { req, result } => {
                if !self.surfaces.reqs.accepts(ReqKind::DiffList, req) {
                    return;
                }
                if let Some(Overlay::Diff(s)) = &mut self.surfaces.overlay {
                    match result {
                        Ok(reply) => {
                            // The listing's fingerprint is not the one staging
                            // needs (that is per file): it is taken from the
                            // file's own reply, so no stage can be sent under
                            // the wrong one while that is in flight.
                            s.diff_id.clear();
                            let paging = s.file_page_pending;
                            if paging {
                                s.files.extend(reply.files);
                            } else {
                                s.files = reply.files;
                            }
                            s.file_page_pending = false;
                            s.next_file_offset = reply.next_offset;
                            s.list.set_heights(std::iter::repeat_n(1.0, s.files.len()));
                            s.error = None;
                            if !paging {
                                s.selected = s.restored_row().unwrap_or(0);
                                if s.files.is_empty() {
                                    s.restore = None;
                                }
                                s.reveal_selected();
                                s.hunk_selected = 0;
                                s.line_top = 0;
                                s.file = if s.files.is_empty() {
                                    FileLoad::Ready(thegn_proto::control_dto::GitDiffFileBody {
                                        path: String::new(),
                                        blob: String::new(),
                                        total_hunks: 0,
                                        hunks: Vec::new(),
                                        next_offset: None,
                                    })
                                } else {
                                    FileLoad::Loading
                                };
                            }
                            s.rev = s.rev.wrapping_add(1);
                            if !paging && let Some(file) = s.selected_file() {
                                let req = self.surfaces.reqs.issue(ReqKind::DiffFile);
                                let cmd = if self.daemon_features.git_index_v1 {
                                    NetCmd::GitDiffFileAgainst {
                                        worktree: s.worktree.clone(),
                                        path: file.path.clone(),
                                        against: s.against,
                                        offset: 0,
                                        req,
                                    }
                                } else {
                                    NetCmd::GitDiffFile {
                                        worktree: s.worktree.clone(),
                                        path: file.path.clone(),
                                        offset: 0,
                                        req,
                                    }
                                };
                                fx.push(Effect::Net(cmd));
                            }
                        }
                        Err(e) => {
                            s.file_page_pending = false;
                            s.error = Some(e);
                            s.file = FileLoad::Error("unable to load changed files".into());
                            s.rev = s.rev.wrapping_add(1);
                        }
                    }
                }
            }
            NetEvent::GitDiffFileFingerprint { req, result } => {
                if !self.surfaces.reqs.accepts(ReqKind::DiffFile, req) {
                    return;
                }
                let result = result.map(|(diff_id, body)| {
                    if let Some(Overlay::Diff(s)) = &mut self.surfaces.overlay {
                        s.diff_id = diff_id;
                    }
                    body
                });
                self.on_git_event(NetEvent::GitDiffFile { req, result }, fx);
                return;
            }
            NetEvent::GitDiffFile { req, result } => {
                if !self.surfaces.reqs.accepts(ReqKind::DiffFile, req) {
                    return;
                }
                if let Some(Overlay::Diff(s)) = &mut self.surfaces.overlay {
                    let append = s.hunk_page_pending;
                    s.hunk_page_pending = false;
                    s.busy = None;
                    let previous = std::mem::replace(&mut s.file, FileLoad::Idle);
                    s.file = match result {
                        Ok(mut body) if append => {
                            if let FileLoad::Ready(mut prior) = previous {
                                s.hunk_selected = prior.hunks.len();
                                s.line_top = 0;
                                prior.hunks.append(&mut body.hunks);
                                prior.next_offset = body.next_offset;
                                prior.total_hunks = body.total_hunks;
                                if prior.hunks.iter().any(|h| h.truncated) {
                                    FileLoad::TooLarge
                                } else {
                                    FileLoad::Ready(prior)
                                }
                            } else if body.hunks.iter().any(|h| h.truncated) {
                                FileLoad::TooLarge
                            } else {
                                FileLoad::Ready(body)
                            }
                        }
                        Ok(body) if body.hunks.iter().any(|h| h.truncated) => FileLoad::TooLarge,
                        Ok(body) => {
                            // A reload the app started itself puts the user
                            // back on the hunk they were reading.
                            s.hunk_selected = match s.restore.take() {
                                Some(place) if place.path == body.path => {
                                    place.hunk.min(body.hunks.len().saturating_sub(1))
                                }
                                _ => 0,
                            };
                            FileLoad::Ready(body)
                        }
                        Err(e) => FileLoad::Error(e),
                    };
                    s.rev = s.rev.wrapping_add(1);
                }
            }
            NetEvent::GitResult {
                req,
                operation,
                result,
            } => self.on_git_result(req, &operation, result, fx),
            NetEvent::GitDiscardResult { req, result } => self.on_discard_result(req, result, fx),
            _ => {}
        }
        self.input_chrome();
    }

    /// The answer to a git mutation.
    ///
    /// The answer to the mutation in flight frees the controls; an answer to
    /// an older one (superseded after a client deadline) is still reported but
    /// frees nothing. A success, or a refusal because the diff moved on,
    /// reloads the file list **at the place the user was**: nothing sent for
    /// the old diff can be sent again, because the fingerprint it was under is
    /// cleared until the new one arrives.
    fn on_git_result(
        &mut self,
        req: u64,
        operation: &str,
        result: Result<String, MutationError>,
        fx: &mut Vec<Effect>,
    ) {
        let lines_op = matches!(
            operation,
            "stage lines" | "stage hunk" | "unstage lines" | "unstage hunk"
        );
        let moved_on = lines_op
            && result
                .as_ref()
                .err()
                .is_some_and(MutationError::is_precondition);
        let refresh = result.is_ok() || moved_on;
        let current = self.surfaces.reqs.accepts(ReqKind::Mutation, req);
        // A lost reply keeps the controls off until the outcome is settled
        // (see `outcome`); the other special faults are told here and free
        // them like any answer.
        let treatment = match &result {
            Err(e) if !moved_on => {
                self.mutation_fault(Affects::Git, &format!("git {operation}"), e, fx)
            }
            _ => Treatment::Ordinary,
        };
        let held = treatment == Treatment::Unknown;
        if current && !held {
            self.surfaces.reqs.retire(ReqKind::Mutation);
            self.surfaces.git_busy = None;
        }
        if let Some(Overlay::Diff(s)) = &mut self.surfaces.overlay {
            if current && !held {
                s.busy = None;
            }
            if operation == "commit" && result.is_ok() {
                s.message.set_text("");
            }
        }
        if refresh {
            self.refetch_diff(fx);
        }
        match result {
            Ok(note) => self.notify(Level::Success, &format!("git {operation}: {note}")),
            Err(_) if treatment != Treatment::Ordinary => {}
            Err(e) if moved_on => self.notify(
                Level::Warn,
                &format!(
                    "nothing was staged: the diff changed since it was read ({e}). \
                     It was reloaded; check the selection and try again"
                ),
            ),
            Err(e) if e.is_unimplemented() => self.notify(
                Level::Warn,
                &format!("git {operation} is not supported by this daemon"),
            ),
            Err(e) => self.notify(Level::Error, &format!("git {operation} failed: {e}")),
        }
    }

    pub(super) fn load_selected_diff(&mut self, fx: &mut Vec<Effect>) {
        if let Some(Overlay::Diff(s)) = &mut self.surfaces.overlay {
            let worktree = s.worktree.clone();
            let path = s.selected_file().map(|file| file.path.clone());
            if let Some(path) = path {
                s.hunk_page_pending = false;
                s.hunk_selected = 0;
                s.line_top = 0;
                s.file = FileLoad::Loading;
                let req = self.surfaces.reqs.issue(ReqKind::DiffFile);
                let cmd = if self.daemon_features.git_index_v1 {
                    NetCmd::GitDiffFileAgainst {
                        worktree,
                        path: path.clone(),
                        against: s.against,
                        offset: 0,
                        req,
                    }
                } else {
                    NetCmd::GitDiffFile {
                        worktree,
                        path,
                        offset: 0,
                        req,
                    }
                };
                fx.push(Effect::Net(cmd));
            }
        }
    }

    pub(super) fn load_more_diff(&mut self, hunks: bool, fx: &mut Vec<Effect>) {
        if let Some(Overlay::Diff(s)) = &mut self.surfaces.overlay {
            if hunks {
                if s.hunk_page_pending {
                    return;
                }
                let FileLoad::Ready(body) = &s.file else {
                    return;
                };
                let Some(offset) = body.next_offset else {
                    return;
                };
                let Some(file) = s.selected_file() else {
                    return;
                };
                let (worktree, path) = (s.worktree.clone(), file.path.clone());
                s.hunk_page_pending = true;
                s.busy = Some("hunks".into());
                let req = self.surfaces.reqs.issue(ReqKind::DiffFile);
                let cmd = if self.daemon_features.git_index_v1 {
                    NetCmd::GitDiffFileAgainst {
                        worktree,
                        path: path.clone(),
                        against: s.against,
                        offset,
                        req,
                    }
                } else {
                    NetCmd::GitDiffFile {
                        worktree,
                        path,
                        offset,
                        req,
                    }
                };
                fx.push(Effect::Net(cmd));
            } else if !s.file_page_pending
                && let Some(offset) = s.next_file_offset
            {
                s.file_page_pending = true;
                let req = self.surfaces.reqs.issue(ReqKind::DiffList);
                let cmd = if self.daemon_features.git_index_v1 {
                    NetCmd::GitDiffListAgainst {
                        worktree: s.worktree.clone(),
                        against: s.against,
                        offset,
                        req,
                    }
                } else {
                    NetCmd::GitDiffList {
                        worktree: s.worktree.clone(),
                        offset,
                        req,
                    }
                };
                fx.push(Effect::Net(cmd));
            }
        }
    }
}

/// The paths the panel last reported as staged for `worktree` (the index
/// column of porcelain status), or `None` when the panel's git part is not
/// held or failed: the staged set is then unknown, not empty.
pub(super) fn staged_paths(
    panel: &HashMap<String, PanelState>,
    worktree: &str,
) -> Option<Vec<String>> {
    let PanelState::Ready(data) = panel.get(worktree)? else {
        return None;
    };
    let files = data.git.as_ref().ok()?;
    Some(
        files
            .iter()
            .filter(|f| f.is_staged())
            .map(|f| f.path.clone())
            .collect(),
    )
}
