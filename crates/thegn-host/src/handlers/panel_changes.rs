//! Row-activation dispatch for the panel's changes section — extracted from the
//! event loop (`run.rs`) to keep that god-file flat.

use crate::chrome::FrameModel;
use crate::compositor::Rect;
use crate::focus::{FocusState, Zone};
use crate::panes::Panes;
use crate::run::SidebarState;
use crate::session::Session;

/// Loop state the semantic drill-in needs to open an entity in a new center
/// tab. Mirrors the `CiActionCtx` idiom so `run.rs` (a size-ratcheted god-file)
/// stays lean — the editor-open body lives here, not in the event loop.
pub(crate) struct EntityOpenCtx<'a> {
    pub session: &'a mut Session,
    pub panes: &'a mut Panes,
    pub model: &'a mut FrameModel,
    pub focus: &'a mut FocusState,
    pub sb: &'a mut SidebarState,
    pub need_relayout: &'a mut bool,
    pub center: Rect,
    pub cfg: &'a thegn_core::config::Config,
}

/// Drill into the entity at hit index `i` of the expanded semantic breakdown:
/// resolve its `(path, line)` via `EntitySummary::entity_targets`
/// (which mirrors the renderer's row order one-for-one) and open the file in the
/// editor at that line, exactly like a failing-test jump. `visible_files` is
/// `visible_change_files` for the current view — file rows own
/// `0..visible_files`, the footer owns `visible_files`, entity rows start one
/// past it. Indices at or below the footer are ignored. Returns whether the
/// hit resolved to an entity target and an editor launch was requested; it does
/// not report pane placement or detached-process success.
pub(crate) fn open_entity_at(i: usize, visible_files: usize, ctx: EntityOpenCtx<'_>) -> bool {
    let Some((path, line)) = entity_target_at(&ctx.model.panel, i, visible_files) else {
        return false;
    };
    let cwd = crate::run::active_cwd(ctx.session);
    let pane_placement = crate::panel_util::open_editor(
        ctx.session,
        ctx.panes,
        ctx.cfg,
        &path,
        Some(line as usize),
        cwd.as_deref(),
        ctx.center,
        None,
    );
    if pane_placement {
        ctx.focus.zone = Zone::Center;
    }
    crate::run::refresh_tab_model(ctx.model, ctx.session, ctx.sb);
    *ctx.need_relayout = true;
    true
}

fn entity_target_at(
    panel: &crate::panel::PanelData,
    hit: usize,
    visible_files: usize,
) -> Option<(String, u32)> {
    let base = visible_files + 1;
    if hit < base {
        return None;
    }
    panel
        .entities
        .as_ref()?
        .entity_targets()
        .into_iter()
        .nth(hit - base)
}

/// Everything the Changes-section Enter/activation path touches, bundled so the
/// event loop (`run.rs`, a size-ratcheted god-file) calls one function instead
/// of inlining the branch logic. Mirrors the `CiActionCtx` idiom.
pub(crate) struct ChangesActivateCtx<'a> {
    pub panel_ui: &'a mut crate::panel::PanelUi,
    pub model: &'a mut FrameModel,
    pub session: &'a mut Session,
    pub panes: &'a mut Panes,
    pub focus: &'a mut FocusState,
    pub sb: &'a mut SidebarState,
    pub need_relayout: &'a mut bool,
    pub center: Rect,
    pub cfg: &'a thegn_core::config::Config,
    pub hunk_inflight: &'a mut PreviewOwners,
    pub hunk_tx: &'a tokio::sync::mpsc::Sender<crate::run::HunkMsg>,
    pub submodule_inflight: &'a mut PreviewOwners,
    pub submodule_tx: &'a tokio::sync::mpsc::Sender<SubmodulePreviewMsg>,
    pub waker: &'a termwiz::terminal::TerminalWaker,
    pub hydration_gen: u64,
}

/// True while a non-empty Files filter is live (the Changes list then renders
/// flat in `display_map` order and `panel_ui.cursor` is in display space).
fn files_filter_live(panel_ui: &crate::panel::PanelUi) -> bool {
    panel_ui
        .git
        .filter
        .as_ref()
        .is_some_and(|f| f.view == crate::panel::gitui::GitView::Files && !f.query.is_empty())
}

/// Map a panel cursor to a SOURCE index into `model.panel.changes`. Under a
/// live filter the cursor is a display position; otherwise it is the index.
pub(crate) fn source_index(
    panel_ui: &crate::panel::PanelUi,
    model: &FrameModel,
    cursor: usize,
) -> Option<usize> {
    if files_filter_live(panel_ui) {
        crate::panel::gitui::display_map(
            &panel_ui.git,
            crate::panel::gitui::GitView::Files,
            &model.panel,
        )
        .get(cursor)
        .copied()
    } else {
        Some(cursor)
    }
}

/// Resolve a Changes hit into `(source, display)` indices according to the
/// renderer that emitted it. The accordion uses source indices; the Git frame
/// uses filtered display positions.
pub(crate) fn resolve_change_hit(
    panel_ui: &crate::panel::PanelUi,
    model: &FrameModel,
    hit: usize,
    git_frame: bool,
) -> Option<(usize, usize)> {
    if git_frame {
        Some((source_index(panel_ui, model, hit)?, hit))
    } else {
        Some((hit, display_index(panel_ui, model, hit)?))
    }
}

/// Map a clicked SOURCE index into the cursor's display space. Filtered Changes
/// rows preserve source hit indices while the keyboard cursor counts matches.
pub(crate) fn display_index(
    panel_ui: &crate::panel::PanelUi,
    model: &FrameModel,
    source: usize,
) -> Option<usize> {
    if files_filter_live(panel_ui) {
        crate::panel::gitui::display_map(
            &panel_ui.git,
            crate::panel::gitui::GitView::Files,
            &model.panel,
        )
        .iter()
        .position(|&index| index == source)
    } else {
        Some(source)
    }
}

/// Path of the non-submodule conflict row at SOURCE index `src`, if it is one.
fn conflict_path_at(model: &FrameModel, src: usize) -> Option<String> {
    model
        .panel
        .changes
        .get(src)
        .filter(|c| c.stage == crate::panel::Stage::Conflict && c.submodule.is_none())
        .map(|c| c.path.clone())
}

fn open_conflict(ctx: &mut ChangesActivateCtx<'_>, path: &str) {
    let cwd = crate::run::active_cwd(ctx.session);
    if crate::panel_util::open_editor(
        ctx.session,
        ctx.panes,
        ctx.cfg,
        path,
        None,
        cwd.as_deref(),
        ctx.center,
        None,
    ) {
        ctx.focus.zone = Zone::Center;
    }
    crate::run::refresh_tab_model(ctx.model, ctx.session, ctx.sb);
    *ctx.need_relayout = true;
}

/// Activate the cursor row of the changes section on Enter. Dispatches by row:
/// a **conflict** file opens in the editor for resolution; an **entity** row in
/// the expanded semantic breakdown (`cursor > changes.len()`) drills into its
/// definition; the **semantic footer** (`cursor == changes.len()`) toggles the
/// breakdown and widens a resting panel so it's readable; any other **file** row
/// toggles its summary preview. A plain file row is reserved for the git
/// staging drill dispatched by the row-mode key handler.
pub(crate) fn select_changes_row(mut ctx: ChangesActivateCtx<'_>) {
    let cursor = ctx.panel_ui.cursor;
    // Boundaries in the VISIBLE cursor space (collapsed merge-incoming rows
    // are not file rows here) — see `visible_change_files`.
    let deep = ctx.panel_ui.width != crate::layout::PanelWidth::Normal;
    let n = crate::panel::visible_change_files(&ctx.model.panel, deep);

    let filtering = files_filter_live(ctx.panel_ui);
    if filtering {
        // Footer and entity rows are not rendered under a filter.
        let Some(src) = source_index(ctx.panel_ui, ctx.model, cursor) else {
            return;
        };
        if let Some(path) = conflict_path_at(ctx.model, src) {
            open_conflict(&mut ctx, &path);
            return;
        }
        if ctx
            .model
            .panel
            .changes
            .get(src)
            .is_some_and(|row| row.submodule.is_none())
        {
            return;
        }
        let total = ctx.model.panel.changes.len();
        toggle_change_selection(
            src,
            total,
            ctx.panel_ui,
            ctx.model,
            ctx.session,
            ctx.hunk_inflight,
            ctx.hunk_tx,
            ctx.submodule_inflight,
            ctx.submodule_tx,
            ctx.waker,
            ctx.hydration_gen,
        );
        return;
    }

    if cursor < n
        && let Some(path) = conflict_path_at(ctx.model, cursor)
    {
        open_conflict(&mut ctx, &path);
        return;
    }

    if cursor > n {
        open_entity_at(
            cursor,
            n,
            EntityOpenCtx {
                session: ctx.session,
                panes: ctx.panes,
                model: ctx.model,
                focus: ctx.focus,
                sb: ctx.sb,
                need_relayout: ctx.need_relayout,
                center: ctx.center,
                cfg: ctx.cfg,
            },
        );
        return;
    }

    let on_footer = cursor == n;
    if cursor < n
        && ctx
            .model
            .panel
            .changes
            .get(cursor)
            .is_some_and(|row| row.submodule.is_none())
    {
        return;
    }
    toggle_change_selection(
        cursor,
        n,
        ctx.panel_ui,
        ctx.model,
        ctx.session,
        ctx.hunk_inflight,
        ctx.hunk_tx,
        ctx.submodule_inflight,
        ctx.submodule_tx,
        ctx.waker,
        ctx.hydration_gen,
    );
    // Expanding the semantic footer widens a resting panel so the per-entity
    // breakdown is readable (like Files / Notifications).
    if on_footer
        && ctx.panel_ui.impact_open
        && ctx.panel_ui.width == crate::layout::PanelWidth::Normal
    {
        ctx.panel_ui.width = crate::layout::PanelWidth::Half;
        ctx.panel_ui.remember_width();
        *ctx.need_relayout = true;
    }
}

/// Keep the inline preview on the keyboard cursor at Half width. At the
/// resting width the staging-first interaction has no inline preview.
#[allow(clippy::too_many_arguments)]
pub(crate) fn follow_change_cursor(
    panel_ui: &mut crate::panel::PanelUi,
    model: &FrameModel,
    session: &Session,
    hunk_inflight: &mut PreviewOwners,
    hunk_tx: &tokio::sync::mpsc::Sender<crate::run::HunkMsg>,
    submodule_inflight: &mut PreviewOwners,
    submodule_tx: &tokio::sync::mpsc::Sender<SubmodulePreviewMsg>,
    waker: &termwiz::terminal::TerminalWaker,
    generation: u64,
) {
    match follow_change_cursor_target(panel_ui, model) {
        Some(None) => panel_ui.chg_sel = None,
        Some(Some(cursor)) => toggle_change_selection(
            cursor,
            if files_filter_live(panel_ui) {
                model.panel.changes.len()
            } else {
                crate::panel::visible_change_files(&model.panel, true)
            },
            panel_ui,
            model,
            session,
            hunk_inflight,
            hunk_tx,
            submodule_inflight,
            submodule_tx,
            waker,
            generation,
        ),
        None => {}
    }
}

fn follow_change_cursor_target(
    panel_ui: &crate::panel::PanelUi,
    model: &FrameModel,
) -> Option<Option<usize>> {
    if panel_ui.open != crate::panel::Section::Changes {
        return None;
    }
    if panel_ui.width == crate::layout::PanelWidth::Normal {
        return Some(None);
    }
    if panel_ui.width != crate::layout::PanelWidth::Half || !panel_ui.row_mode {
        return None;
    }
    let bound = if files_filter_live(panel_ui) {
        crate::panel::gitui::display_map(
            &panel_ui.git,
            crate::panel::gitui::GitView::Files,
            &model.panel,
        )
        .len()
    } else {
        crate::panel::visible_change_files(&model.panel, true)
    };
    if panel_ui.cursor >= bound {
        return None;
    }
    let target = source_index(panel_ui, model, panel_ui.cursor)?;
    (panel_ui.chg_sel != Some(target)).then_some(Some(target))
}

/// Activate row `i` of the changes section.
///
/// The change-file rows own hit indices `0..changes.len()`; the *semantic-impact
/// footer* is the one row past them (hit index `changes.len()`), so activating it
/// toggles its inline breakdown (`impact_open`) rather than a file preview. For a
/// file row this toggles the selection onto row `i` (re-selecting dismisses the
/// preview) and kicks the background hunk fetch for newly-selected paths.
#[allow(clippy::too_many_arguments)]
pub(crate) fn toggle_change_selection(
    i: usize,
    visible_files: usize,
    panel_ui: &mut crate::panel::PanelUi,
    model: &FrameModel,
    session: &crate::session::Session,
    hunk_inflight: &mut PreviewOwners,
    hunk_tx: &tokio::sync::mpsc::Sender<crate::run::HunkMsg>,
    submodule_inflight: &mut PreviewOwners,
    submodule_tx: &tokio::sync::mpsc::Sender<SubmodulePreviewMsg>,
    waker: &termwiz::terminal::TerminalWaker,
    generation: u64,
) {
    // The semantic-impact footer sits one past the last VISIBLE file row.
    if i == visible_files && model.panel.entities.is_some() {
        panel_ui.impact_open = !panel_ui.impact_open;
        return;
    }
    // Never select past the visible file rows (a collapsed incoming file).
    // Without entities there is no footer row at `visible_files`, so that
    // index is past the visible files too (a stale cursor left on a footer
    // that a refresh removed).
    if i >= visible_files {
        return;
    }
    if panel_ui.chg_sel == Some(i) {
        panel_ui.chg_sel = None;
        return;
    }
    panel_ui.chg_sel = Some(i);
    start_selected_preview(
        panel_ui,
        model,
        session,
        hunk_inflight,
        hunk_tx,
        submodule_inflight,
        submodule_tx,
        waker,
        generation,
    );
}

#[derive(Debug, PartialEq, Eq)]
enum PreviewTarget {
    Hunk(String),
    Submodule(usize),
}

fn selected_preview_target(
    panel_ui: &crate::panel::PanelUi,
    model: &FrameModel,
) -> Option<PreviewTarget> {
    let index = panel_ui.chg_sel?;
    let row = model.panel.changes.get(index)?;
    if let Some(submodule) = row.submodule.as_ref() {
        return submodule
            .summary
            .is_none()
            .then_some(PreviewTarget::Submodule(index));
    }
    if row.stage == crate::panel::Stage::Untracked || panel_ui.hunks_banked(&row.path) {
        return None;
    }
    Some(PreviewTarget::Hunk(row.path.clone()))
}

/// Start a preview for the current selection if it is eligible and has a free
/// per-kind slot. Completions call this again so only the latest selection is
/// retried after capacity becomes available.
#[allow(clippy::too_many_arguments)]
pub(crate) fn start_selected_preview(
    panel_ui: &crate::panel::PanelUi,
    model: &FrameModel,
    session: &Session,
    hunk_inflight: &mut PreviewOwners,
    hunk_tx: &tokio::sync::mpsc::Sender<crate::run::HunkMsg>,
    submodule_inflight: &mut PreviewOwners,
    submodule_tx: &tokio::sync::mpsc::Sender<SubmodulePreviewMsg>,
    waker: &termwiz::terminal::TerminalWaker,
    generation: u64,
) {
    match selected_preview_target(panel_ui, model) {
        Some(PreviewTarget::Hunk(path)) => crate::run::spawn_hunk_fetch(
            &path,
            session,
            panel_ui,
            hunk_inflight,
            hunk_tx,
            waker,
            generation,
        ),
        Some(PreviewTarget::Submodule(index)) => {
            if let Some(row) = model.panel.changes.get(index) {
                spawn_submodule_preview(
                    row,
                    session,
                    submodule_inflight,
                    submodule_tx,
                    waker,
                    generation,
                );
            }
        }
        None => {}
    }
}

/// Monotonic counters for one `PreviewOwners` table (THE-390 item 8).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PreviewStats {
    pub started: u64,
    pub refused_duplicate: u64,
    pub refused_cap: u64,
    pub completed: u64,
    pub stale_drops: u64,
    pub cleared_owners: u64,
    pub high_water: usize,
}

/// Monotonic ownership tokens prevent late workers from clearing a replacement
/// job for the same path after a refresh or worktree switch.
#[derive(Debug, Default)]
pub(crate) struct PreviewOwners {
    next: u64,
    owners: std::collections::HashMap<String, u64>,
    active_tokens: std::collections::HashSet<(String, u64)>,
    cancel_handles:
        std::collections::HashMap<(String, u64), std::sync::Arc<std::sync::atomic::AtomicBool>>,
    running: usize,
    stats: PreviewStats,
    permits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

/// Maximum blocking Git preview jobs across hunks and submodule previews.
pub(crate) const MAX_ACTIVE_PREVIEW_JOBS: usize = 4;

impl PreviewOwners {
    pub(crate) fn with_permits(permits: std::sync::Arc<std::sync::atomic::AtomicUsize>) -> Self {
        Self {
            permits,
            ..Self::default()
        }
    }

    pub(crate) fn begin(&mut self, key: &str) -> Option<u64> {
        if self.owners.contains_key(key) {
            self.stats.refused_duplicate = self.stats.refused_duplicate.saturating_add(1);
            tracing::debug!(
                target: "thegn::preview",
                key,
                "preview job coalesced into the running one"
            );
            return None;
        }
        let mut active = self.permits.load(std::sync::atomic::Ordering::Acquire);
        loop {
            if active >= MAX_ACTIVE_PREVIEW_JOBS {
                self.stats.refused_cap = self.stats.refused_cap.saturating_add(1);
                tracing::debug!(
                    target: "thegn::preview",
                    running = active,
                    "preview job refused at the global active job cap"
                );
                return None;
            }
            match self.permits.compare_exchange_weak(
                active,
                active + 1,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(observed) => active = observed,
            }
        }
        if self.next == u64::MAX {
            self.permits
                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            return None;
        }
        self.next = self.next.saturating_add(1);
        self.owners.insert(key.to_owned(), self.next);
        self.active_tokens.insert((key.to_owned(), self.next));
        self.cancel_handles.insert(
            (key.to_owned(), self.next),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        self.running = self.running.saturating_add(1);
        self.stats.started = self.stats.started.saturating_add(1);
        self.stats.high_water = self.stats.high_water.max(self.running);
        Some(self.next)
    }

    pub(crate) fn finish(&mut self, key: &str, token: u64) -> bool {
        let token_key = (key.to_owned(), token);
        if self.active_tokens.remove(&token_key) {
            self.running = self.running.saturating_sub(1);
            self.permits
                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        }
        self.cancel_handles.remove(&token_key);
        if self.owners.get(key) != Some(&token) {
            self.stats.stale_drops = self.stats.stale_drops.saturating_add(1);
            tracing::debug!(
                target: "thegn::preview",
                key,
                token,
                stats = ?self.stats,
                "stale preview completion dropped"
            );
            return false;
        }
        self.owners.remove(key);
        self.stats.completed = self.stats.completed.saturating_add(1);
        true
    }

    pub(crate) fn clear(&mut self) {
        for cancel in self.cancel_handles.values() {
            cancel.store(true, std::sync::atomic::Ordering::Release);
        }
        self.stats.cleared_owners = self
            .stats
            .cleared_owners
            .saturating_add(u64::try_from(self.owners.len()).unwrap_or(u64::MAX));
        self.owners.clear();
    }

    pub(crate) fn cancel_flag(
        &self,
        key: &str,
        token: u64,
    ) -> Option<std::sync::Arc<std::sync::atomic::AtomicBool>> {
        self.cancel_handles.get(&(key.to_owned(), token)).cloned()
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> PreviewStats {
        self.stats
    }
}

/// The ownership key of one preview job: its worktree and repository-relative path.
/// NUL separates the parts because neither path component may contain it.
/// Lossy conversion preserves the existing string-key model; invalid UTF-8 paths can
/// share a key when their worktree spellings collapse to the same replacement text.
#[cfg(test)]
pub(crate) fn preview_key(worktree: &std::path::Path, path: &str) -> String {
    format!("{}\0{}", worktree.to_string_lossy(), path)
}

pub(crate) fn preview_job_key(
    worktree: &std::path::Path,
    generation: u64,
    kind: &str,
    path: &str,
) -> String {
    format!(
        "{}\0{generation}\0{kind}\0{path}",
        worktree.to_string_lossy()
    )
}

pub(crate) fn preview_completion_is_current(
    owns_token: bool,
    generation: u64,
    active_generation: u64,
    worktree: &std::path::Path,
    active_worktree: &std::path::Path,
) -> bool {
    owns_token && generation == active_generation && worktree == active_worktree
}

pub(crate) type SubmodulePreviewMsg = (
    u64,
    u64,
    std::path::PathBuf,
    String,
    thegn_svc::git::PanelGitRead<thegn_core::submodule::SubmoduleSummary>,
);

/// Fetch a bounded, local-object-only gitlink summary off the event loop.
/// Failures become an explicit unavailable summary so the preview keeps the
/// two pointer IDs and never spins or fetches indefinitely.
fn spawn_submodule_preview(
    row: &crate::panel::ChangeRow,
    session: &crate::session::Session,
    inflight: &mut PreviewOwners,
    tx: &tokio::sync::mpsc::Sender<SubmodulePreviewMsg>,
    waker: &termwiz::terminal::TerminalWaker,
    generation: u64,
) {
    const LIMIT: usize = 8;
    let Some(submodule) = row
        .submodule
        .as_ref()
        .filter(|submodule| submodule.summary.is_none())
    else {
        return;
    };
    let wt = crate::hydrate::active_tab_path(session);
    let key = preview_job_key(&wt, generation, "submodule", &row.path);
    let Some(token) = inflight.begin(&key) else {
        return;
    };
    let Some(cancel) = inflight.cancel_flag(&key, token) else {
        return;
    };
    let path = row.path.clone();
    let old = submodule.diff.old_sha.clone();
    let new = submodule.diff.new_sha.clone();
    let tx = tx.clone();
    let waker = waker.clone();
    tokio::task::spawn_blocking(move || {
        let policy = thegn_core::git_run::GitPolicy::read(std::time::Duration::from_secs(10));
        let summary = match thegn_core::remote::GitLoc::for_worktree_checked(&wt) {
            Ok(loc) => {
                let loc = submodule_loc(loc, &path);
                thegn_svc::git::panel_submodule_preview(&loc, &old, &new, LIMIT, &policy, &cancel)
            }
            Err(error) => thegn_svc::git::PanelGitRead::Io(error),
        };
        // best-effort: a closed receiver means the terminal event loop is exiting.
        if tx
            .blocking_send((generation, token, wt, path, summary))
            .is_ok()
            && waker.wake().is_err()
        {
            tracing::debug!("submodule preview wake dropped during shutdown");
        }
    });
}

/// Point the summary read at the nested repository. The backend keeps the
/// path parameter for implementations that can use it directly; the CLI
/// backend runs its bounded log in the supplied location.
fn submodule_loc(
    loc: thegn_core::remote::GitLoc,
    submodule_path: &str,
) -> thegn_core::remote::GitLoc {
    use thegn_core::remote::GitLoc;
    match loc {
        GitLoc::Local(root) => GitLoc::Local(root.join(submodule_path)),
        GitLoc::Remote { ssh, path } => GitLoc::Remote {
            ssh,
            path: format!("{}/{}", path.trim_end_matches('/'), submodule_path),
        },
        GitLoc::Provider {
            control_prefix,
            path,
        } => GitLoc::Provider {
            control_prefix,
            path: format!("{}/{}", path.trim_end_matches('/'), submodule_path),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FrameModel, MAX_ACTIVE_PREVIEW_JOBS, PreviewOwners, PreviewStats, PreviewTarget,
        conflict_path_at, display_index, entity_target_at, files_filter_live,
        follow_change_cursor_target, preview_completion_is_current, preview_job_key, preview_key,
        resolve_change_hit, selected_preview_target, source_index,
    };

    #[test]
    fn begin_refuses_past_the_active_job_cap() {
        let mut owners = PreviewOwners::default();
        let tokens: Vec<_> = (0..MAX_ACTIVE_PREVIEW_JOBS)
            .map(|index| owners.begin(&format!("path-{index}")).unwrap())
            .collect();

        assert_eq!(owners.begin("fifth-path"), None);
        assert!(owners.finish("path-0", tokens[0]));
        assert!(owners.begin("fifth-path").is_some());
    }

    #[test]
    fn selection_storm_stays_bounded_and_retries_the_latest_selection() {
        let permits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut hunks = PreviewOwners::with_permits(std::sync::Arc::clone(&permits));
        let mut submodules = PreviewOwners::with_permits(std::sync::Arc::clone(&permits));
        let hunk_tokens: Vec<_> = (0..3)
            .map(|index| hunks.begin(&format!("hunk-{index}")).unwrap())
            .collect();

        assert!(submodules.begin("submodule-0").is_some());
        for index in 0..128 {
            assert_eq!(hunks.begin(&format!("selected-{index}")), None);
        }
        assert_eq!(
            permits.load(std::sync::atomic::Ordering::Acquire),
            MAX_ACTIVE_PREVIEW_JOBS
        );
        assert!(hunks.finish("hunk-0", hunk_tokens[0]));
        assert!(hunks.begin("latest-selected").is_some());
        assert_eq!(
            permits.load(std::sync::atomic::Ordering::Acquire),
            MAX_ACTIVE_PREVIEW_JOBS
        );
    }

    #[test]
    fn cleared_jobs_hold_their_slot_until_they_report() {
        let mut owners = PreviewOwners::default();
        let tokens: Vec<_> = (0..MAX_ACTIVE_PREVIEW_JOBS)
            .map(|index| owners.begin(&format!("path-{index}")).unwrap())
            .collect();

        owners.clear();
        assert_eq!(owners.begin("new-path"), None);
        assert!(!owners.finish("path-0", tokens[0]));
        assert!(owners.begin("new-path").is_some());
    }

    #[test]
    fn clearing_preview_owners_signals_the_worker_shared_cancel_handle() {
        let mut owners = PreviewOwners::default();
        let token = owners.begin("provider-hunk").unwrap();
        let cancel = owners.cancel_flag("provider-hunk", token).unwrap();

        owners.clear();

        assert!(cancel.load(std::sync::atomic::Ordering::Acquire));
        assert!(!owners.finish("provider-hunk", token));
    }

    #[test]
    fn selected_preview_target_picks_the_selected_unbanked_row() {
        let mut model = FrameModel::default();
        let mut ui = crate::panel::PanelUi::default();
        assert_eq!(selected_preview_target(&ui, &model), None);
        ui.chg_sel = Some(0);
        assert_eq!(selected_preview_target(&ui, &model), None);

        model.panel.changes.push(crate::panel::ChangeRow {
            path: "a.rs".into(),
            ..Default::default()
        });
        ui.chg_sel = Some(0);
        assert_eq!(
            selected_preview_target(&ui, &model),
            Some(PreviewTarget::Hunk("a.rs".into()))
        );
        ui.bank_hunks("a.rs".into(), Ok(Vec::new()));
        assert_eq!(selected_preview_target(&ui, &model), None);
        ui.clear_hunks();
        assert_eq!(
            selected_preview_target(&ui, &model),
            Some(PreviewTarget::Hunk("a.rs".into()))
        );
        ui.bank_hunks("a.rs".into(), Err(()));
        assert!(ui.hunks_banked("a.rs"));
        assert_eq!(selected_preview_target(&ui, &model), None);

        model.panel.changes[0].stage = crate::panel::Stage::Untracked;
        ui.clear_hunks();
        assert_eq!(selected_preview_target(&ui, &model), None);

        model.panel.changes[0] = crate::panel::ChangeRow {
            path: "submodule".into(),
            submodule: Some(crate::panel::SubmoduleChange {
                diff: thegn_core::submodule::SubmoduleDiff {
                    path: "submodule".into(),
                    old_sha: "old".into(),
                    new_sha: "new".into(),
                    kind: thegn_core::submodule::SubmoduleDiffKind::Changed,
                },
                state: None,
                summary: None,
            }),
            ..Default::default()
        };
        assert_eq!(
            selected_preview_target(&ui, &model),
            Some(PreviewTarget::Submodule(0))
        );
        model.panel.changes[0]
            .submodule
            .as_mut()
            .expect("submodule fixture")
            .summary = Some(thegn_core::submodule::SubmoduleSummary::bounded(
            thegn_core::submodule::SubmoduleDirection::Unknown,
            Vec::new(),
            8,
            true,
        ));
        assert_eq!(selected_preview_target(&ui, &model), None);
    }

    #[test]
    fn footer_index_without_entities_never_selects_a_hidden_incoming_row() {
        use crate::platform::sound_process::test_support;
        if !test_support::UNIX {
            return;
        }
        // Resting width with a live merge: one local row is visible and the
        // incoming row is collapsed under the divider. With no semantic
        // footer, index `visible_files` (a stale cursor left on a footer a
        // refresh removed) must not select the hidden incoming row.
        let mut model = FrameModel::default();
        model.panel.changes.push(crate::panel::ChangeRow {
            path: "local.rs".into(),
            ..Default::default()
        });
        model.panel.changes.push(crate::panel::ChangeRow {
            path: "incoming.rs".into(),
            incoming: true,
            stage: crate::panel::Stage::Untracked,
            ..Default::default()
        });
        let visible = crate::panel::visible_change_files(&model.panel, false);
        assert_eq!(visible, 1);
        assert!(model.panel.entities.is_none());
        let mut ui = crate::panel::PanelUi::default();
        let session = crate::session::Session::default();
        let mut hunk_inflight = PreviewOwners::default();
        let mut submodule_inflight = PreviewOwners::default();
        let (hunk_tx, _hunk_rx) = tokio::sync::mpsc::channel(1);
        let (submodule_tx, _submodule_rx) = tokio::sync::mpsc::channel(1);
        let (waker, _fixture) = test_support::test_waker();

        super::toggle_change_selection(
            visible,
            visible,
            &mut ui,
            &model,
            &session,
            &mut hunk_inflight,
            &hunk_tx,
            &mut submodule_inflight,
            &submodule_tx,
            &waker,
            0,
        );

        assert_eq!(
            ui.chg_sel, None,
            "the collapsed incoming row stays unselected"
        );
        assert!(!ui.impact_open, "there is no footer to toggle");
    }

    #[test]
    fn duplicate_path_owner_is_refused_until_completed() {
        let mut owners = PreviewOwners::default();
        let first = owners.begin("src/lib.rs").unwrap();
        assert_eq!(owners.begin("src/lib.rs"), None);
        assert!(owners.finish("src/lib.rs", first));
    }

    #[test]
    fn stale_completion_cannot_remove_a_replacement_owner() {
        let mut owners = PreviewOwners::default();
        let stale = owners.begin("src/lib.rs").unwrap();
        owners.clear();
        let current = owners.begin("src/lib.rs").unwrap();

        assert!(!owners.finish("src/lib.rs", stale));
        assert_eq!(owners.begin("src/lib.rs"), None);
        assert!(owners.finish("src/lib.rs", current));
    }

    #[test]
    fn preview_stats_count_starts_refusals_and_completions() {
        let mut owners = PreviewOwners::default();
        let tokens: Vec<_> = (0..MAX_ACTIVE_PREVIEW_JOBS)
            .map(|index| owners.begin(&format!("path-{index}")).unwrap())
            .collect();

        assert_eq!(owners.begin("path-0"), None);
        assert_eq!(owners.begin("fifth"), None);
        assert!(owners.finish("path-0", tokens[0]));

        assert_eq!(
            owners.stats(),
            PreviewStats {
                started: 4,
                refused_duplicate: 1,
                refused_cap: 1,
                completed: 1,
                stale_drops: 0,
                cleared_owners: 0,
                high_water: 4,
            }
        );
    }

    #[test]
    fn preview_stats_count_stale_drops_and_cleared_owners() {
        let mut owners = PreviewOwners::default();
        let stale = owners.begin("a.rs").unwrap();
        owners.clear();
        let current = owners.begin("a.rs").unwrap();

        assert!(!owners.finish("a.rs", stale));
        assert_eq!(owners.stats().stale_drops, 1);
        assert_eq!(owners.stats().completed, 0);
        assert_eq!(owners.stats().cleared_owners, 1);
        assert!(owners.finish("a.rs", current));
        assert_eq!(owners.stats().completed, 1);
    }

    #[test]
    fn preview_high_water_keeps_the_maximum_after_completions() {
        let mut owners = PreviewOwners::default();
        let tokens: Vec<_> = (0..3)
            .map(|index| owners.begin(&format!("path-{index}")).unwrap())
            .collect();
        for (index, token) in tokens.into_iter().enumerate() {
            assert!(owners.finish(&format!("path-{index}"), token));
        }
        assert!(owners.begin("later").is_some());

        assert_eq!(owners.stats().high_water, 3);
        assert_eq!(owners.stats().started, 4);
    }

    #[test]
    fn preview_key_separates_worktree_and_path() {
        use std::path::Path;

        assert_ne!(
            preview_key(Path::new("/w/a"), "x.rs"),
            preview_key(Path::new("/w/b"), "x.rs")
        );
        assert_ne!(
            preview_key(Path::new("/w/a"), "x.rs"),
            preview_key(Path::new("/w/a"), "y.rs")
        );
        assert_eq!(
            preview_key(Path::new("/w/a"), "x.rs"),
            preview_key(Path::new("/w/a"), "x.rs")
        );
    }

    #[test]
    fn preview_keys_of_distinct_pairs_are_distinct() {
        use std::path::Path;

        let worktrees = ["/w/a", "/w/a/b", "/w"];
        let paths = ["b/x.rs", "x.rs", "a/b/x.rs"];
        let keys: std::collections::HashSet<String> = worktrees
            .iter()
            .flat_map(|worktree| {
                paths
                    .iter()
                    .map(move |path| preview_key(Path::new(worktree), path))
            })
            .collect();
        assert_eq!(keys.len(), 9);
    }

    #[test]
    fn same_path_in_two_worktrees_starts_two_jobs() {
        use std::path::Path;

        let mut owners = PreviewOwners::default();
        let key_a = preview_key(Path::new("/w/a"), "x.rs");
        let key_b = preview_key(Path::new("/w/b"), "x.rs");
        assert!(owners.begin(&key_a).is_some());
        assert!(owners.begin(&key_b).is_some());
        assert_eq!(owners.begin(&key_a), None);
        assert_eq!(owners.stats().refused_duplicate, 1);
        assert_eq!(owners.stats().started, 2);
    }

    #[test]
    fn a_completion_from_the_old_worktree_cannot_clear_the_new_owner() {
        use std::path::Path;

        let mut owners = PreviewOwners::default();
        let key_a = preview_job_key(Path::new("/w/a"), 1, "hunk", "x.rs");
        let token_a = owners.begin(&key_a).unwrap();
        owners.clear();
        let key_b = preview_job_key(Path::new("/w/b"), 2, "hunk", "x.rs");
        let token_b = owners.begin(&key_b).unwrap();
        assert!(!owners.finish(&key_a, token_a));
        assert!(!preview_completion_is_current(
            false,
            1,
            2,
            Path::new("/w/a"),
            Path::new("/w/b")
        ));
        assert_eq!(owners.begin(&key_b), None);
        assert!(owners.finish(&key_b, token_b));
    }

    #[test]
    fn preview_owner_identity_includes_generation_and_operation() {
        use std::path::Path;

        let wt = Path::new("/w/repo");
        let hunk = preview_job_key(wt, 7, "hunk", "same.rs");
        assert_ne!(hunk, preview_job_key(wt, 8, "hunk", "same.rs"));
        assert_ne!(hunk, preview_job_key(wt, 7, "submodule", "same.rs"));
        assert!(preview_completion_is_current(true, 7, 7, wt, wt));
        assert!(!preview_completion_is_current(true, 7, 8, wt, wt));
    }

    #[test]
    fn a_completion_under_the_other_worktrees_key_is_stale() {
        use std::path::Path;

        let mut owners = PreviewOwners::default();
        let key_a = preview_key(Path::new("/w/a"), "x.rs");
        let token_a = owners.begin(&key_a).unwrap();
        let key_b = preview_key(Path::new("/w/b"), "x.rs");
        assert!(!owners.finish(&key_b, token_a));
        assert_eq!(owners.stats().stale_drops, 1);
        assert_eq!(owners.begin(&key_a), None);
        assert!(owners.finish(&key_a, token_a));
    }

    #[test]
    fn mismatched_completion_does_not_release_a_preview_permit() {
        use std::path::Path;

        let permits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut owners = PreviewOwners::with_permits(std::sync::Arc::clone(&permits));
        let key = preview_job_key(Path::new("/w/repo"), 1, "hunk", "x.rs");
        let token = owners.begin(&key).unwrap();

        assert!(!owners.finish("wrong-key", token));
        assert_eq!(permits.load(std::sync::atomic::Ordering::Acquire), 1);
        assert_eq!(owners.begin(&key), None);

        assert!(owners.finish(&key, token));
        assert_eq!(permits.load(std::sync::atomic::Ordering::Acquire), 0);
        assert!(!owners.finish(&key, token));
        assert_eq!(permits.load(std::sync::atomic::Ordering::Acquire), 0);
    }

    #[test]
    fn follow_change_cursor_selects_at_half_only() {
        let mut model = FrameModel::default();
        model.panel.changes.push(crate::panel::ChangeRow {
            path: "f.rs".into(),
            ..Default::default()
        });
        let mut ui = crate::panel::PanelUi {
            open: crate::panel::Section::Changes,
            width: crate::layout::PanelWidth::Half,
            row_mode: true,
            ..Default::default()
        };
        assert_eq!(follow_change_cursor_target(&ui, &model), Some(Some(0)));
        ui.width = crate::layout::PanelWidth::Full;
        assert_eq!(follow_change_cursor_target(&ui, &model), None);
        ui.width = crate::layout::PanelWidth::Normal;
        assert_eq!(follow_change_cursor_target(&ui, &model), Some(None));
    }

    fn filter_fixture(query: &str, paths: &[&str]) -> (crate::panel::PanelUi, FrameModel) {
        let mut model = FrameModel::default();
        for p in paths {
            model.panel.changes.push(crate::panel::ChangeRow {
                path: (*p).into(),
                ..Default::default()
            });
        }
        let mut ui = crate::panel::PanelUi {
            open: crate::panel::Section::Changes,
            width: crate::layout::PanelWidth::Half,
            row_mode: true,
            ..Default::default()
        };
        ui.git.filter = Some(crate::panel::gitui::ListFilter {
            view: crate::panel::gitui::GitView::Files,
            query: query.into(),
            editing: false,
            map: Vec::new(),
        });
        (ui, model)
    }

    #[test]
    fn follow_cursor_uses_source_index_under_filter() {
        let (mut ui, model) =
            filter_fixture("main", &["src/main.rs", "src/lib.rs", "docs/main.md"]);
        let map = crate::panel::gitui::display_map(
            &ui.git,
            crate::panel::gitui::GitView::Files,
            &model.panel,
        );
        assert_eq!(map.len(), 2);
        assert!(map.contains(&2));
        let pos = map.iter().position(|&s| s == 2).unwrap();
        ui.cursor = pos;
        assert_eq!(follow_change_cursor_target(&ui, &model), Some(Some(2)));
        assert_eq!(source_index(&ui, &model, pos), Some(2));
        assert_eq!(display_index(&ui, &model, 2), Some(pos));
        // Already selected on the source index: no re-toggle.
        ui.chg_sel = Some(2);
        assert_eq!(follow_change_cursor_target(&ui, &model), None);
    }

    #[test]
    fn filtered_change_hit_resolves_from_each_renderers_index_space() {
        let (ui, mut model) =
            filter_fixture("main", &["src/lib.rs", "src/main.rs", "docs/main.md"]);
        model.panel.changes[2].submodule = Some(crate::panel::SubmoduleChange {
            diff: thegn_core::submodule::SubmoduleDiff {
                path: "docs/main.md".into(),
                old_sha: "old".into(),
                new_sha: "new".into(),
                kind: thegn_core::submodule::SubmoduleDiffKind::Changed,
            },
            state: None,
            summary: None,
        });
        assert_eq!(resolve_change_hit(&ui, &model, 1, true), Some((2, 1)));
        assert_eq!(resolve_change_hit(&ui, &model, 2, false), Some((2, 1)));
        assert_eq!(resolve_change_hit(&ui, &model, 0, false), None);
        let (source, _) = resolve_change_hit(&ui, &model, 1, true).unwrap();
        assert!(model.panel.changes[source].submodule.is_some());
    }

    #[test]
    fn entity_open_contract_reports_target_resolution() {
        use thegn_core::semantic::{EntityChange, EntityKind, EntitySummary, Touch};

        let panel = crate::panel::PanelData {
            entities: Some(EntitySummary::new(vec![(
                "src/a.rs".into(),
                vec![EntityChange {
                    kind: EntityKind::Function,
                    name: "run".into(),
                    added: 1,
                    deleted: 0,
                    touch: Touch::Added,
                    start_line: 7,
                }],
            )])),
            ..Default::default()
        };
        assert_eq!(entity_target_at(&panel, 2, 1), Some(("src/a.rs".into(), 7)));
        assert_eq!(entity_target_at(&panel, 1, 1), None);
    }

    #[test]
    fn follow_cursor_past_filtered_length_selects_nothing() {
        let (mut ui, model) =
            filter_fixture("main", &["src/main.rs", "src/lib.rs", "docs/main.md"]);
        ui.cursor = 2;
        assert_eq!(follow_change_cursor_target(&ui, &model), None);
        assert_eq!(source_index(&ui, &model, 2), None);
    }

    #[test]
    fn follow_cursor_without_filter_is_unchanged() {
        let (mut ui, model) = filter_fixture("", &["a.rs", "b.rs", "c.rs"]);
        assert!(!files_filter_live(&ui));
        ui.cursor = 1;
        assert_eq!(follow_change_cursor_target(&ui, &model), Some(Some(1)));
        assert_eq!(source_index(&ui, &model, 1), Some(1));
    }

    #[test]
    fn filtered_conflict_row_resolves_to_its_path() {
        let (mut ui, mut model) =
            filter_fixture("main", &["src/lib.rs", "src/main.rs", "docs/main.md"]);
        model.panel.changes[2].stage = crate::panel::Stage::Conflict;
        let map = crate::panel::gitui::display_map(
            &ui.git,
            crate::panel::gitui::GitView::Files,
            &model.panel,
        );
        assert_eq!(map.len(), 2);
        assert!(map.contains(&2));
        let pos = map.iter().position(|&s| s == 2).unwrap();
        ui.cursor = pos;
        let src = source_index(&ui, &model, pos).unwrap();
        assert_eq!(src, 2);
        assert_eq!(
            conflict_path_at(&model, src).as_deref(),
            Some("docs/main.md")
        );
        assert_eq!(conflict_path_at(&model, 1), None);
    }

    #[test]
    fn filtered_incoming_row_beyond_visible_is_selectable_target() {
        // Many rows; the matching one sits past any collapsed-incoming bound.
        let mut paths: Vec<String> = (0..5).map(|i| format!("f{i}.rs")).collect();
        paths.push("zzz_target.rs".into());
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let (mut ui, mut model) = filter_fixture("zzz_target", &refs);
        model.panel.changes[5].incoming = true;
        ui.cursor = 0;
        assert_eq!(follow_change_cursor_target(&ui, &model), Some(Some(5)));
    }
}
