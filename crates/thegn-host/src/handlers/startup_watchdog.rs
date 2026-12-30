//! The startup-shell watchdog, in two candidate sets. The splash-armed one:
//! while a tab's loading splash is up (it clears on first PTY output), a shell
//! alive past its deadline with nothing on screen is treated as a hung login
//! shell — usually one whose rc files hang/error in a provisioned env — and
//! swapped ONCE for a clean rc-free shell (the user's config left untouched).
//! The degraded one (THE-84): a daemon pane whose session FELL BACK to a fresh
//! one (`SessionFallback` — warm reattach miss or reconnect-ladder reopen) is
//! exactly the same hung-login-shell shape, with no splash to arm the first
//! set, so its degrade moment arms the deadline instead. A remote tab earns one
//! deadline extension first in both sets: the machine0 readiness gate can
//! legitimately spend a full window bringing a cold/parked VM back before the
//! shell prompts. Extracted from the event loop (`run.rs`) so the god-file
//! stays capped; the fire/extend policy is the pure `crate::loading` helpers.

use std::collections::{HashMap, HashSet};

use crate::loading::{
    active_watchdog_deadline, effective_watchdog_deadline, is_shell_wait, watchdog_deadline,
    watchdog_should_extend,
};

type TabKey = (usize, usize);
type LoadKey = (String, usize);

/// Remote tabs reuse the splash fire's remote variant verbatim: a cold VM
/// bring-up is the likeliest reason a remote fresh shell sat silent through
/// even the extended window.
const REMOTE_DEGRADED_SWAP_STATUS: &str = "Remote shell produced no output within the extended \
deadline — fell back to a plain shell. The VM may be slow to bring up, or your login \
shell's startup files hang/error in this environment; your config was left untouched.";

/// Whether `pane` still shows nothing — the "nothing on screen" precondition
/// both candidate sets (and the drain's lazy degraded-entry sweep) share.
///
/// The history ring alone is not enough: it only holds COMPLETED lines, and a
/// fresh pane's emulator has no scrollback yet, so a shell sitting at its
/// prompt — which has no trailing newline — reads as blank forever. Any output
/// since `since` (the degrade moment; `None` = since spawn) therefore counts as
/// "spoke" too, or the watchdog would swap a healthy prompt for a clean shell.
pub(crate) fn pane_blank_since(
    pane: &crate::pane::PtyPane,
    since: Option<std::time::Instant>,
) -> bool {
    let spoke = match (pane.output_stamps().0, since) {
        (Some(at), Some(since)) => at >= since,
        (Some(_), None) => true,
        (None, _) => false,
    };
    !spoke && pane.history_tail(1).trim().is_empty()
}

/// The event-loop locals the watchdog tick reads/mutates, borrowed for one call.
pub(crate) struct StartupWatchdogCtx<'a> {
    pub panes: &'a mut crate::panes::Panes,
    pub session: &'a mut crate::session::Session,
    pub model: &'a mut crate::chrome::FrameModel,
    pub cfg: &'a thegn_core::config::Config,
    pub center: crate::compositor::Rect,
    pub loading_state: &'a mut crate::loading::track::LoadingTracker,
    pub loading_remote: &'a mut HashMap<LoadKey, bool>,
    pub shell_watchdog_fired: &'a mut HashSet<TabKey>,
    pub shell_watchdog_extended: &'a mut HashSet<TabKey>,
    /// Degrade moments (`SessionFallback`) per pane — the second candidate set
    /// (see `tick_degraded`). Exited panes prune in the drain's exits loop;
    /// panes that printed anything drop their entry lazily
    /// (`pty_drain::prune_output_degraded`).
    pub degraded_at: &'a mut HashMap<u32, std::time::Instant>,
    pub center_dormant: &'a mut bool,
    pub need_relayout: &'a mut bool,
    pub dirty: &'a mut bool,
}

/// One watchdog check per loop iteration, over BOTH candidate sets: the
/// splash-armed tab (the final `shell` step of a provisioning splash, after
/// clone / nix / devShell finished — never during, where silence is expected)
/// and the degraded panes (`SessionFallback`), which have no splash to arm the
/// first set. Each fires at most once per pane/tab.
pub(crate) fn tick(ctx: &mut StartupWatchdogCtx<'_>) {
    if *ctx.center_dormant {
        return;
    }
    // The splash-armed set is scoped to the shell-wait splash shape; its early
    // returns must not starve the degraded set, which is why the body lives in
    // its own fn and this call is the `is_shell_wait` gate.
    if is_shell_wait(&ctx.model.load_steps) {
        tick_splash(ctx);
    }
    tick_degraded(ctx);
}

/// The splash-armed set (behavior unchanged): one check for the ACTIVE tab,
/// whose sole leaf pane is the candidate. Arms ONLY in the shell-attach wait.
fn tick_splash(ctx: &mut StartupWatchdogCtx<'_>) {
    let gi = ctx.session.active;
    let ti = ctx
        .session
        .worktrees
        .get(gi)
        .map(|g| g.active_tab)
        .unwrap_or(0);
    // Bind the tab name first so the remoteness/deadline reads don't nest a
    // `session` borrow inside a `loading_remote` one.
    let name = ctx.session.worktrees.get(gi).map(|g| g.name.clone());
    // A provider/remote worktree gets the long deadline (a silent devShell build
    // / cold-VM resume is not a hang); local keeps the snappy default. Remoteness
    // is the PER-TAB `loading_remote` bool; missing ⇒ the safe long window (never
    // premature-drop an unknown/slow pane). See `active_watchdog_deadline`.
    let remote = name
        .as_ref()
        .map(|n| {
            ctx.loading_remote
                .get(&(n.clone(), ti))
                .copied()
                .unwrap_or(true)
        })
        .unwrap_or(true);
    let base = name
        .as_ref()
        .map(|n| active_watchdog_deadline(ctx.loading_remote, &(n.clone(), ti)))
        .unwrap_or_else(|| watchdog_deadline(true));
    // A remote tab that already spent its one extension must clear a doubled
    // window before the fallback (see `shell_watchdog_extended`).
    let extended = ctx.shell_watchdog_extended.contains(&(gi, ti));
    let watchdog = effective_watchdog_deadline(base, remote, extended);
    // Candidate = the tab's sole leaf pane (compute off `session` first so its
    // borrow ends before the `panes` age check below).
    let candidate = (!ctx.shell_watchdog_fired.contains(&(gi, ti)))
        .then(|| ctx.session.worktrees.get(gi).and_then(|g| g.tabs.get(ti)))
        .flatten()
        .map(|t| t.center.pane_ids())
        .filter(|ids| ids.len() == 1)
        .and_then(|ids| ids.first().copied());
    let Some(pid) = candidate.filter(|pid| {
        // "Alive past its deadline with NOTHING ON SCREEN" is the whole premise
        // — so make the blank screen a precondition, not an assumption inherited
        // from `load_steps`. The splash state is keyed by tab INDEX, and a tab
        // close shifts those keys, so a surviving tab could inherit a shell-wait
        // splash it never asked for; without this check the watchdog would then
        // kill that tab's healthy, long-lived pane and hand the user a clean
        // rc-free shell in its place. A pane that has printed anything is by
        // definition not a hung login shell. Neither is one still attaching its
        // saved session: a swap would drop that session for a fresh shell.
        ctx.panes
            .table
            .get(pid)
            .is_some_and(|p| pane_blank_since(p, None) && !p.awaiting_saved_session(watchdog))
            && ctx.panes.pane_age(*pid).is_some_and(|age| age > watchdog)
    }) else {
        return;
    };

    if watchdog_should_extend(remote, extended) {
        // First expiry on a remote tab: extend once instead of stripping the
        // user's shell for a rc-free one — a genuinely hung remote shell still
        // falls back on the doubled window.
        ctx.shell_watchdog_extended.insert((gi, ti));
        tracing::info!(
            target: "thegn::startup",
            pane = pid,
            secs = watchdog.as_secs(),
            "remote startup-shell watchdog expiry: extending the deadline once \
             before falling back (VM bring-up can run long)"
        );
        return;
    }

    ctx.shell_watchdog_fired.insert((gi, ti));
    tracing::warn!(
        target: "thegn::startup",
        pane = pid,
        secs = watchdog.as_secs(),
        "startup-shell watchdog fired: no PTY output within deadline — falling \
         back to a clean rc-free shell"
    );
    let cwd = crate::run::group_cwd(&ctx.session.worktrees[gi])
        .or_else(|| std::env::var("HOME").ok().map(std::path::PathBuf::from));
    let k = (ctx.session.worktrees[gi].name.clone(), ti);
    match crate::run::spawn_clean_shell_pane(ctx.panes, ctx.cfg, cwd.as_deref(), ctx.center) {
        Ok(fresh) => {
            // Drop the hung pane and swap the clean shell into its leaf.
            ctx.panes.table.remove(&pid);
            ctx.panes.forget_spawn_time(pid);
            if let Some(tab) = ctx.session.tab_mut(gi, ti) {
                crate::panes::replace_single_dead_center_pane(tab, pid, fresh);
            }
            ctx.loading_state.remove(&k);
            ctx.loading_remote.remove(&k);
            ctx.model.load_steps.clear();
            ctx.model.status = if remote {
                "Remote shell produced no output within the extended deadline — \
                 fell back to a plain shell. The VM may be slow to bring up, or \
                 your login shell's startup files hang/error in this environment; \
                 your config was left untouched."
                    .into()
            } else {
                "Shell produced no output — fell back to a plain shell. Your login \
                 shell's startup files likely hang or error in this environment \
                 (e.g. dotfiles referencing host-only paths); your config was left \
                 untouched."
                    .into()
            };
            *ctx.need_relayout = true;
        }
        Err(e) => {
            ctx.loading_state.remove(&k);
            ctx.loading_remote.remove(&k);
            ctx.model.load_steps.clear();
            *ctx.center_dormant = true;
            ctx.model.status =
                format!("Shell produced no output and the plain-shell fallback failed: {e}");
        }
    }
    *ctx.dirty = true;
}

/// The degraded set: for each pane whose session FELL BACK to a fresh one
/// (recorded in `degraded_at`), no fresh output past the same watchdog
/// deadline — per the pane's TAB remoteness, extend-once for remote — means
/// the fresh shell hung the way the splash-armed set catches a hung login
/// shell. Swap it ONCE for a clean rc-free shell; a pane that printed
/// anything is not blank (the drain drops those entries lazily, and exits
/// prune their own).
fn tick_degraded(ctx: &mut StartupWatchdogCtx<'_>) {
    if ctx.degraded_at.is_empty() {
        return;
    }
    // Collect the due fires in one immutable pass (tab scan + deadline reads)
    // so the mutable fire below never overlaps them. A pane whose tab can't be
    // resolved (corner/drawer panes never degrade here, but be safe) is skipped.
    let mut due: Vec<(
        u32,
        std::time::Instant,
        usize,
        usize,
        std::time::Duration,
        bool,
        bool,
    )> = Vec::new();
    for (pid, t0) in ctx.degraded_at.iter() {
        // Only live output since the degrade moment means the fresh shell has
        // spoken. Repainted scrollback is historical context, not shell output.
        let Some(pane) = ctx.panes.table.get(pid) else {
            continue;
        };
        if pane
            .output_stamps()
            .0
            .is_some_and(|output_at| output_at >= *t0)
        {
            continue;
        }
        let Some((gi, ti)) = ctx
            .session
            .worktrees
            .iter()
            .enumerate()
            .find_map(|(gi, g)| {
                g.tabs
                    .iter()
                    .position(|t| t.center.pane_ids().contains(pid))
                    .map(|ti| (gi, ti))
            })
        else {
            continue;
        };
        // The pane's TAB remoteness drives the deadline (missing ⇒ the safe
        // long window) — identical policy to `active_watchdog_deadline`.
        let name = ctx.session.worktrees[gi].name.clone();
        let remote = ctx
            .loading_remote
            .get(&(name.clone(), ti))
            .copied()
            .unwrap_or(true);
        let base = active_watchdog_deadline(ctx.loading_remote, &(name, ti));
        let extended = ctx.shell_watchdog_extended.contains(&(gi, ti));
        let deadline = effective_watchdog_deadline(base, remote, extended);
        if t0.elapsed() > deadline {
            due.push((*pid, *t0, gi, ti, deadline, remote, extended));
        }
    }
    for (pid, _since, gi, ti, deadline, remote, extended) in due {
        // Use the pre-tick snapshot for every pane. Two panes in one tab that
        // expire together must both observe the same one-time extension state.
        if watchdog_should_extend(remote, extended) {
            // First expiry on a remote tab: extend once instead of stripping
            // the user's shell (same policy as the splash-armed set). The
            // entry STAYS — the doubled window keeps guarding the pane.
            if ctx.shell_watchdog_extended.insert((gi, ti)) {
                tracing::info!(
                    target: "thegn::startup",
                    pane = pid,
                    secs = deadline.as_secs(),
                    "degraded daemon session watchdog expiry on a remote tab: extending the \
                     deadline once before falling back (VM bring-up can run long)"
                );
            }
            continue;
        }
        // Fire ONCE per pane: drop the entry first so no path below can refire
        // on the next tick.
        ctx.degraded_at.remove(&pid);
        // Sole leaf only — mirror the splash-armed set's single-pane
        // conservatism; a fan-out leaf's swap is out of scope. The entry is
        // already dropped, so this logs once and never refires.
        let sole = ctx.session.worktrees[gi]
            .tabs
            .get(ti)
            .is_some_and(|t| t.center.pane_ids().as_slice() == [pid]);
        if !sole {
            tracing::warn!(
                target: "thegn::startup",
                pane = pid,
                "degraded daemon session never produced output, but its pane is not its \
                 leaf's sole pane — no single-pane swap available"
            );
            continue;
        }
        let (session_id, program) = ctx
            .panes
            .table
            .get(&pid)
            .map(|p| {
                (
                    p.provider_session().map(|ps| ps.session),
                    p.program().to_string(),
                )
            })
            .unwrap_or((None, String::new()));
        tracing::warn!(
            target: "thegn::startup",
            pane = pid, ?session_id, program = %program, secs = deadline.as_secs(),
            "degraded daemon session produced no output within the deadline — swapping \
             in a clean rc-free shell"
        );
        let cwd = crate::run::group_cwd(&ctx.session.worktrees[gi])
            .or_else(|| std::env::var("HOME").ok().map(std::path::PathBuf::from));
        let k = (ctx.session.worktrees[gi].name.clone(), ti);
        match crate::run::spawn_clean_shell_pane(ctx.panes, ctx.cfg, cwd.as_deref(), ctx.center) {
            Ok(fresh) => {
                // Drop the degraded pane and swap the clean shell into its leaf.
                ctx.panes.table.remove(&pid);
                ctx.panes.forget_spawn_time(pid);
                if let Some(tab) = ctx.session.tab_mut(gi, ti) {
                    crate::panes::replace_single_dead_center_pane(tab, pid, fresh);
                }
                // The tab's shell story ended with the degrade — a lingering
                // shell-wait splash entry would re-arm the splash-armed set
                // against the FRESH pane. (`load_steps` re-derives next
                // iteration from `loading_state`.)
                ctx.loading_state.remove(&k);
                ctx.loading_remote.remove(&k);
                ctx.model.status = if remote {
                    REMOTE_DEGRADED_SWAP_STATUS.into()
                } else {
                    "Session died with the daemon and the fresh shell never produced output — \
                     swapped in a clean shell. `thegn doctor bundle` captures diagnostics."
                        .into()
                };
                *ctx.need_relayout = true;
            }
            Err(e) => {
                ctx.loading_state.remove(&k);
                ctx.loading_remote.remove(&k);
                *ctx.center_dormant = true;
                ctx.model.status = format!(
                    "Degraded session's fresh shell produced no output and the clean-shell \
                     fallback failed: {e}"
                );
            }
        }
        *ctx.dirty = true;
    }
}

#[cfg(test)]
#[path = "../platform/startup_watchdog_tests.rs"]
mod tests;
