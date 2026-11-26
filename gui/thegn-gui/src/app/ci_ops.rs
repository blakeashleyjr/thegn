//! The checks surface's CI controls: rerun all, rerun failed, cancel.
//!
//! [`crate::surfaces::checks::availability`] decides whether each may be used
//! (the daemon's `ci-control.v1`, the provider's published caps, the run's
//! state); this module sends the request, holds the one-at-a-time slot while
//! it is in flight, and turns the answer into a toast and a refetch. Cancel
//! never goes straight out: it opens a confirmation whose default is to keep
//! the run going.

use super::outcome::Treatment;
use super::reqs::ReqKind;
use super::{App, Effect, NetCmd};
use crate::net::{Affects, CiOp, MutationError, ReviewSurface};
use crate::surfaces::Overlay;
use crate::surfaces::checks::{CiButton, CiEnv, availability, rerun_scope};
use crate::surfaces::toast::Level;
use thegn_proto::control_dto::CiRerunScope;

impl App {
    /// The environment the CI buttons are decided in.
    pub(crate) fn ci_env(&self) -> CiEnv {
        CiEnv {
            control_v1: self.daemon_features.ci_control_v1,
            busy: match &self.surfaces.overlay {
                Some(Overlay::Checks(s)) => s.busy,
                _ => None,
            },
        }
    }

    /// A CI button (or its key) was used on the open checks surface.
    pub(super) fn checks_action(&mut self, code: u8, fx: &mut Vec<Effect>) {
        let Some(button) = CiButton::from_code(code) else {
            return;
        };
        let env = self.ci_env();
        let Some(Overlay::Checks(s)) = &self.surfaces.overlay else {
            return;
        };
        let check = s.checks.get(s.selected).cloned();
        if let Err(why) = availability(check.as_ref(), button, env) {
            self.notify(Level::Info, &format!("{}: {why}", button.label()));
            return;
        }
        let (Some(check), Some(worktree)) = (check, self.panel_worktree()) else {
            return;
        };
        let Some(run_id) = check.run_id.clone() else {
            return;
        };
        match button {
            CiButton::Cancel => {
                let name = if check.workflow.is_empty() {
                    check.name.clone()
                } else {
                    check.workflow.clone()
                };
                self.open_dialog(super::dialog::Dialog::confirm_cancel_run(
                    &worktree, &run_id, &name,
                ));
            }
            CiButton::RerunAll | CiButton::RerunFailed => {
                let Some(scope) = rerun_scope(&check, button) else {
                    return;
                };
                self.send_ci_rerun(worktree, run_id, scope, fx);
            }
        }
        self.input_chrome();
    }

    fn begin_ci(&mut self, op: CiOp) -> Option<u64> {
        let Some(Overlay::Checks(s)) = &mut self.surfaces.overlay else {
            return None;
        };
        if s.busy.is_some() {
            return None;
        }
        s.busy = Some(op);
        s.revision = s.revision.wrapping_add(1);
        Some(self.surfaces.reqs.issue(ReqKind::Ci))
    }

    /// Ask the provider to rerun `run_id`. Nothing is sent while another CI
    /// request is in flight.
    pub(super) fn send_ci_rerun(
        &mut self,
        worktree: String,
        run_id: String,
        scope: CiRerunScope,
        fx: &mut Vec<Effect>,
    ) {
        let op = match scope {
            CiRerunScope::All => CiOp::RerunAll,
            CiRerunScope::Failed => CiOp::RerunFailed,
            CiRerunScope::FailedOrCanceled => CiOp::RerunFailedOrCancelled,
        };
        let Some(req) = self.begin_ci(op) else {
            return;
        };
        fx.push(Effect::Net(NetCmd::CiRerun {
            worktree,
            run_id,
            scope,
            req,
        }));
    }

    /// The confirmation's destructive button: cancel the run.
    pub(super) fn send_ci_cancel(
        &mut self,
        worktree: String,
        run_id: String,
        fx: &mut Vec<Effect>,
    ) {
        self.close_dialog();
        let Some(req) = self.begin_ci(CiOp::Cancel) else {
            return;
        };
        fx.push(Effect::Net(NetCmd::CiCancel {
            worktree,
            run_id,
            req,
        }));
    }

    /// The answer to a rerun or cancel.
    pub(super) fn on_ci_result(
        &mut self,
        req: u64,
        op: CiOp,
        run_id: &str,
        result: Result<String, MutationError>,
        fx: &mut Vec<Effect>,
    ) {
        let treatment = match &result {
            Err(e) => self.mutation_fault(
                Affects::Ci,
                &format!("CI run {run_id}: {}", op.label()),
                e,
                fx,
            ),
            Ok(_) => Treatment::Ordinary,
        };
        if treatment != Treatment::Unknown && self.surfaces.reqs.accepts(ReqKind::Ci, req) {
            self.surfaces.reqs.retire(ReqKind::Ci);
            if let Some(Overlay::Checks(s)) = &mut self.surfaces.overlay {
                s.busy = None;
                s.revision = s.revision.wrapping_add(1);
            }
        }
        let refetch = match &result {
            // A lost reply, work already running, a rate limit and a vanished
            // run were told above; the list is re-read for the last two.
            Err(_) if treatment == Treatment::Told => true,
            Err(_) if treatment == Treatment::Unknown => false,
            Ok(note) => {
                self.notify(
                    Level::Success,
                    &format!("CI run {run_id}: {} requested ({note})", op.label()),
                );
                true
            }
            Err(e) if e.is_unimplemented() => {
                self.notify(
                    Level::Warn,
                    &format!("CI {}: not supported by this provider", op.label()),
                );
                false
            }
            Err(e) if e.is_precondition() => {
                // The run moved on (it finished, or was rerun elsewhere).
                self.notify(
                    Level::Warn,
                    &format!("CI {} was refused: {e}; the list was reloaded", op.label()),
                );
                true
            }
            Err(e) => {
                self.notify(Level::Error, &format!("CI {} failed: {e}", op.label()));
                false
            }
        };
        if refetch
            && matches!(self.surfaces.overlay, Some(Overlay::Checks(_)))
            && let Some(worktree) = self.panel_worktree()
        {
            let req = self.surfaces.reqs.issue(ReqKind::Review);
            fx.push(Effect::Net(NetCmd::ReviewFetch {
                surface: ReviewSurface::Checks,
                worktree,
                req,
            }));
        }
        self.input_chrome();
    }
}
