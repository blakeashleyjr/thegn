//! The host's session model: worktree groups (one per git worktree, shown in
//! the sidebar) each owning an ordered set of tabs, plus the bridge to SQLite
//! for resurrect/persist. Tabs live *within* a worktree — the tabbar shows the
//! active group's tabs only; Alt+←/→ cycles tabs, Alt+↑/↓ moves between groups.
//!
//! Group/Tab ↔ row conversion is pure (and unit-tested); the DB calls are a
//! thin shell over `thegn_core::db`'s v6 `tab_groups`/`group_tabs`.

use anyhow::Result;
use std::sync::atomic::{AtomicU64, Ordering};
use thegn_core::db::Db;
use thegn_core::models::{GroupTabRow, TabGroupRow};
use thegn_core::store::WorkspaceStore;

use crate::center::CenterTree;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupKind {
    /// The repo's main checkout.
    Home,
    /// A branch worktree.
    Branch,
    /// A terminal connection.
    Terminal,
}

impl GroupKind {
    fn as_str(self) -> &'static str {
        match self {
            GroupKind::Home => "home",
            GroupKind::Branch => "branch",
            GroupKind::Terminal => "terminal",
        }
    }
    fn parse(s: &str) -> GroupKind {
        match s {
            "home" => GroupKind::Home,
            "terminal" => GroupKind::Terminal,
            _ => GroupKind::Branch,
        }
    }
}

/// The last foreground command observed in a pane, captured from `/proc` at
/// persist time so a resurrected (or crashed) pane can offer to relaunch the
/// program that was running — never the bare interactive shell.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PaneCmd {
    /// The foreground process's argv (e.g. `["nvim", "src/main.rs"]`).
    pub argv: Vec<String>,
    /// Its working directory, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

impl PaneCmd {
    /// A shell-ready command line for the overlay + relaunch. Each argv
    /// element is POSIX shell-quoted, and an executable word that is a shell
    /// reserved word (or assignment-shaped) is quoted so it replays as a command.
    pub fn display(&self) -> String {
        let Some((program, args)) = self.argv.split_first() else {
            return String::new();
        };
        // A bare reserved word or assignment-shaped first word would not run
        // as the executable, so quote those; other safe words stay readable.
        const RESERVED: &[&str] = &[
            "!", "{", "}", "[[", "]]", "case", "coproc", "do", "done", "elif", "else", "esac",
            "fi", "for", "function", "if", "in", "select", "then", "time", "until", "while",
        ];
        let quoted = thegn_core::util::sh_quote(program);
        let program = if quoted == *program
            && (RESERVED.contains(&program.as_str()) || program.contains('='))
        {
            format!("'{program}'")
        } else {
            quoted
        };
        let args = thegn_core::util::sh_join(args);
        if args.is_empty() {
            program
        } else {
            format!("{program} {args}")
        }
    }
}

/// A native-exec pane's live provider session, captured at persist time so a
/// restart can reattach (`Provider::attach_exec`) and replay the scrollback
/// instead of starting a fresh shell.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ProviderSession {
    /// The provider name (e.g. `"sprites"`), for routing the reattach.
    pub provider: String,
    /// The sandbox id the session runs in.
    pub id: String,
    /// The provider-assigned session id to reattach to.
    pub session: String,
}

/// How many recently focused pane ids a tab remembers. Bounded so an
/// hours-long session of splits and closes cannot grow it without limit.
const FOCUS_HISTORY_MAX: usize = 32;

/// One tab inside a worktree group: a pane tree and which leaf has focus.
#[derive(Debug, Clone)]
pub struct Tab {
    /// Short chip title ("1", "2", … by default; renamable later).
    pub title: String,
    pub center: CenterTree,
    pub focused_pane: u32,
    /// Panes this tab has focused, oldest first, deduplicated and bounded by
    /// `FOCUS_HISTORY_MAX`. Runtime-only: closing the focused pane lands on
    /// the most recent survivor instead of an arbitrary tree neighbor. Not
    /// persisted (a restart starts empty and falls back to the old rule).
    pub focus_history: Vec<u32>,
    /// Last-known working directory of each leaf pane (`pane id → cwd`),
    /// captured at persist time so resurrected panes respawn where they were
    /// rather than at the worktree root. Only host (non-sandbox) panes whose
    /// dir still exists are honored on respawn; missing entries fall back to
    /// the worktree root.
    pub pane_cwds: std::collections::BTreeMap<u32, String>,
    /// Last-known foreground command of each leaf pane (`pane id → PaneCmd`),
    /// captured at persist time so a resurrected pane can offer to relaunch the
    /// program that was running. Only set for non-shell foreground programs.
    pub pane_cmds: std::collections::BTreeMap<u32, PaneCmd>,
    /// Native-exec provider session of each leaf pane (`pane id → ProviderSession`),
    /// captured at persist time so a restart reattaches the live remote session
    /// (replaying scrollback) instead of spawning fresh. Only set for `Stream`
    /// panes whose provider has announced a session id.
    pub pane_sessions: std::collections::BTreeMap<u32, ProviderSession>,
    /// Bounded plain-text scrollback tail of each leaf pane (`pane id → text`),
    /// captured at persist time and repainted into the pane on restore so a
    /// resurrected pane shows its recent history rather than a blank screen. Only
    /// set for host PTY panes (native-exec streams replay scrollback server-side);
    /// bounded by `[session] scrollback_lines`.
    pub pane_scrollback: std::collections::BTreeMap<u32, String>,
    /// The tab's `Ctrl+Alt+z` zoom level. Per tab so a zoomed worktree comes
    /// back zoomed on the pane you left; never persisted (restart = tiled).
    pub grow: crate::center::Grow,
}

impl PartialEq for Tab {
    fn eq(&self, other: &Self) -> bool {
        // `focus_history` is runtime-only focus bookkeeping (like
        // `WorktreeGroup::epoch`): two tabs with the same layout and focus are
        // equal regardless of which panes were visited before. The exhaustive
        // destructure makes a newly added field a compile error here.
        let Tab {
            title,
            center,
            focused_pane,
            focus_history: _,
            pane_cwds,
            pane_cmds,
            pane_sessions,
            pane_scrollback,
            grow,
        } = self;
        *title == other.title
            && *center == other.center
            && *focused_pane == other.focused_pane
            && *pane_cwds == other.pane_cwds
            && *pane_cmds == other.pane_cmds
            && *pane_sessions == other.pane_sessions
            && *pane_scrollback == other.pane_scrollback
            && *grow == other.grow
    }
}

impl Tab {
    pub fn new(title: impl Into<String>) -> Tab {
        Tab {
            title: title.into(),
            center: CenterTree::Leaf(0),
            focused_pane: 0,
            focus_history: Vec::new(),
            pane_cwds: std::collections::BTreeMap::new(),
            pane_cmds: std::collections::BTreeMap::new(),
            pane_sessions: std::collections::BTreeMap::new(),
            pane_scrollback: std::collections::BTreeMap::new(),
            grow: crate::center::Grow::Tiled,
        }
    }

    /// Reconstruct a tab from its persisted row. A malformed `pane_tree` falls
    /// back to a single pane rather than failing the whole resurrect; malformed
    /// or absent `pane_cwds` simply yields no cwd hints.
    pub fn from_row(row: &GroupTabRow) -> Tab {
        let mut center = serde_json::from_str::<CenterTree>(&row.pane_tree)
            .inspect_err(|e| tracing::warn!("malformed pane_tree in tab '{}': {e}", row.group_name))
            .unwrap_or(CenterTree::Leaf(0));
        let pane_cwds = if row.pane_cwds.is_empty() {
            std::collections::BTreeMap::new()
        } else {
            serde_json::from_str(&row.pane_cwds).unwrap_or_default()
        };
        let pane_cmds = if row.pane_cmds.is_empty() {
            std::collections::BTreeMap::new()
        } else {
            serde_json::from_str(&row.pane_cmds).unwrap_or_default()
        };
        let pane_sessions = if row.pane_sessions.is_empty() {
            std::collections::BTreeMap::new()
        } else {
            serde_json::from_str(&row.pane_sessions).unwrap_or_default()
        };
        let pane_scrollback = if row.scrollback_snapshot.is_empty() {
            std::collections::BTreeMap::new()
        } else {
            serde_json::from_str(&row.scrollback_snapshot).unwrap_or_default()
        };
        let mut pane_ids = center.pane_ids();
        if pane_ids.is_empty() {
            center = CenterTree::Leaf(0);
            pane_ids = vec![0];
        }
        let focused_pane = u32::try_from(row.focused_pane)
            .ok()
            .filter(|focused| pane_ids.contains(focused))
            .or_else(|| pane_ids.first().copied())
            .unwrap_or(0);
        center.activate_stack_member(focused_pane);
        Tab {
            title: if row.title.is_empty() {
                (row.ordinal + 1).to_string()
            } else {
                row.title.clone()
            },
            center,
            focused_pane,
            focus_history: Vec::new(),
            pane_cwds,
            pane_cmds,
            pane_sessions,
            pane_scrollback,
            grow: crate::center::Grow::Tiled,
        }
    }

    /// Point focus at `pane` and record it as the tab's most recently focused
    /// pane. Every center-pane focus change (keyboard nav, mouse click, a split
    /// creating a pane, stack activation, zoom restore) goes through here. The
    /// id remaps (`remap_focus_history`) are not focus changes and keep the
    /// field in step directly.
    pub fn focus_pane(&mut self, pane: u32) {
        self.focused_pane = pane;
        self.focus_history.retain(|remembered| *remembered != pane);
        self.focus_history.push(pane);
        if self.focus_history.len() > FOCUS_HISTORY_MAX {
            let excess = self.focus_history.len() - FOCUS_HISTORY_MAX;
            self.focus_history.drain(..excess);
        }
    }

    /// Apply a layout or focus operation through the host's typed session
    /// boundary. Clients may translate their input into these operations while
    /// the pane processes remain owned by the host.
    pub(crate) fn apply_op(&mut self, op: &SessionOp) -> bool {
        match *op {
            SessionOp::SplitPane { pane, dir, new } => {
                if self.center.pane_ids().contains(&new) || !self.center.split(pane, dir, new) {
                    return false;
                }
                self.focus_pane(new);
                true
            }
            SessionOp::FocusPane { pane } => {
                if !self.center.pane_ids().contains(&pane) {
                    return false;
                }
                self.center.activate_stack_member(pane);
                self.focus_pane(pane);
                true
            }
        }
    }

    /// Split the currently focused pane. Resolve the anchor at commit time so
    /// multiple input events drained in one compositor turn observe earlier
    /// split/focus operations instead of a frame-start focus snapshot.
    pub(crate) fn split_focused(&mut self, dir: crate::center::Dir, new: u32) -> bool {
        let pane = self.focused_pane;
        self.apply_op(&SessionOp::SplitPane { pane, dir, new })
    }

    /// Remove `pane` from the tree and move focus per `after_pane_closed`. The
    /// single entry point for every close path (explicit close, pane exit).
    /// Returns whether the tree dropped the pane.
    pub fn remove_pane_and_refocus(&mut self, pane: u32) -> bool {
        let removed = self.center.remove(pane);
        self.after_pane_closed(pane);
        removed
    }

    /// Forget `closed`, which has just left the tree. When it was the focused
    /// pane, move focus to the most recently focused pane still in the tree
    /// (activating it if it is a collapsed stack member), or to the tree's
    /// first pane when the history holds no survivor. Closing a pane that was
    /// not focused leaves focus exactly where it is. Returns whether focus
    /// moved.
    pub fn after_pane_closed(&mut self, closed: u32) -> bool {
        let live = self.center.pane_ids();
        // A close the tree refused (a tab's last leaf is never removed) is not
        // a close: keep the history and the focus exactly as they are.
        if live.contains(&closed) {
            return false;
        }
        self.pane_cwds.remove(&closed);
        self.pane_cmds.remove(&closed);
        self.pane_sessions.remove(&closed);
        self.pane_scrollback.remove(&closed);
        self.repair_focus_after_pane_removal(closed, live)
    }

    /// Repair focus after moving a live pane to another tab. Its persisted
    /// launch and scrollback hints remain owned by the destination tab.
    fn after_pane_moved(&mut self, moved: u32) -> bool {
        let live = self.center.pane_ids();
        self.repair_focus_after_pane_removal(moved, live)
    }

    fn repair_focus_after_pane_removal(&mut self, closed: u32, live: Vec<u32>) -> bool {
        self.focus_history
            .retain(|pane| *pane != closed && live.contains(pane));
        // Closing a pane that was not focused leaves focus where it is.
        if self.focused_pane != closed {
            // Removing a stack member before the active one shifts the active
            // index; re-activate the focused pane's member so the displayed
            // member still matches focus.
            self.center.activate_stack_member(self.focused_pane);
            return false;
        }
        let remembered = self.focus_history.last().copied();
        let next = remembered.or_else(|| live.first().copied());
        let Some(next) = next else {
            return false;
        };
        self.focus_pane(next);
        self.center.activate_stack_member(next);
        true
    }

    /// Rewrite the runtime focus history through `f` alongside the pane tree
    /// and `focused_pane` when a tab's ids move (resurrect or cold restore).
    /// Ids `f` maps to `None` (not part of the remapped tree) are dropped so a
    /// stale old-namespace id can never collide with a fresh one.
    pub fn remap_focus_history(&mut self, f: &mut impl FnMut(u32) -> Option<u32>) {
        self.focus_history = std::mem::take(&mut self.focus_history)
            .into_iter()
            .filter_map(&mut *f)
            .collect();
    }

    /// Serialize this tab to a persistable row at the given position. Stale cwd
    /// entries for leaves no longer in the tree are pruned so the map can't grow
    /// unbounded across splits/closes.
    pub fn to_row(&self, group: &str, ordinal: i64) -> GroupTabRow {
        let ids = self.center.pane_ids();
        let live_cwds: std::collections::BTreeMap<&u32, &String> = self
            .pane_cwds
            .iter()
            .filter(|(id, _)| ids.contains(id))
            .collect();
        let live_cmds: std::collections::BTreeMap<&u32, &PaneCmd> = self
            .pane_cmds
            .iter()
            .filter(|(id, _)| ids.contains(id))
            .collect();
        let live_sessions: std::collections::BTreeMap<&u32, &ProviderSession> = self
            .pane_sessions
            .iter()
            .filter(|(id, _)| ids.contains(id))
            .collect();
        let live_scrollback: std::collections::BTreeMap<&u32, &String> = self
            .pane_scrollback
            .iter()
            .filter(|(id, _)| ids.contains(id))
            .collect();
        GroupTabRow {
            group_name: group.to_string(),
            ordinal,
            title: self.title.clone(),
            pane_tree: serde_json::to_string(&self.center).unwrap_or_else(|_| "0".into()),
            focused_pane: self.focused_pane as i64,
            pane_cwds: if live_cwds.is_empty() {
                String::new()
            } else {
                serde_json::to_string(&live_cwds).unwrap_or_default()
            },
            pane_cmds: if live_cmds.is_empty() {
                String::new()
            } else {
                serde_json::to_string(&live_cmds).unwrap_or_default()
            },
            pane_sessions: if live_sessions.is_empty() {
                String::new()
            } else {
                serde_json::to_string(&live_sessions).unwrap_or_default()
            },
            scrollback_snapshot: if live_scrollback.is_empty() {
                String::new()
            } else {
                serde_json::to_string(&live_scrollback).unwrap_or_default()
            },
        }
    }
}

/// Structural operations accepted by the session model. This intentionally
/// covers the split/focus slice; tab, group, close, and remote operations can
/// extend the enum as their clients move onto this boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionOp {
    SplitPane {
        pane: u32,
        dir: crate::center::Dir,
        new: u32,
    },
    FocusPane {
        pane: u32,
    },
}

/// One worktree in the session: what the sidebar lists and what the tabbar
/// scopes to. Owns its tabs; always has at least one.
#[derive(Debug, Clone)]
pub struct WorktreeGroup {
    /// Display name, e.g. "app/feat" — unique within the session.
    pub name: String,
    pub kind: GroupKind,
    /// Worktree dir on disk.
    pub path: String,
    /// Exact Git registration captured by a background worker after hydration.
    /// `None` means capture is pending or this is not a verified local Git
    /// worktree.
    pub git_identity: Option<thegn_core::worktree::GitWorktreeIdentity>,
    pub tabs: Vec<Tab>,
    pub active_tab: usize,
    /// Process-local identity of this live group: assigned once when the group is created or
    /// resurrected, copied by clones of the same group, never persisted; stale off-loop results
    /// compare it to tell a replacement group at the same path from the sampled one.
    pub epoch: u64,
}

impl PartialEq for WorktreeGroup {
    fn eq(&self, other: &Self) -> bool {
        // Epoch is runtime identity; layout equality intentionally ignores it.
        self.name == other.name
            && self.kind == other.kind
            && self.path == other.path
            && self.tabs == other.tabs
            && self.active_tab == other.active_tab
    }
}

static NEXT_GROUP_EPOCH: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_group_epoch() -> u64 {
    NEXT_GROUP_EPOCH.fetch_add(1, Ordering::Relaxed)
}

impl WorktreeGroup {
    pub fn new(name: impl Into<String>, kind: GroupKind, path: impl Into<String>) -> Self {
        WorktreeGroup {
            name: name.into(),
            kind,
            path: path.into(),
            git_identity: None,
            tabs: vec![Tab::new("1")],
            active_tab: 0,
            epoch: next_group_epoch(),
        }
    }

    /// A path-less terminal group with a single `main` tab — the shape the
    /// new-terminal wizard builds (kept here so the event loop stays a one-liner).
    pub fn terminal(name: impl Into<String>) -> Self {
        WorktreeGroup {
            name: name.into(),
            kind: GroupKind::Terminal,
            path: String::new(),
            git_identity: None,
            tabs: vec![Tab::new("main")],
            active_tab: 0,
            epoch: next_group_epoch(),
        }
    }

    /// The active tab, clamped to a real tab. A group always holds ≥1 tab (its
    /// constructors seed one; `close_active_tab` refuses to remove the last), so
    /// this is total. Clamping matters because a stale `active_tab` index (left
    /// out of range by a mid-loop mutation, e.g. a background merge-queue reap
    /// shifting groups) would otherwise resolve to `None` → the render's phantom
    /// `CenterTree::Leaf(0)` fallback → the idle splash painted over a live
    /// shell. Returning the last tab keeps the frame valid and self-heals once
    /// the stored index is re-clamped on the next loop turn.
    pub fn active_tab(&self) -> Option<&Tab> {
        self.tabs.get(self.active_tab).or_else(|| self.tabs.last())
    }

    pub fn active_tab_mut(&mut self) -> Option<&mut Tab> {
        if self.active_tab >= self.tabs.len() {
            self.tabs.last_mut()
        } else {
            self.tabs.get_mut(self.active_tab)
        }
    }

    /// Append a tab titled with the next free ordinal and focus it.
    pub fn add_tab(&mut self) -> usize {
        self.tabs.push(Tab::new((self.tabs.len() + 1).to_string()));
        self.active_tab = self.tabs.len() - 1;
        self.active_tab
    }

    /// Re-title ordinal-style tabs after a removal so chips read "1 2 3".
    pub(crate) fn renumber(&mut self) {
        for (i, t) in self.tabs.iter_mut().enumerate() {
            if t.title.chars().all(|c| c.is_ascii_digit()) {
                t.title = (i + 1).to_string();
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Session {
    pub id: String,
    pub worktrees: Vec<WorktreeGroup>,
    /// Index of the active worktree group.
    pub active: usize,
}

/// Everything [`Session::persist`] writes, captured as plain owned rows
/// (see [`Session::layout_snapshot`]) so the transaction can run off-loop.
#[derive(Debug, Clone)]
pub struct LayoutSnapshot {
    /// The session id the rows are keyed by (`Session::id` at capture time).
    pub session: String,
    pub groups: Vec<TabGroupRow>,
    pub tabs: Vec<GroupTabRow>,
    /// The active group's name, for `set_active_tab`.
    pub active: Option<String>,
    /// Capture timestamp for the active-tab stamp.
    pub now: i64,
}

/// Plain session rows prepared on the DB writer and installed by the loop.
#[derive(Debug, Clone)]
pub(crate) struct PreparedWorkspaceSwitch {
    pub(crate) worktrees: Vec<WorktreeGroup>,
    pub(crate) active: usize,
    pub(crate) orphaned_daemon_sessions: Vec<String>,
}

/// Adopt every registry row belonging to `session`'s workspace that `worktrees`
/// does not already carry, appending each in the order `db.worktrees()` returns
/// them. Returns the `worktree path → registry position` map the caller needs
/// for ordering.
///
/// Shared by the cold resurrect ([`Session::resurrect_with_cfg`]) and the warm
/// workspace restore (`Session::adopt_missing_registered`) so both arms see
/// the same registry: the warm arm used to replay a parked in-memory tree
/// verbatim, so worktrees registered while a workspace sat in the pool
/// (`thegn wt new` from another shell) never became live groups (THE-73).
fn adopt_registered_worktrees(
    db: &Db,
    cfg: &thegn_core::config::Config,
    session: &str,
    slug: Option<&str>,
    registry_rows: Option<&[thegn_core::models::WorktreeRow]>,
    worktrees: &mut Vec<WorktreeGroup>,
) -> std::collections::HashMap<String, i64> {
    // The registry is the order authority: capture each worktree's persistent
    // `position` so the caller can sort the final group list by it.
    let mut positions: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    let mut ambient_cache: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    if let Some(wts) = registry_rows {
        for wt in wts {
            positions.insert(wt.worktree.clone(), wt.position);
        }
        for wt in wts {
            // git is the source of truth: a LOCAL registry row whose dir
            // vanished (worktree deleted outside thegn) is stale — never
            // resurrect it. Remote rows (a set `location` OR a non-local env
            // placement, including one INHERITED from the repo's ambient
            // default) are kept: their tree isn't on the host.
            let is_remote = crate::hydrate::row_is_remote_effective(
                db,
                cfg,
                &wt.location,
                wt.env_name.as_deref(),
                &wt.repo_root,
                &mut ambient_cache,
            );
            if is_remote {
                // Remote rows are not backed by a local owner marker.
            } else if let Some(reason) = thegn_core::worktree_owner::refusal(
                std::path::Path::new(&wt.repo_root),
                std::path::Path::new(&wt.worktree),
            ) {
                tracing::info!(target: "thegn::session", worktree = %wt.worktree, %reason, "not adopting a foreign worktree registry row");
                continue;
            } else if !std::path::Path::new(&wt.worktree).is_dir() {
                continue;
            }
            let known = |ws: &[WorktreeGroup]| ws.iter().any(|g| g.name == wt.tab_name);
            // Adopt rows registered to this session, plus any row whose tab
            // carries our slug prefix — regardless of the (possibly legacy)
            // session_name, so worktrees never silently vanish from the
            // tree at start.
            //
            // The slug IS the repo's identity: `slug` is the DB-assigned,
            // globally-unique name for this workspace's root
            // (`repo::repo_slug_with` / the `repo_slugs` table), so a
            // `{slug}/…` tab prefix already proves the row belongs here.
            // The row's recorded `repo_path` is deliberately NOT consulted:
            // it is whatever string the *registering* process resolved, so a
            // worktree registered under a different `$HOME`, through a
            // symlinked checkout or with a differently-normalised root
            // carries a repo_path that won't byte-match this session's path
            // — yet git and the slug both say it is ours. That string is
            // bookkeeping; requiring it to match could only ever lose real
            // worktrees, which is exactly how they disappeared from the
            // sidebar on a workspace switch (THE-73).
            let adopt = (wt.session_name == session && !known(worktrees))
                || (slug.is_some_and(|slug| wt.tab_name.starts_with(&format!("{slug}/")))
                    && !known(worktrees));
            if adopt {
                worktrees.push(WorktreeGroup::new(
                    wt.tab_name.clone(),
                    GroupKind::Branch,
                    wt.worktree.clone(),
                ));
            }
        }
    }
    positions
}

fn registered_group_paths(
    registry_rows: &[thegn_core::models::WorktreeRow],
    session: &str,
) -> std::collections::HashSet<String> {
    registry_rows
        .iter()
        .filter(|wt| wt.session_name == session || wt.repo_root == session)
        .map(|wt| wt.worktree.clone())
        .collect()
}

impl Session {
    /// Rebuild the session from the DB (cold-start resurrect). Groups come back
    /// in persisted order; the active group is restored from `session_state`.
    // Every production caller now threads a loaded config (THE-73): startup and
    // the workspace switch both call `resurrect_with_cfg`, so only tests reach
    // the shim. Kept (rather than deleted) as the config-free entry point.
    #[allow(dead_code)]
    pub fn resurrect(db: &Db, session: &str) -> Result<Session> {
        // Back-compat shim: callers without a loaded config (tests, and the
        // synchronous `switch_to_workspace` wrapper whose own callers have no
        // config in scope) fall back to a default config — no envs ⇒ the legacy
        // location-only remote check. The real startup path AND the
        // workspace-switch hot path both call `resurrect_with_cfg` so non-local
        // placements (ssh/k8s/provider) are recognized and their worktrees
        // aren't dropped for a missing host dir (THE-73).
        Self::resurrect_with_cfg(db, session, &thegn_core::config::Config::default())
    }

    /// Placement-aware [`resurrect`](Self::resurrect): `cfg` lets the adoption
    /// filter recognize remote worktrees (their tree isn't on the host) so they
    /// survive even when their local dir is absent.
    pub fn resurrect_with_cfg(
        db: &Db,
        session: &str,
        cfg: &thegn_core::config::Config,
    ) -> Result<Session> {
        Self::resurrect_with_cfg_on(db, session, cfg, tokio::runtime::Handle::try_current().ok())
    }

    /// [`resurrect_with_cfg`](Self::resurrect_with_cfg) with an explicit
    /// runtime for the fire-and-forget kill of daemon sessions owned by pruned
    /// foreign groups. Cold workspace preparation uses the deferred variant
    /// below so its caller can wait until the apply fence before scheduling it.
    pub(crate) fn resurrect_with_cfg_on(
        db: &Db,
        session: &str,
        cfg: &thegn_core::config::Config,
        rt: Option<tokio::runtime::Handle>,
    ) -> Result<Session> {
        let (resurrected, orphaned_sids) = Self::resurrect_with_cfg_on_deferred(db, session, cfg)?;
        crate::handlers::daemon_lifecycle::kill_orphaned_daemon_sessions_on(
            rt,
            cfg.daemon.clone(),
            orphaned_sids,
        );
        Ok(resurrected)
    }

    /// Resurrect a workspace and return daemon sessions made orphaned by
    /// pruning, leaving their cleanup to the caller that decides whether the
    /// prepared workspace will actually be installed.
    fn resurrect_with_cfg_on_deferred(
        db: &Db,
        session: &str,
        cfg: &thegn_core::config::Config,
    ) -> Result<(Session, Vec<String>)> {
        let tab_rows = db.group_tabs_for_session(session)?;
        let mut worktrees: Vec<WorktreeGroup> = db
            .groups_for_session(session)?
            .iter()
            .map(|g| {
                let mut tabs: Vec<Tab> = tab_rows
                    .iter()
                    .filter(|t| t.group_name == g.name)
                    .map(Tab::from_row)
                    .collect();
                if tabs.is_empty() {
                    tabs.push(Tab::new("1"));
                }
                let active_tab = (g.active_tab.max(0) as usize).min(tabs.len() - 1);
                WorktreeGroup {
                    name: g.name.clone(),
                    kind: GroupKind::parse(&g.kind),
                    path: g.worktree.clone(),
                    git_identity: None,
                    tabs,
                    active_tab,
                    epoch: next_group_epoch(),
                }
            })
            .collect();

        // Canonical workspace slug (DB-assigned, `{slug}/…` tab prefix) — only
        // path-keyed sessions have one. For non-path session names fall back
        // to the name itself for registry matching (legacy behavior).
        let session_path = std::path::Path::new(session);
        // Resurrect runs on the startup path: never wait on another process's
        // held write lock for a first-time slug claim.
        let canonical = if session_path.is_absolute() {
            match thegn_core::repo::repo_slug_with_checked_nowait(db, session_path) {
                Ok(slug) => Some(slug),
                Err(error) => {
                    tracing::warn!(target: "thegn::session", %error, session, "workspace slug unresolved; skipping slug-keyed adoption, renames and pruning");
                    None
                }
            }
        } else {
            None
        };
        let adoption_slug = if session_path.is_absolute() {
            canonical.as_deref()
        } else {
            Some(session)
        };

        let registry_rows = match db.worktrees() {
            Ok(rows) => Some(rows),
            Err(error) => {
                tracing::debug!(%error, session, "worktree registry read failed during session resurrect");
                None
            }
        };
        let mut orphaned_sids = Vec::new();

        // Also adopt worktrees recorded for this session that aren't in
        // tab_groups yet (state from sessions that predate layout persistence).
        let positions = adopt_registered_worktrees(
            db,
            cfg,
            session,
            adoption_slug,
            registry_rows.as_deref(),
            &mut worktrees,
        );

        // Home groups persisted by older binaries carry the raw dir basename
        // (`SCHOOL/home`) instead of the canonical slug (`school/home`) — rename
        // them so the `{slug}/…` prefix invariant holds. Idempotent; the next
        // layout persist makes it stick. Skip a rename that would collide with
        // an existing group (mixed-version leftovers keep their legacy name).
        if let Some(slug) = &canonical {
            let mut names: std::collections::HashSet<String> =
                worktrees.iter().map(|g| g.name.clone()).collect();
            for g in &mut worktrees {
                if g.kind == GroupKind::Home
                    && let Some((prefix, branch)) = crate::sidebar::split_tab(&g.name)
                    && prefix != *slug
                {
                    let target = format!("{slug}/{branch}");
                    // Claim the target in `names` as we assign it: two legacy
                    // home groups whose raw prefixes differ but canonicalize to
                    // the same slug (e.g. "SCHOOL/home" and "School/home") must
                    // not both become "school/home" — group names are unique per
                    // session and duplicates collapse on persist. The second one
                    // keeps its legacy name, same as an already-existing target.
                    if names.insert(target.clone()) {
                        g.name = target;
                    }
                }
            }

            // A path-keyed session owns only groups under its canonical slug.
            // Older layouts could retain groups from a workspace that was
            // removed elsewhere; they then leak into the sidebar as live
            // fallback workspaces. Keep legacy raw-basename prefixes when
            // they normalize to this slug, and keep registered worktrees even
            // if their tab name has an older prefix.
            if let Some(registry_rows) = registry_rows.as_deref() {
                let registered_paths = registered_group_paths(registry_rows, session);
                worktrees.retain(|g| {
                    if matches!(g.kind, GroupKind::Terminal | GroupKind::Home) {
                        return true;
                    }
                    let Some((prefix, _)) = crate::sidebar::split_tab(&g.name) else {
                        return true;
                    };
                    let keep = thegn_core::util::slugify(&prefix) == *slug
                        || registered_paths.contains(&g.path);
                    if !keep {
                        tracing::warn!(group = %g.name, session, "pruned foreign workspace tab group during resurrect");
                        orphaned_sids.extend(g.tabs.iter().flat_map(|tab| {
                            tab.pane_sessions
                                .values()
                                .filter(|provider| provider.provider == "daemon")
                                .map(|provider| provider.session.clone())
                        }));
                    }
                    keep
                });
            }
        }

        // Order worktrees in three tiers. A registered new worktree sorts by
        // its persisted position (newest first by default); a branch from an
        // older session that has no registry row stays ahead of registered
        // worktrees. Tiers, stable within each:
        //   0. `home` — first in the raw vec (the sidebar floats it first at
        //      display time anyway; keeping it first keeps worktree cycling sane).
        //   1. legacy/unregistered branches — predate position tracking, so
        //      they're the oldest; a stable sort preserves their prior order.
        //   2. registered worktrees, by their persistent registry `position`
        //      (newest-first insertion by default, user-reorderable).
        worktrees.sort_by_key(|g| {
            if g.kind == GroupKind::Home {
                (0, 0)
            } else {
                match positions.get(&g.path).copied() {
                    Some(p) => (2, p),
                    None => (1, 0),
                }
            }
        });

        let active = db
            .active_tab(session)?
            .and_then(|name| {
                worktrees.iter().position(|g| g.name == name).or_else(|| {
                    // The persisted active-tab name may predate the rename.
                    let slug = canonical.as_ref()?;
                    crate::sidebar::split_tab(&name).and_then(|(_, branch)| {
                        let renamed = format!("{slug}/{branch}");
                        worktrees
                            .iter()
                            .position(|g| g.name == renamed && g.kind == GroupKind::Home)
                    })
                })
            })
            .unwrap_or(0);
        Ok((
            Session {
                id: session.to_string(),
                worktrees,
                active,
            },
            orphaned_sids,
        ))
    }

    /// Persist the full layout snapshot + active group (debounced by the caller
    /// on layout changes — not per keystroke). Clear-then-insert in one
    /// transaction so closed/renamed groups can't linger.
    pub fn persist(&self, db: &Db, session: &str, now: i64) -> Result<()> {
        Self::write_layout(db, &self.layout_snapshot(session, now))
    }

    /// Capture everything [`Session::persist`] would write as plain owned data,
    /// so the DB transaction can run on the `db_task` writer thread while the
    /// session stays loop-owned. Rows are exactly `persist`'s (one code path:
    /// `persist` == `write_layout(layout_snapshot())`).
    pub fn layout_snapshot(&self, session: &str, now: i64) -> LayoutSnapshot {
        let mut groups = Vec::with_capacity(self.worktrees.len());
        let mut tabs = Vec::new();
        for (gi, g) in self.worktrees.iter().enumerate() {
            groups.push(TabGroupRow {
                name: g.name.clone(),
                kind: g.kind.as_str().to_string(),
                worktree: g.path.clone(),
                ordinal: gi as i64,
                active_tab: g.active_tab as i64,
            });
            for (ti, tab) in g.tabs.iter().enumerate() {
                tabs.push(tab.to_row(&g.name, ti as i64));
            }
        }
        LayoutSnapshot {
            session: session.to_string(),
            groups,
            tabs,
            // The group the user sees: `active_group` clamps a stale index.
            active: self.active_group().map(|g| g.name.clone()),
            now,
        }
    }

    /// Write a captured layout snapshot: clear-then-insert in one transaction
    /// (same shape `persist` always had). Runs on whatever thread owns `db`;
    /// interactive callers enqueue captured snapshots on the `db_task` writer.
    pub fn write_layout(db: &Db, snap: &LayoutSnapshot) -> Result<()> {
        Self::write_layout_with_probe(db, snap, |path| {
            std::path::Path::new(path).try_exists().unwrap_or(false)
        })
    }

    pub(crate) fn write_layout_with_probe(
        db: &Db,
        snap: &LayoutSnapshot,
        probe: impl Fn(&str) -> bool,
    ) -> Result<()> {
        // Probe before taking SQLite's write lock. Interactive snapshots are
        // queued to db_task, so a slow filesystem cannot stall the loop.
        let filter = crate::worktree_lifecycle::RemovedWorktreeFilter::prepare(&snap.groups, probe);
        db.transaction(|db| {
            db.clear_session_layout(&snap.session)?;
            // Recheck tombstone identity after the write lock is acquired. A
            // removal published after the filesystem probe still wins.
            let (groups, tabs) = filter.apply(&snap.groups, &snap.tabs);
            for row in &groups {
                db.put_tab_group(&snap.session, row)?;
            }
            for row in &tabs {
                db.put_group_tab(&snap.session, row)?;
            }
            let active = snap
                .active
                .as_deref()
                .filter(|active| groups.iter().any(|group| group.name.as_str() == *active))
                .or_else(|| groups.first().map(|group| group.name.as_str()));
            if let Some(active) = active {
                db.set_active_tab(&snap.session, active, snap.now)?;
            } else {
                db.clear_active_tab(&snap.session)?;
            }
            Ok(())
        })
    }

    /// Persist only the active-tab pointer (session/name), skipping the full
    /// layout rewrite + pane capture that `persist()` does. A worktree/tab
    /// *switch* changes nothing structural — only which tab is focused — so
    /// re-serializing every group's tabs (and, via `capture_pane_state`, every
    /// pane's scrollback tail into the DB) on each keystroke was pure waste; it
    /// scaled the switch cost with total session size. The heavyweight
    /// `persist()` still runs on structural changes (tab open/close/split) and
    /// at shutdown, so nothing is lost — this just records "where the cursor
    /// is" cheaply. Callable off-loop (see `persist_active_focus`).
    pub fn persist_active_tab(db: &Db, session: &str, tab: &str, now: i64) -> Result<()> {
        db.set_active_tab(session, tab, now)
    }

    /// The active group, clamped to a real group. `None` only for a genuinely
    /// empty session (the true "empty center / show splash" signal). Clamping
    /// matters for the same reason as [`WorktreeGroup::active_tab`]: a stale
    /// `self.active` index left out of range by a mid-loop mutation (e.g. a
    /// background merge-queue reap shifting groups) would otherwise resolve to
    /// `None` → the render's phantom `CenterTree::Leaf(0)` fallback → the idle
    /// splash painted over a live shell. Returning the last group keeps the
    /// frame valid; the stored index re-clamps on the next `switch_to`.
    pub fn active_group(&self) -> Option<&WorktreeGroup> {
        self.worktrees
            .get(self.active)
            .or_else(|| self.worktrees.last())
    }

    /// The session's repository root: every group in a session belongs to its
    /// workspace, so an absolute id IS the repo root (see `hydrate`). A legacy
    /// non-path id ("default") yields `None` rather than something that would
    /// resolve against the process cwd. Pure — safe on the UI loop.
    pub fn repo_root(&self) -> Option<&std::path::Path> {
        let root = std::path::Path::new(&self.id);
        root.is_absolute().then_some(root)
    }

    /// The `{slug}/` prefix of this session's own groups is the DB slug they
    /// were registered under. This is the loop-safe source for a workspace's
    /// slug: no DB and no git.
    pub(crate) fn workspace_slug_hint(&self) -> Option<String> {
        if self.id.is_empty() {
            return None;
        }

        if let Some(slug) = self
            .worktrees
            .iter()
            .filter(|group| group.kind == GroupKind::Home && group.path == self.id)
            .find_map(|group| {
                crate::sidebar::split_tab(&group.name)
                    .map(|(slug, _)| slug)
                    .filter(|slug| !slug.is_empty())
            })
        {
            return Some(slug);
        }

        let mut branch_slugs = self
            .worktrees
            .iter()
            .filter(|group| group.kind == GroupKind::Branch)
            .map(|group| {
                crate::sidebar::split_tab(&group.name)
                    .map(|(slug, _)| slug)
                    .filter(|slug| !slug.is_empty())
            });
        let first = branch_slugs.next()??;
        if branch_slugs.all(|slug| slug.as_deref() == Some(first.as_str())) {
            Some(first)
        } else {
            None
        }
    }

    pub fn active_group_mut(&mut self) -> Option<&mut WorktreeGroup> {
        if self.active >= self.worktrees.len() {
            self.worktrees.last_mut()
        } else {
            self.worktrees.get_mut(self.active)
        }
    }

    /// The active tab of the active group, if any.
    pub fn active_tab(&self) -> Option<&Tab> {
        self.active_group().and_then(|g| g.active_tab())
    }

    pub fn active_tab_mut(&mut self) -> Option<&mut Tab> {
        self.active_group_mut().and_then(|g| g.active_tab_mut())
    }

    /// Every tab in the session with its (group, tab) coordinates.
    pub fn iter_tabs(&self) -> impl Iterator<Item = (usize, usize, &Tab)> {
        self.worktrees
            .iter()
            .enumerate()
            .flat_map(|(gi, g)| g.tabs.iter().enumerate().map(move |(ti, t)| (gi, ti, t)))
    }

    /// Mutable access to a tab by coordinates.
    pub fn tab_mut(&mut self, gi: usize, ti: usize) -> Option<&mut Tab> {
        self.worktrees.get_mut(gi).and_then(|g| g.tabs.get_mut(ti))
    }

    /// Append a group and focus it (its first tab); returns its index.
    #[cfg(test)]
    pub fn add_group(&mut self, group: WorktreeGroup) -> usize {
        self.worktrees.push(group);
        self.active = self.worktrees.len() - 1;
        self.active
    }

    /// Insert a newly created branch worktree directly after its workspace's
    /// home group, ahead of older branches, and focus it. If the workspace has
    /// no home group in this session, append it.
    pub fn add_new_worktree_group(&mut self, group: WorktreeGroup) -> usize {
        let insert_at = crate::sidebar::split_tab(&group.name)
            .map(|(slug, _)| thegn_core::repo::home_tab(&slug))
            .and_then(|home| {
                self.worktrees
                    .iter()
                    .position(|existing| existing.name == home)
            })
            .map_or(self.worktrees.len(), |home| home + 1);
        self.worktrees.insert(insert_at, group);
        self.active = insert_at;
        insert_at
    }

    /// A clone for handing to background hydration / CI workers, WITHOUT the
    /// three per-tab capture maps (`pane_cmds` / `pane_sessions` /
    /// `pane_scrollback` — persist/resurrect-only; no background consumer
    /// reads them, re-audit `hydrate::build_model` if that changes). After a
    /// `capture_pane_state` those maps carry up to `[session]
    /// scrollback_lines` of text PER PANE, so a full `session.clone()` per
    /// switch was copying potentially megabytes on the event loop.
    pub fn clone_for_hydrate(&self) -> Session {
        Session {
            id: self.id.clone(),
            active: self.active,
            worktrees: self
                .worktrees
                .iter()
                .map(|g| WorktreeGroup {
                    name: g.name.clone(),
                    kind: g.kind,
                    path: g.path.clone(),
                    git_identity: g.git_identity.clone(),
                    active_tab: g.active_tab,
                    epoch: g.epoch,
                    tabs: g
                        .tabs
                        .iter()
                        .map(|t| Tab {
                            title: t.title.clone(),
                            center: t.center.clone(),
                            focused_pane: t.focused_pane,
                            focus_history: t.focus_history.clone(),
                            pane_cwds: t.pane_cwds.clone(),
                            pane_cmds: Default::default(),
                            pane_sessions: Default::default(),
                            pane_scrollback: Default::default(),
                            grow: t.grow,
                        })
                        .collect(),
                })
                .collect(),
        }
    }

    /// Rewrite every pane id in the session through `f`, keeping each tab's
    /// `center` tree, `focused_pane`, and the `pane_cwds` hint map consistent.
    /// Used to move a cold-resurrected workspace onto a fresh, disjoint id
    /// range so its persisted ids can't collide with the live panes of other
    /// resident workspaces (which are no longer reaped on a switch).
    #[allow(dead_code)]
    pub fn remap_pane_ids(&mut self, mut f: impl FnMut(u32) -> u32) {
        for g in &mut self.worktrees {
            for tab in &mut g.tabs {
                let live = tab.center.pane_ids();
                tab.focus_history.retain(|id| live.contains(id));
                tab.center.remap(&mut |id| f(id));
                tab.focused_pane = f(tab.focused_pane);
                tab.remap_focus_history(&mut |id| Some(f(id)));
                tab.pane_cwds = tab
                    .pane_cwds
                    .iter()
                    .map(|(id, cwd)| (f(*id), cwd.clone()))
                    .collect();
                tab.pane_cmds = tab
                    .pane_cmds
                    .iter()
                    .map(|(id, cmd)| (f(*id), cmd.clone()))
                    .collect();
                tab.pane_sessions = tab
                    .pane_sessions
                    .iter()
                    .map(|(id, s)| (f(*id), s.clone()))
                    .collect();
                tab.pane_scrollback = tab
                    .pane_scrollback
                    .iter()
                    .map(|(id, s)| (f(*id), s.clone()))
                    .collect();
            }
        }
    }

    /// Focus the group at `idx` (clamped); no-op if empty.
    pub fn switch_to(&mut self, idx: usize) {
        if !self.worktrees.is_empty() {
            self.active = idx.min(self.worktrees.len() - 1);
        }
    }

    /// Focus the group named `name`, reporting whether the session carries one.
    /// The bool is the point: an activation that can't land must be able to say
    /// so rather than silently doing nothing (THE-73) — the sidebar renders the
    /// union of the live session and the registry, so a row can name a group
    /// this session hasn't adopted.
    pub(crate) fn land_on_group(&mut self, name: &str) -> bool {
        match self.worktrees.iter().position(|g| g.name == name) {
            Some(idx) => {
                self.switch_to(idx);
                true
            }
            None => self.restore_home_group(name),
        }
    }

    /// Recreate this workspace's home group when `name` is its home tab and the
    /// session lost it, then focus it. The sidebar always draws a home row for
    /// a workspace, but nothing recreated the group once a layout was persisted
    /// without it: the row sat there and could never be entered. Appended, not
    /// inserted first, because `self.active` and every live row target are
    /// indices; the next resurrect sorts it back to the top.
    fn restore_home_group(&mut self, name: &str) -> bool {
        let is_home_tab = crate::sidebar::split_tab(name)
            .is_some_and(|(slug, _)| name == thegn_core::repo::home_tab(&slug));
        if !is_home_tab || !std::path::Path::new(&self.id).is_absolute() {
            return false;
        }
        let idx = match self
            .worktrees
            .iter()
            .position(|g| g.kind == GroupKind::Home)
        {
            Some(idx) => idx,
            None => {
                tracing::warn!(target: "thegn::session", session = %self.id, group = name, "home group was missing from the session; recreated it");
                self.worktrees
                    .push(WorktreeGroup::new(name, GroupKind::Home, self.id.clone()));
                self.worktrees.len() - 1
            }
        };
        self.switch_to(idx);
        true
    }

    /// Adopt registry rows of this live session's workspace that its in-memory
    /// tree is missing, **appending** them; returns how many were adopted.
    ///
    /// Append-only, and deliberately so: unlike the cold resurrect this does
    /// **not** re-run the three-tier sort, because `self.active` is an *index*
    /// into `self.worktrees` — re-sorting a live session would silently move the
    /// user's focus to a different worktree and reorder tabs under their hands.
    /// Sidebar display order comes from the registry, where a newly registered
    /// worktree is inserted first within its workspace.
    ///
    /// The workspace slug is resolved from `self.id`, guarded on it being an
    /// absolute path: a non-path session id (the legacy `"default"`, or an empty
    /// id) must adopt nothing rather than mint a bogus slug and pull in rows
    /// that merely share a legacy `session_name`.
    #[cfg(test)]
    pub(crate) fn adopt_missing_registered(
        &mut self,
        db: &Db,
        cfg: &thegn_core::config::Config,
    ) -> usize {
        let worktrees = Self::prepare_registered_adoption(&self.id, &self.worktrees, db, cfg);
        self.apply_registered_adoption(worktrees)
    }

    /// Build registry adoption data off-loop, keeping the live focus index.
    pub(crate) fn prepare_registered_adoption(
        session_id: &str,
        existing: &[WorktreeGroup],
        db: &Db,
        cfg: &thegn_core::config::Config,
    ) -> Vec<WorktreeGroup> {
        let mut worktrees = existing.to_vec();
        let before = worktrees.len();
        let path = std::path::Path::new(session_id);
        if !path.is_absolute() {
            return Vec::new();
        }
        let slug = match thegn_core::repo::repo_slug_with_checked(db, path) {
            Ok(slug) => Some(slug),
            Err(error) => {
                tracing::warn!(target: "thegn::session", %error, session = %session_id, "workspace slug unresolved; skipping slug-keyed warm adoption");
                None
            }
        };
        let registry_rows = match db.worktrees() {
            Ok(rows) => Some(rows),
            Err(error) => {
                tracing::debug!(%error, session = %session_id, "worktree registry read failed during warm adoption");
                None
            }
        };
        adopt_registered_worktrees(
            db,
            cfg,
            session_id,
            slug.as_deref(),
            registry_rows.as_deref(),
            &mut worktrees,
        );
        // Only adopted groups leave this function; the caller prepares their
        // identity capture from these DB rows and runs Git after releasing the
        // writer.
        worktrees.split_off(before)
    }

    /// Install prepared registry rows without changing the active index.
    pub(crate) fn apply_registered_adoption(&mut self, worktrees: Vec<WorktreeGroup>) -> usize {
        let mut adopted = 0;
        for group in worktrees {
            if !self
                .worktrees
                .iter()
                .any(|existing| existing.name == group.name)
            {
                self.worktrees.push(group);
                adopted += 1;
            }
        }
        adopted
    }

    /// Focus a (group, tab) pair, clamped.
    pub fn switch_to_tab(&mut self, gi: usize, ti: usize) {
        self.switch_to(gi);
        if let Some(g) = self.active_group_mut()
            && !g.tabs.is_empty()
        {
            g.active_tab = ti.min(g.tabs.len() - 1);
        }
    }

    #[cfg(test)]
    pub fn switch_to_workspace(&mut self, repo_path: &str, db: &thegn_core::db::Db) -> Result<()> {
        let now = crate::run::now_secs();
        self.persist(db, &self.id, now)?;
        // Test-only synchronous wrapper with the default-config fallback. The UI
        // loop's prepare job threads the loaded config through
        // `prepare_workspace_switch` (THE-73).
        self.switch_to_workspace_deferred(repo_path, db, &thegn_core::config::Config::default())?;
        self.persist(db, &self.id, now)?;
        // Record the workspace we just entered as the global "last active" so
        // the next cold start reopens it (not whatever sorts first by recency).
        let _ = db.set_active_workspace(repo_path); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
        Ok(())
    }

    /// Synchronous deferred variant for callers outside the event loop and for
    /// tests. It swaps the in-memory session without full-layout writes; the
    /// loop uses `prepare_workspace_switch` on the FIFO DB writer and applies
    /// its result after the outgoing layout persist.
    /// The plain [`Self::switch_to_workspace`] above (tests only) keeps
    /// synchronous persists.
    /// `cfg` is the loaded config, threaded through to
    /// [`Self::resurrect_with_cfg`] so a worktree with a non-local placement
    /// (ssh/k8s/provider, including one inherited from the repo's ambient env)
    /// is recognized as remote and survives the switch even though its tree
    /// isn't on this host. The default-config shim could not see those envs and
    /// dropped them on exactly this path (THE-73).
    #[cfg(test)]
    pub fn switch_to_workspace_deferred(
        &mut self,
        repo_path: &str,
        db: &thegn_core::db::Db,
        cfg: &thegn_core::config::Config,
    ) -> Result<()> {
        // Preserve A→B→A layout-read ordering for off-loop synchronous callers.
        if !crate::db_task::flush(std::time::Duration::from_millis(300)) {
            tracing::debug!(target: "thegn::workspace_switch", "workspace switch layout barrier timed out");
        }
        let is_git_repo =
            thegn_core::repo::main_worktree(std::path::Path::new(repo_path)).is_some();
        let prepared = Self::prepare_workspace_switch(repo_path, db, cfg, is_git_repo)?;
        self.apply_workspace_switch(repo_path, prepared, cfg);
        Ok(())
    }

    /// Read and seed a cold workspace on the DB writer. FIFO ordering after the
    /// outgoing layout persist replaces the old loop-side flush barrier.
    pub(crate) fn prepare_workspace_switch(
        repo_path: &str,
        db: &thegn_core::db::Db,
        cfg: &thegn_core::config::Config,
        is_git_repo: bool,
    ) -> Result<PreparedWorkspaceSwitch> {
        // Switching to a workspace is explicit intent to keep it, so remove a
        // prior removal tombstone and let the workspace reappear in the tree.
        if let Err(error) = db.clear_workspace_tombstone(repo_path) {
            tracing::debug!(target: "thegn::workspace_switch", %error, "failed to clear workspace tombstone");
        }
        let (new_session, orphaned_daemon_sessions) =
            Session::resurrect_with_cfg_on_deferred(db, repo_path, cfg)?;
        let mut worktrees = new_session.worktrees;
        let active = new_session.active;
        if worktrees.is_empty() {
            let base = std::path::Path::new(repo_path)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "workspace".into());
            // The `{slug}/…` prefix is the canonical workspace key everywhere
            // (sidebar grouping, ui_state, worktree registry); naming the home
            // group by the raw basename here would desync it from the DB slug
            // and duplicate the workspace in the sidebar tree.
            let slug =
                thegn_core::repo::repo_slug_with_checked(db, std::path::Path::new(repo_path))?;
            worktrees.push(WorktreeGroup::new(
                thegn_core::repo::home_tab(&slug),
                GroupKind::Home,
                repo_path,
            ));
            // A path that resolves to a git main-worktree is a "repo"
            // workspace; anything else is a plain "dir" workspace.
            let kind = if is_git_repo { "repo" } else { "dir" };
            if let Err(error) = db.put_workspace(repo_path, &base, kind) {
                tracing::debug!(target: "thegn::workspace_switch", %error, "failed to seed workspace row");
            }
            if let Err(error) = db.touch_repo(repo_path, &base) {
                tracing::debug!(target: "thegn::workspace_switch", %error, "failed to seed workspace repo row");
            }
        }
        Ok(PreparedWorkspaceSwitch {
            worktrees,
            active,
            orphaned_daemon_sessions,
        })
    }

    /// Install prepared rows without performing DB work, then clean up any
    /// daemon sessions owned by groups pruned from the accepted cold layout.
    pub(crate) fn apply_workspace_switch(
        &mut self,
        repo_path: &str,
        prepared: PreparedWorkspaceSwitch,
        cfg: &thegn_core::config::Config,
    ) {
        let orphaned_daemon_sessions = prepared.orphaned_daemon_sessions.clone();
        self.id = repo_path.to_string();
        self.worktrees = prepared.worktrees;
        self.active = prepared.active;
        crate::handlers::daemon_lifecycle::kill_orphaned_daemon_sessions_on(
            crate::handlers::daemon_lifecycle::current_runtime(),
            cfg.daemon.clone(),
            orphaned_daemon_sessions,
        );
    }

    /// Cycle to the next tab within the active group (wraps).
    pub fn next_tab(&mut self) {
        if let Some(g) = self.active_group_mut()
            && !g.tabs.is_empty()
        {
            g.active_tab = (g.active_tab + 1) % g.tabs.len();
        }
    }

    /// Cycle to the previous tab within the active group (wraps).
    pub fn prev_tab(&mut self) {
        if let Some(g) = self.active_group_mut()
            && !g.tabs.is_empty()
        {
            g.active_tab = (g.active_tab + g.tabs.len() - 1) % g.tabs.len();
        }
    }

    /// Move to the next worktree group (wraps); it restores its own active tab.
    /// Simple session-order wrap; the live `Action::NextWorktree` uses the richer
    /// workspace-confined display-order walk in `run.rs`. Retained as the tested
    /// baseline model.
    #[allow(dead_code)]
    pub fn next_worktree(&mut self) {
        if !self.worktrees.is_empty() {
            self.active = (self.active + 1) % self.worktrees.len();
        }
    }

    /// Move to the previous worktree group (wraps).
    #[allow(dead_code)]
    pub fn prev_worktree(&mut self) {
        if !self.worktrees.is_empty() {
            self.active = (self.active + self.worktrees.len() - 1) % self.worktrees.len();
        }
    }

    /// Swap the active tab one slot left (`right == false`) or right in its
    /// group, keeping it active. No wrap: a move past either end is a no-op.
    /// Ordinal-style titles are renumbered so chips keep reading "1 2 3" by
    /// position. Returns whether the order changed.
    pub fn move_active_tab(&mut self, right: bool) -> bool {
        let Some(g) = self.active_group_mut() else {
            return false;
        };
        let from = g.active_tab.min(g.tabs.len().saturating_sub(1));
        let to = if right {
            from + 1
        } else {
            match from.checked_sub(1) {
                Some(t) => t,
                None => return false,
            }
        };
        if g.tabs.is_empty() || to >= g.tabs.len() {
            return false;
        }
        g.tabs.swap(from, to);
        g.active_tab = to;
        g.renumber();
        true
    }

    /// Move the active group's tab at `from` to slot `to` (drag-to-reorder on
    /// the tab strip) and make it active. Out-of-range indexes and `from == to`
    /// are no-ops. Returns whether the order changed.
    pub fn move_tab_to(&mut self, from: usize, to: usize) -> bool {
        let Some(g) = self.active_group_mut() else {
            return false;
        };
        if from == to || from >= g.tabs.len() || to >= g.tabs.len() {
            return false;
        }
        let tab = g.tabs.remove(from);
        g.tabs.insert(to, tab);
        g.active_tab = to;
        g.renumber();
        true
    }

    /// Detach `pane` from `src` and hand its per-pane hints (cwd, command,
    /// provider session, scrollback) to `dst`. The pane id (and so its live
    /// PTY / session) is unchanged.
    fn transfer_pane_state(src: &mut Tab, dst: &mut Tab, pane: u32) {
        if let Some(v) = src.pane_cwds.remove(&pane) {
            dst.pane_cwds.insert(pane, v);
        }
        if let Some(v) = src.pane_cmds.remove(&pane) {
            dst.pane_cmds.insert(pane, v);
        }
        if let Some(v) = src.pane_sessions.remove(&pane) {
            dst.pane_sessions.insert(pane, v);
        }
        if let Some(v) = src.pane_scrollback.remove(&pane) {
            dst.pane_scrollback.insert(pane, v);
        }
        src.focus_history.retain(|p| *p != pane);
    }

    /// Move the active tab's `pane` into a brand-new tab placed right after the
    /// active one, and focus that tab. The pane keeps its id, so its PTY stays
    /// alive. A no-op (`false`) when the tab holds only that pane or the pane
    /// is not in the tab.
    pub fn break_pane_to_tab(&mut self, pane: u32) -> bool {
        let Some(g) = self.active_group_mut() else {
            return false;
        };
        let ai = g.active_tab.min(g.tabs.len().saturating_sub(1));
        let Some(src) = g.tabs.get_mut(ai) else {
            return false;
        };
        if !src.center.pane_ids().contains(&pane) || !src.center.remove(pane) {
            return false;
        }
        src.after_pane_moved(pane);
        src.grow = crate::center::Grow::Tiled;
        let mut tab = Tab::new((ai + 2).to_string());
        tab.center = CenterTree::Leaf(pane);
        Self::transfer_pane_state(src, &mut tab, pane);
        tab.focus_pane(pane);
        g.tabs.insert(ai + 1, tab);
        g.active_tab = ai + 1;
        g.renumber();
        true
    }

    /// Move the active tab's `pane` into the neighbouring tab (previous or
    /// next, no wrap) beside that tab's focused pane, and switch to it. The
    /// pane keeps its id so its PTY stays alive. A no-op (`false`) at the end
    /// of the strip, when the source holds only that pane, or when the pane is
    /// not in the active tab.
    pub fn move_pane_to_adjacent_tab(&mut self, pane: u32, next: bool) -> bool {
        let Some(g) = self.active_group_mut() else {
            return false;
        };
        let ai = g.active_tab.min(g.tabs.len().saturating_sub(1));
        let di = if next {
            ai + 1
        } else {
            match ai.checked_sub(1) {
                Some(d) => d,
                None => return false,
            }
        };
        if g.tabs.is_empty() || di >= g.tabs.len() {
            return false;
        }
        if !g.tabs[ai].center.pane_ids().contains(&pane) || !g.tabs[ai].center.remove(pane) {
            return false;
        }
        // `ai != di`, so split the slice to borrow both tabs mutably.
        let (lo, hi) = g.tabs.split_at_mut(ai.max(di));
        let (src, dst) = if ai < di {
            (&mut lo[ai], &mut hi[0])
        } else {
            (&mut hi[0], &mut lo[di])
        };
        src.after_pane_moved(pane);
        src.grow = crate::center::Grow::Tiled;
        dst.grow = crate::center::Grow::Tiled;
        let anchor = dst.focused_pane;
        dst.center.adopt_beside(anchor, pane);
        Self::transfer_pane_state(src, dst, pane);
        dst.focus_pane(pane);
        g.active_tab = di;
        true
    }

    /// Close the active tab. The final tab in a worktree is intentionally not
    /// removed here: callers must use `close_active_group` / CloseWorktree for
    /// that explicit destructive transition so CloseTab cannot accidentally
    /// erase a worktree group.
    pub fn close_active_tab(&mut self) -> CloseResult {
        let Some(g) = self.active_group_mut() else {
            return CloseResult::Nothing;
        };
        if g.tabs.len() > 1 {
            // Close the tab `active_tab()` resolves to (and renders): a stale
            // out-of-range index clamps to the last tab instead of panicking.
            let ai = g.active_tab.min(g.tabs.len() - 1);
            let removed = g.tabs.remove(ai);
            g.active_tab = ai;
            if g.active_tab >= g.tabs.len() {
                g.active_tab = g.tabs.len() - 1;
            }
            g.renumber();
            return CloseResult::Tab(removed);
        }
        CloseResult::Nothing
    }

    /// Remove the active group entirely; focus the nearest remaining one.
    pub fn close_active_group(&mut self) -> Option<WorktreeGroup> {
        if self.worktrees.is_empty() {
            return None;
        }
        // Remove the group `active_group()` resolves to (and renders): a stale
        // out-of-range index clamps to the last group instead of panicking.
        self.active = self.active.min(self.worktrees.len() - 1);
        let removed = self.worktrees.remove(self.active);
        // If we deleted the last group, clamp down
        if self.active >= self.worktrees.len() {
            self.active = self.worktrees.len().saturating_sub(1);
        }
        // No explicit -1 needed: `remove(self.active)` naturally drops the *next*
        // item into the `self.active` slot, so we automatically land on the
        // group immediately below the one we just deleted.
        Some(removed)
    }
}

/// What `close_active_tab` removed.
#[derive(Debug, PartialEq)]
pub enum CloseResult {
    /// A tab closed; the group lives on.
    Tab(Tab),
    /// There was no non-final tab to close.
    Nothing,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::center::{Branch, Dir};

    fn temp_db() -> Db {
        // Unique-ish path without external rand/time: pid + a process-local counter.
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "tg-host-test-{}-{}/db.sqlite",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(p.parent().unwrap()); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
        Db::open_at(&p).unwrap()
    }

    #[test]
    fn split_session_op_updates_layout_and_focus_atomically() {
        let mut tab = Tab::new("1");
        tab.center = CenterTree::Leaf(1);
        let op = SessionOp::SplitPane {
            pane: 1,
            dir: Dir::Row,
            new: 2,
        };

        assert!(tab.apply_op(&op));
        assert_eq!(tab.center.pane_ids(), vec![1, 2]);
        assert_eq!(tab.focused_pane, 2);
        assert!(!tab.apply_op(&op), "reusing a pane id must be rejected");
    }

    #[test]
    fn rapid_split_focus_split_uses_focus_at_each_operation() {
        let mut tab = Tab::new("1");
        tab.center = CenterTree::Leaf(1);
        tab.focused_pane = 1;

        assert!(tab.split_focused(Dir::Row, 2));
        assert!(tab.apply_op(&SessionOp::FocusPane { pane: 1 }));
        assert!(tab.split_focused(Dir::Col, 3));

        // Pane 1 was focused for the second split, so pane 3 nests beside it
        // inside the first child; pane 2 stays the root's second child.
        assert_eq!(tab.center.pane_ids(), vec![1, 3, 2]);
        assert_eq!(tab.focused_pane, 3);
        let CenterTree::Split {
            dir: Dir::Row,
            children,
        } = &tab.center
        else {
            panic!("the first split remains the root");
        };
        assert!(matches!(
            &children[0].child,
            CenterTree::Split { dir: Dir::Col, .. }
        ));
    }

    #[test]
    fn focus_session_op_activates_stack_member() {
        let mut tab = Tab::new("1");
        tab.center = CenterTree::Stack {
            panes: vec![1, 2],
            active: 0,
        };

        assert!(tab.apply_op(&SessionOp::FocusPane { pane: 2 }));
        assert_eq!(tab.focused_pane, 2);
        assert!(matches!(tab.center, CenterTree::Stack { active: 1, .. }));
        assert!(!tab.apply_op(&SessionOp::FocusPane { pane: 99 }));
    }

    #[test]
    fn landing_on_a_lost_home_group_recreates_it() {
        let mut s = Session {
            id: "/r/app".into(),
            worktrees: vec![WorktreeGroup::new("app/feat", GroupKind::Branch, "/w/feat")],
            active: 0,
        };
        // A branch row the session never adopted still reports the miss.
        assert!(!s.land_on_group("app/other"));
        assert_eq!(s.worktrees.len(), 1);
        // The home row lands: the group comes back, appended, and is focused.
        assert!(s.land_on_group("app/home"));
        assert_eq!(s.worktrees.len(), 2);
        assert_eq!(s.active, 1);
        assert_eq!(s.worktrees[1].kind, GroupKind::Home);
        assert_eq!(s.worktrees[1].path, "/r/app");
        // Landing again reuses it.
        s.switch_to(0);
        assert!(s.land_on_group("app/home"));
        assert_eq!((s.worktrees.len(), s.active), (2, 1));
    }

    #[test]
    fn layout_snapshot_write_equals_inline_persist() {
        // `persist` is now `write_layout(layout_snapshot())` — the deferred
        // (db_task) path and the sync path MUST stay one code path. Pin it:
        // a snapshot written on a "different thread" (here: just later, via
        // the associated fn) resurrects identically to the inline persist.
        let db = temp_db();
        let mut home = WorktreeGroup::new("app/home", GroupKind::Home, "/r");
        home.tabs.push(Tab::new("2"));
        home.active_tab = 1;
        let mut feat = WorktreeGroup::new("app/feat", GroupKind::Branch, "/wt/feat");
        feat.tabs[0]
            .pane_scrollback
            .insert(0, "tail line\n".to_string());
        let session = Session {
            id: "s".to_string(),
            worktrees: vec![home, feat],
            active: 1,
        };

        session.persist(&db, "inline", 42).unwrap();
        let snap = session.layout_snapshot("deferred", 42);
        Session::write_layout(&db, &snap).unwrap();

        let a = Session::resurrect(&db, "inline").unwrap();
        let b = Session::resurrect(&db, "deferred").unwrap();
        assert_eq!(a.worktrees, b.worktrees);
        assert_eq!(a.active, b.active);
        assert_eq!(
            b.worktrees[1].tabs[0].pane_scrollback.get(&0).unwrap(),
            "tail line\n",
            "scrollback blob rides the snapshot"
        );
    }

    #[test]
    fn tab_row_roundtrip_preserves_tree() {
        let tab = Tab {
            title: "2".into(),
            center: CenterTree::Split {
                dir: Dir::Row,
                children: vec![
                    Branch {
                        weight: 1.0,
                        child: CenterTree::Leaf(0),
                    },
                    Branch {
                        weight: 1.0,
                        child: CenterTree::Leaf(1),
                    },
                ],
            },
            focused_pane: 1,
            focus_history: Vec::new(),
            pane_cwds: std::collections::BTreeMap::new(),
            pane_cmds: std::collections::BTreeMap::new(),
            pane_sessions: std::collections::BTreeMap::new(),
            pane_scrollback: std::collections::BTreeMap::new(),
            grow: crate::center::Grow::Tiled,
        };
        let back = Tab::from_row(&tab.to_row("app/feat", 1));
        assert_eq!(tab, back);
    }

    #[test]
    fn tab_row_roundtrip_preserves_pane_sessions() {
        let mut tab = Tab::new("1");
        tab.center = CenterTree::Leaf(5);
        tab.focused_pane = 5;
        tab.pane_sessions.insert(
            5,
            ProviderSession {
                provider: "sprites".into(),
                id: "dev".into(),
                session: "sess-42".into(),
            },
        );
        // A stale entry for a leaf no longer in the tree is pruned on serialize.
        tab.pane_sessions.insert(
            99,
            ProviderSession {
                provider: "sprites".into(),
                id: "dev".into(),
                session: "gone".into(),
            },
        );
        let back = Tab::from_row(&tab.to_row("app/feat", 0));
        assert_eq!(
            back.pane_sessions.get(&5).map(|s| s.session.as_str()),
            Some("sess-42")
        );
        assert!(!back.pane_sessions.contains_key(&99), "stale leaf pruned");
    }

    #[test]
    fn tab_row_roundtrip_preserves_pane_cwds() {
        let mut tab = Tab::new("1");
        tab.center = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(3),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(7),
                },
            ],
        };
        tab.focused_pane = 7;
        tab.pane_cwds.insert(3, "/home/u/repo".into());
        tab.pane_cwds.insert(7, "/home/u/repo/src".into());
        // A stale entry for a leaf no longer in the tree is pruned on serialize.
        tab.pane_cwds.insert(99, "/gone".into());

        let back = Tab::from_row(&tab.to_row("app/feat", 0));
        assert_eq!(
            back.pane_cwds.get(&3).map(String::as_str),
            Some("/home/u/repo")
        );
        assert_eq!(
            back.pane_cwds.get(&7).map(String::as_str),
            Some("/home/u/repo/src")
        );
        assert!(!back.pane_cwds.contains_key(&99), "stale leaf cwd pruned");
    }

    /// Regression (THE-3494): `display` joined argv with spaces, so an empty
    /// argument vanished and one containing spaces split in two when the
    /// relaunch line was replayed through the shell.
    #[test]
    fn pane_cmd_display_shell_quotes_each_argument() {
        let cmd = PaneCmd {
            argv: vec![
                "rg".into(),
                String::new(),
                "two words".into(),
                "it's".into(),
                "src/main.rs".into(),
            ],
            cwd: None,
        };
        assert_eq!(cmd.display(), r"rg '' 'two words' 'it'\''s' src/main.rs");
        let plain = PaneCmd {
            argv: vec!["nvim".into(), "src/main.rs".into()],
            cwd: None,
        };
        assert_eq!(plain.display(), "nvim src/main.rs");
    }

    /// Regression (THE-3494): `time` is a shell keyword when left bare at the
    /// start of a command, so quote argv[0] even when it is otherwise safe.
    #[test]
    fn pane_cmd_display_quotes_a_reserved_executable_word() {
        let cmd = PaneCmd {
            argv: vec!["time".into(), "-p".into(), "true".into()],
            cwd: None,
        };
        assert_eq!(cmd.display(), "'time' -p true");
    }

    #[test]
    fn tab_row_roundtrip_preserves_pane_cmds() {
        let mut tab = Tab::new("1");
        tab.center = CenterTree::Leaf(3);
        tab.focused_pane = 3;
        tab.pane_cmds.insert(
            3,
            PaneCmd {
                argv: vec!["nvim".into(), "src/main.rs".into()],
                cwd: Some("/home/u/repo/src".into()),
            },
        );
        // A stale entry for a leaf no longer in the tree is pruned on serialize.
        tab.pane_cmds.insert(
            99,
            PaneCmd {
                argv: vec!["gone".into()],
                cwd: None,
            },
        );

        let back = Tab::from_row(&tab.to_row("app/feat", 0));
        assert_eq!(
            back.pane_cmds.get(&3).map(PaneCmd::display),
            Some("nvim src/main.rs".to_string())
        );
        assert_eq!(
            back.pane_cmds.get(&3).and_then(|c| c.cwd.as_deref()),
            Some("/home/u/repo/src")
        );
        assert!(!back.pane_cmds.contains_key(&99), "stale leaf cmd pruned");
    }

    #[test]
    fn tab_row_roundtrip_preserves_pane_scrollback() {
        let mut tab = Tab::new("1");
        tab.center = CenterTree::Leaf(3);
        tab.focused_pane = 3;
        tab.pane_scrollback
            .insert(3, "$ echo hi\nhi\n$ ls\na  b".into());
        // A stale entry for a leaf no longer in the tree is pruned on serialize.
        tab.pane_scrollback.insert(99, "gone".into());

        let back = Tab::from_row(&tab.to_row("app/feat", 0));
        assert_eq!(
            back.pane_scrollback.get(&3).map(String::as_str),
            Some("$ echo hi\nhi\n$ ls\na  b")
        );
        assert!(
            !back.pane_scrollback.contains_key(&99),
            "stale leaf scrollback pruned"
        );
    }

    #[test]
    fn malformed_pane_tree_degrades_to_single_pane() {
        let mut row = GroupTabRow {
            group_name: "x/home".into(),
            ordinal: 0,
            title: String::new(),
            pane_tree: "this is not json".into(),
            focused_pane: 7,
            pane_cwds: String::new(),
            pane_cmds: String::new(),
            pane_sessions: String::new(),
            scrollback_snapshot: String::new(),
        };
        let tab = Tab::from_row(&row);
        assert_eq!(tab.center, CenterTree::Leaf(0));
        assert_eq!(
            tab.focused_pane, 0,
            "focus must name a pane in the fallback tree"
        );
        assert_eq!(tab.title, "1", "empty title falls back to ordinal+1");

        row.pane_tree = r#"{"Leaf":5}"#.into();
        row.focused_pane = 7;
        let tab = Tab::from_row(&row);
        assert_eq!(tab.center.pane_ids(), vec![5]);
        assert_eq!(
            tab.focused_pane, 5,
            "stale focus falls back to the first live pane"
        );
    }

    #[test]
    fn tab_row_focus_above_u32_max_falls_back_to_first_pane() {
        let row = GroupTabRow {
            group_name: "x/home".into(),
            ordinal: 0,
            title: "1".into(),
            pane_tree: r#"{
                "Split": {
                    "dir": "Row",
                    "children": [
                        {"weight": 1.0, "child": {"Leaf": 5}},
                        {"weight": 1.0, "child": {"Leaf": 0}}
                    ]
                }
            }"#
            .into(),
            focused_pane: i64::from(u32::MAX) + 1,
            pane_cwds: String::new(),
            pane_cmds: String::new(),
            pane_sessions: String::new(),
            scrollback_snapshot: String::new(),
        };

        let tab = Tab::from_row(&row);

        assert_eq!(tab.focused_pane, 5);
    }

    #[test]
    fn tab_row_negative_focus_falls_back_to_first_pane() {
        let row = GroupTabRow {
            group_name: "x/home".into(),
            ordinal: 0,
            title: "1".into(),
            pane_tree: r#"{
                "Split": {
                    "dir": "Row",
                    "children": [
                        {"weight": 1.0, "child": {"Leaf": 5}},
                        {"weight": 1.0, "child": {"Leaf": 0}}
                    ]
                }
            }"#
            .into(),
            focused_pane: -1,
            pane_cwds: String::new(),
            pane_cmds: String::new(),
            pane_sessions: String::new(),
            scrollback_snapshot: String::new(),
        };

        let tab = Tab::from_row(&row);

        assert_eq!(tab.focused_pane, 5);
    }

    #[test]
    fn tab_row_empty_tree_degrades_to_single_pane() {
        let row = GroupTabRow {
            group_name: "x/home".into(),
            ordinal: 0,
            title: "1".into(),
            pane_tree: r#"{"Split":{"dir":"Row","children":[]}}"#.into(),
            focused_pane: 7,
            pane_cwds: String::new(),
            pane_cmds: String::new(),
            pane_sessions: String::new(),
            scrollback_snapshot: String::new(),
        };

        let tab = Tab::from_row(&row);

        assert_eq!(tab.center, CenterTree::Leaf(0));
        assert_eq!(tab.focused_pane, 0);
    }

    #[test]
    fn tab_row_fallback_focus_expands_stack_member() {
        let row = GroupTabRow {
            group_name: "x/home".into(),
            ordinal: 0,
            title: "1".into(),
            pane_tree: r#"{"Stack":{"panes":[5,9],"active":1}}"#.into(),
            focused_pane: 7,
            pane_cwds: String::new(),
            pane_cmds: String::new(),
            pane_sessions: String::new(),
            scrollback_snapshot: String::new(),
        };

        let tab = Tab::from_row(&row);

        assert_eq!(tab.focused_pane, 5);
        assert!(matches!(tab.center, CenterTree::Stack { active: 0, .. }));
    }

    fn group(name: &str) -> WorktreeGroup {
        WorktreeGroup::new(name, GroupKind::Branch, format!("/wt/{name}"))
    }

    /// A tab whose center is a row split of `ids`, focused on `focused` but
    /// with an empty runtime focus history.
    fn tab_with_panes(ids: &[u32], focused: u32) -> Tab {
        let mut tab = Tab::new("1");
        tab.center = CenterTree::Split {
            dir: Dir::Row,
            children: ids
                .iter()
                .map(|id| Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(*id),
                })
                .collect(),
        };
        tab.focused_pane = focused;
        tab
    }

    #[test]
    fn group_and_tab_cycling() {
        let mut s = Session::default();
        s.add_group(group("a"));
        s.add_group(group("b"));
        assert_eq!(s.active_group().unwrap().name, "b"); // add focuses

        // Tabs cycle within the group only.
        s.active_group_mut().unwrap().add_tab();
        s.active_group_mut().unwrap().add_tab();
        assert_eq!(s.active_group().unwrap().tabs.len(), 3);
        assert_eq!(s.active_group().unwrap().active_tab, 2);
        s.next_tab(); // wraps 2 -> 0
        assert_eq!(s.active_group().unwrap().active_tab, 0);
        s.prev_tab(); // wraps 0 -> 2
        assert_eq!(s.active_group().unwrap().active_tab, 2);
        assert_eq!(s.active, 1, "tab cycling never leaves the group");

        // Worktree cycling restores each group's own active tab.
        s.next_worktree(); // b -> a (wraps)
        assert_eq!(s.active_group().unwrap().name, "a");
        assert_eq!(s.active_group().unwrap().active_tab, 0);
        s.prev_worktree();
        assert_eq!(s.active_group().unwrap().name, "b");
        assert_eq!(s.active_group().unwrap().active_tab, 2);
    }

    #[test]
    fn close_tab_never_removes_last_tab_or_group() {
        let mut s = Session::default();
        s.add_group(group("a"));
        s.add_group(group("b"));
        s.active_group_mut().unwrap().add_tab();

        // Closing a non-last tab keeps the group and renumbers chips.
        assert!(matches!(s.close_active_tab(), CloseResult::Tab(_)));
        let g = s.active_group().unwrap();
        assert_eq!(g.tabs.len(), 1);
        assert_eq!(g.tabs[0].title, "1");

        // Closing the final tab is a no-op: CloseWorktree is the only action
        // that removes a worktree group from the session.
        assert_eq!(s.close_active_tab(), CloseResult::Nothing);
        assert_eq!(s.worktrees.len(), 2);
        assert_eq!(s.active_group().unwrap().name, "b");
        assert_eq!(s.active_group().unwrap().tabs.len(), 1);

        s.switch_to(0);
        assert_eq!(s.close_active_tab(), CloseResult::Nothing);
        assert_eq!(s.worktrees.len(), 2);
        assert_eq!(s.active_group().unwrap().name, "a");
        assert_eq!(s.active_group().unwrap().tabs.len(), 1);
    }

    #[test]
    fn close_active_tab_with_stale_index_closes_the_rendered_tab() {
        // `active_tab()` documents that a stale out-of-range index resolves to
        // the last tab. Closing must act on that same tab, not panic in
        // `Vec::remove`.
        let mut s = Session::default();
        let mut g = group("a");
        g.add_tab();
        g.add_tab();
        g.tabs[2].title = "last".into();
        g.active_tab = 7;
        s.add_group(g);

        let CloseResult::Tab(removed) = s.close_active_tab() else {
            panic!("a non-final tab closes");
        };
        assert_eq!(removed.title, "last", "the rendered (last) tab closed");
        let g = s.active_group().unwrap();
        assert_eq!(g.tabs.len(), 2);
        assert_eq!(g.active_tab, 1, "index re-clamped into range");
    }

    #[test]
    fn close_active_group_with_stale_index_closes_the_rendered_group() {
        // `active_group()` resolves a stale index to the last group; closing
        // must remove that same group, not panic in `Vec::remove`.
        let mut s = Session::default();
        s.add_group(group("g1"));
        s.add_group(group("g2"));
        s.active = 5;

        let removed = s.close_active_group().expect("a group closes");
        assert_eq!(removed.name, "g2", "the rendered (last) group closed");
        assert_eq!(s.worktrees.len(), 1);
        assert_eq!(s.active, 0);
    }

    #[test]
    fn layout_snapshot_records_the_rendered_group_for_a_stale_index() {
        let mut s = Session::default();
        s.add_group(group("g1"));
        s.add_group(group("g2"));
        s.active = 9;
        let snap = s.layout_snapshot("s", 1);
        assert_eq!(
            snap.active.as_deref(),
            Some("g2"),
            "the active pointer names the group active_group() renders"
        );
    }

    #[test]
    fn close_active_group_clamps_focus_when_removing_last_group() {
        let mut s = Session::default();
        s.add_group(group("g1"));
        s.add_group(group("g2"));
        s.add_group(group("g3"));

        // Focus middle group
        s.active = 1;
        assert_eq!(s.active_group().unwrap().name, "g2");

        // Remove middle group -> the old index 1 now points to "g3"
        s.close_active_group();
        assert_eq!(s.worktrees.len(), 2);
        assert_eq!(s.active_group().unwrap().name, "g3");
        assert_eq!(s.active, 1);

        // Remove the last group (now at index 1) -> should clamp focus to index 0 ("g1")
        s.close_active_group();
        assert_eq!(s.worktrees.len(), 1);
        assert_eq!(s.active_group().unwrap().name, "g1");
        assert_eq!(s.active, 0);

        // Remove final group
        s.close_active_group();
        assert_eq!(s.worktrees.len(), 0);
        assert_eq!(s.active, 0);
    }

    #[test]
    fn switch_to_tab_clamps() {
        let mut s = Session::default();
        s.add_group(group("a"));
        s.switch_to_tab(9, 9);
        assert_eq!(s.active, 0);
        assert_eq!(s.active_group().unwrap().active_tab, 0);
    }

    #[test]
    fn active_tab_clamps_stale_index_to_a_real_tab() {
        // A mid-loop mutation can leave `active_tab` out of range momentarily
        // (e.g. a background reap shifting groups before the next re-clamp). The
        // getter must still resolve to a real tab — never `None` → the render's
        // phantom `Leaf(0)` splash over a live shell.
        let mut s = Session::default();
        let mut g = group("a");
        // Give the last tab a real split tree so we can prove we resolve to it,
        // not the placeholder `Leaf(0)`.
        g.tabs[0].center = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(3),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(7),
                },
            ],
        };
        s.add_group(g);
        s.active_group_mut().unwrap().active_tab = 9; // stale index

        let tab = s.active_tab().expect("stale index still resolves to a tab");
        assert!(
            matches!(tab.center, CenterTree::Split { .. }),
            "resolves to the real last tab, not a phantom Leaf(0)"
        );
        // The getter does not mutate the stored index (the loop re-clamps it).
        assert_eq!(s.active_group().unwrap().active_tab, 9);
    }

    #[test]
    fn active_tab_is_none_only_on_empty_session() {
        let s = Session::default(); // no worktrees at all
        assert!(
            s.active_tab().is_none(),
            "the empty-session signal is preserved after clamping"
        );
    }

    #[test]
    fn active_group_clamps_stale_index_to_a_real_group() {
        // The GROUP index has the same hazard as `active_tab`: a background reap
        // (delete_groups walks `session.active` onto removed slots) can leave
        // `self.active` out of range. `active_group()` must then resolve to a
        // real group so `active_tab()` reaches a real tab — never `None` → the
        // render's phantom `Leaf(0)` splash painted over a live shell.
        let mut s = Session::default();
        s.add_group(group("a"));
        let mut b = group("b");
        b.tabs[0].center = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(3),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(7),
                },
            ],
        };
        s.add_group(b);
        s.active = 9; // stale group index

        let g = s
            .active_group()
            .expect("stale index still resolves to a group");
        assert_eq!(g.name, "b", "resolves to the last group, not None");
        assert!(
            matches!(s.active_tab().unwrap().center, CenterTree::Split { .. }),
            "and therefore to a real tab, not a phantom Leaf(0)"
        );
        // The getter does not mutate the stored index (the loop re-clamps it).
        assert_eq!(s.active, 9);
    }

    #[test]
    fn active_group_is_none_only_on_empty_session() {
        let s = Session::default(); // no worktrees at all
        assert!(
            s.active_group().is_none(),
            "the empty-session signal is preserved after clamping"
        );
    }

    #[test]
    fn remap_pane_ids_rewrites_trees_focus_and_cwds() {
        let mut s = Session::default();
        let mut g = group("a");
        g.tabs[0].center = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(3),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(7),
                },
            ],
        };
        g.tabs[0].focused_pane = 7;
        g.tabs[0].focus_history = vec![3, 7];
        g.tabs[0].pane_cwds.insert(3, "/a".into());
        g.tabs[0].pane_cwds.insert(7, "/b".into());
        s.add_group(g);

        // Shift every id by 100.
        s.remap_pane_ids(|id| id + 100);

        let tab = &s.worktrees[0].tabs[0];
        assert_eq!(tab.center.pane_ids(), vec![103, 107]);
        assert_eq!(tab.focused_pane, 107);
        assert_eq!(
            tab.focus_history,
            vec![103, 107],
            "history ids remapped too"
        );
        assert_eq!(tab.pane_cwds.get(&103).map(String::as_str), Some("/a"));
        assert_eq!(tab.pane_cwds.get(&107).map(String::as_str), Some("/b"));
        assert!(!tab.pane_cwds.contains_key(&3), "old cwd key remapped");
    }

    #[test]
    fn closing_the_focused_pane_focuses_the_most_recently_focused_survivor() {
        // A | B | C, focus A then C then B, and close B: C is the pane the
        // user was on just before B, so C wins over the tree-order neighbor.
        let mut tab = tab_with_panes(&[1, 2, 3], 3);
        for pane in [1, 3, 2] {
            tab.focus_pane(pane);
        }
        assert!(tab.center.remove(2));
        assert!(tab.after_pane_closed(2));
        assert_eq!(tab.focused_pane, 3);
        assert_eq!(tab.focus_history, vec![1, 3]);
    }

    #[test]
    fn remove_pane_and_refocus_removes_then_applies_the_mru_rule() {
        // The helper the close handlers call: dropping it from a handler (or
        // reverting to a bare `center.remove`) changes this observable result.
        let mut tab = tab_with_panes(&[1, 2, 3], 3);
        for pane in [1, 3, 2] {
            tab.focus_pane(pane);
        }
        assert!(tab.remove_pane_and_refocus(2));
        assert_eq!(tab.center.pane_ids(), vec![1, 3]);
        assert_eq!(tab.focused_pane, 3, "MRU survivor, not the first pane");
    }

    #[test]
    fn closing_a_pane_releases_its_persisted_metadata() {
        let mut tab = tab_with_panes(&[1, 2], 2);
        tab.pane_cwds.insert(2, "/repo/wt".into());
        tab.pane_cmds.insert(
            2,
            PaneCmd {
                argv: vec!["editor".into()],
                cwd: Some("/repo/wt".into()),
            },
        );
        tab.pane_sessions.insert(
            2,
            ProviderSession {
                provider: "test".into(),
                id: "sandbox".into(),
                session: "session".into(),
            },
        );
        tab.pane_scrollback.insert(2, "recent output".into());

        assert!(tab.remove_pane_and_refocus(2));
        assert!(!tab.pane_cwds.contains_key(&2));
        assert!(!tab.pane_cmds.contains_key(&2));
        assert!(!tab.pane_sessions.contains_key(&2));
        assert!(!tab.pane_scrollback.contains_key(&2));
    }

    #[test]
    fn refusing_to_close_the_last_pane_keeps_its_metadata() {
        let mut tab = Tab::new("1");
        tab.center = CenterTree::Leaf(1);
        tab.focused_pane = 1;
        tab.pane_scrollback.insert(1, "still live".into());

        assert!(!tab.remove_pane_and_refocus(1));
        assert_eq!(
            tab.pane_scrollback.get(&1).map(String::as_str),
            Some("still live")
        );
    }

    #[test]
    fn closing_a_stack_member_before_the_active_one_keeps_the_focused_member_shown() {
        let mut tab = Tab::new("1");
        tab.center = CenterTree::Stack {
            panes: vec![1, 2, 3],
            active: 1,
        };
        tab.focus_pane(2);
        assert!(tab.remove_pane_and_refocus(1));
        assert_eq!(tab.focused_pane, 2);
        assert_eq!(
            tab.center,
            CenterTree::Stack {
                panes: vec![2, 3],
                active: 0
            },
            "the displayed member is the focused pane"
        );
    }

    #[test]
    fn remap_drops_history_ids_that_are_not_in_the_tree() {
        let mut s = Session::default();
        let mut g = group("a");
        g.tabs[0].center = CenterTree::Leaf(3);
        g.tabs[0].focused_pane = 3;
        g.tabs[0].focus_history = vec![99, 3];
        s.add_group(g);
        s.remap_pane_ids(|id| id + 100);
        assert_eq!(s.worktrees[0].tabs[0].focus_history, vec![103]);
    }

    #[test]
    fn tabs_differing_only_in_focus_history_are_equal() {
        let a = tab_with_panes(&[1, 2], 1);
        let mut b = a.clone();
        b.focus_history = vec![2, 1];
        assert_eq!(a, b);
    }

    #[test]
    fn closing_an_unfocused_pane_leaves_focus_where_it_is() {
        let mut tab = tab_with_panes(&[1, 2, 3], 3);
        tab.focus_pane(1);
        tab.focus_pane(3);
        assert!(tab.center.remove(1));
        assert!(!tab.after_pane_closed(1), "focus did not move");
        assert_eq!(tab.focused_pane, 3);
        assert_eq!(tab.focus_history, vec![3], "closed id dropped");
    }

    #[test]
    fn closed_pane_ids_are_dropped_from_the_focus_history() {
        let mut tab = tab_with_panes(&[1, 2, 3], 2);
        for pane in [1, 3, 2] {
            tab.focus_pane(pane);
        }
        // B (2) is focused; closing C (3) must not leave it as a future target.
        assert!(tab.center.remove(3));
        assert!(!tab.after_pane_closed(3));
        assert_eq!(tab.focus_history, vec![1, 2]);
        // Closing the focused B now falls back to the only survivor, A.
        assert!(tab.center.remove(2));
        assert!(tab.after_pane_closed(2));
        assert_eq!(tab.focused_pane, 1);
        assert_eq!(tab.focus_history, vec![1]);
    }

    #[test]
    fn closing_the_focused_pane_without_history_keeps_the_first_pane_fallback() {
        let mut tab = tab_with_panes(&[1, 2, 3], 2);
        assert!(tab.center.remove(2));
        assert!(tab.after_pane_closed(2));
        assert_eq!(tab.focused_pane, 1, "today's first-pane fallback");
        assert_eq!(tab.focus_history, vec![1]);
    }

    #[test]
    fn a_close_the_tree_refused_leaves_focus_and_history_alone() {
        // A tab's last leaf is never removed (`CenterTree::remove` returns
        // false), so the follow-up prune must not drop the live pane.
        let mut tab = Tab::new("1");
        tab.center = CenterTree::Leaf(1);
        tab.focus_pane(1);
        assert!(!tab.center.remove(1), "the last leaf is never removed");
        assert!(!tab.after_pane_closed(1), "focus did not move");
        assert_eq!(tab.focused_pane, 1);
        assert_eq!(tab.focus_history, vec![1], "a live pane stays remembered");
    }

    #[test]
    fn the_focus_history_is_bounded_and_deduplicated() {
        let mut tab = tab_with_panes(&[1, 2, 3], 1);
        for pane in 1..=40 {
            tab.focus_pane(pane);
        }
        assert_eq!(tab.focus_history.len(), FOCUS_HISTORY_MAX, "bounded");
        assert_eq!(tab.focus_history.last().copied(), Some(40));
        tab.focus_pane(40);
        assert_eq!(tab.focus_history.len(), FOCUS_HISTORY_MAX, "no regrowth");
        let times_focused = tab.focus_history.iter().filter(|p| **p == 40);
        assert_eq!(
            times_focused.count(),
            1,
            "a re-focus moves the id, it does not duplicate it"
        );
    }

    #[test]
    fn closing_the_expanded_stack_member_expands_the_previous_one() {
        let mut tab = Tab::new("1");
        tab.center = CenterTree::Stack {
            panes: vec![1, 2],
            active: 1,
        };
        tab.focus_pane(1);
        tab.focus_pane(2);
        assert!(tab.center.remove(2));
        assert!(tab.after_pane_closed(2));
        assert_eq!(tab.focused_pane, 1);
        assert_eq!(
            tab.center,
            CenterTree::Stack {
                panes: vec![1],
                active: 0,
            },
            "the remembered survivor is expanded"
        );
    }

    #[test]
    fn persist_then_resurrect_reproduces_the_session() {
        let db = temp_db();
        let sess = "s";
        let mut home = WorktreeGroup::new("app/home", GroupKind::Home, "/r");
        home.tabs[0].center = CenterTree::Leaf(0);
        let mut feat = WorktreeGroup::new("app/feat", GroupKind::Branch, "/wt/feat");
        feat.add_tab();
        feat.tabs[1].center = CenterTree::Leaf(2);
        feat.tabs[1].focused_pane = 2;
        let session = Session {
            id: sess.to_string(),
            worktrees: vec![home, feat],
            active: 1,
        };
        session.persist(&db, sess, 1234).unwrap();

        let back = Session::resurrect(&db, sess).unwrap();
        assert_eq!(back.worktrees, session.worktrees);
        assert_eq!(back.active, 1, "active group restored from session_state");
        assert_eq!(back.active_group().unwrap().active_tab, 1);

        // Persist again after closing a group: the snapshot replaces (no stale
        // rows from the clear-then-insert).
        let mut s2 = back;
        s2.close_active_group();
        s2.persist(&db, sess, 1235).unwrap();
        let back2 = Session::resurrect(&db, sess).unwrap();
        assert_eq!(back2.worktrees.len(), 1);
        assert_eq!(back2.worktrees[0].name, "app/home");
    }

    #[test]
    fn terminal_group_round_trips_through_persist_resurrect() {
        let db = temp_db();
        let sess = "s";
        let mut home = WorktreeGroup::new("app/home", GroupKind::Home, "/r");
        home.tabs[0].center = CenterTree::Leaf(0);
        // A terminal group: no worktree path, kind = Terminal. The connection
        // string lives in the separate `terminals` table (resolved by name at
        // materialize time), so the group itself only needs kind + name to
        // survive a restart and respawn its connection.
        let mut term = WorktreeGroup::new("term-ssh-host", GroupKind::Terminal, "");
        term.tabs[0].center = CenterTree::Leaf(0);
        let session = Session {
            id: sess.to_string(),
            worktrees: vec![home, term],
            active: 1,
        };
        session.persist(&db, sess, 1234).unwrap();

        let back = Session::resurrect(&db, sess).unwrap();
        let t = back
            .worktrees
            .iter()
            .find(|g| g.name == "term-ssh-host")
            .expect("terminal group survives resurrect");
        assert_eq!(t.kind, GroupKind::Terminal, "terminal kind round-trips");
        assert_eq!(t.path, "", "terminal carries no worktree path");
    }

    #[test]
    fn new_registered_worktree_resurrects_below_positionless_ones() {
        let db = temp_db();
        let sess = "s";
        let home = WorktreeGroup::new("app/home", GroupKind::Home, "/r");
        let old = WorktreeGroup::new("app/old", GroupKind::Branch, "/wt/old");
        let new = WorktreeGroup::new("app/new", GroupKind::Branch, "/wt/new");
        let session = Session {
            id: sess.to_string(),
            worktrees: vec![home, old, new],
            active: 0,
        };
        session.persist(&db, sess, 1234).unwrap();
        // Only the freshly-created worktree gets a registry row (position 0);
        db.put_workspace("/r", "app", "repo").unwrap();
        db.put_worktree("app/new", "/r", "/wt/new", "new", None, None)
            .unwrap();

        let back = Session::resurrect(&db, sess).unwrap();
        let names: Vec<&str> = back.worktrees.iter().map(|g| g.name.as_str()).collect();
        // The new worktree must stay at the BOTTOM, below the pre-existing
        // (positionless) "old" branch — home leads, registered worktrees trail.
        assert_eq!(names, vec!["app/home", "app/old", "app/new"]);
    }

    #[test]
    fn manual_registry_order_survives_session_resurrection() {
        let db = temp_db();
        let session = Session {
            id: "/r".to_string(),
            worktrees: vec![
                WorktreeGroup::new("app/home", GroupKind::Home, "/r"),
                WorktreeGroup::new("app/a", GroupKind::Branch, "/wt/a"),
                WorktreeGroup::new("app/b", GroupKind::Branch, "/wt/b"),
                WorktreeGroup::new("app/c", GroupKind::Branch, "/wt/c"),
            ],
            active: 0,
        };
        session.persist(&db, "/r", 1234).unwrap();
        db.put_workspace("/r", "app", "repo").unwrap();
        for (tab, path) in [("app/a", "/wt/a"), ("app/b", "/wt/b"), ("app/c", "/wt/c")] {
            db.put_worktree(tab, "/r", path, "branch", None, None)
                .unwrap();
        }
        let manual_order = vec![
            "/wt/c".to_string(),
            "/wt/a".to_string(),
            "/wt/b".to_string(),
        ];
        db.set_worktree_order(&manual_order).unwrap();

        let restored = Session::resurrect(&db, "/r").unwrap();
        let names: Vec<&str> = restored
            .worktrees
            .iter()
            .map(|group| group.name.as_str())
            .collect();
        assert_eq!(names, vec!["r/home", "app/c", "app/a", "app/b"]);
    }

    #[test]
    fn switch_to_workspace_names_home_group_with_canonical_slug() {
        let db = temp_db();
        let mut s = Session {
            id: "/r/old".into(),
            ..Default::default()
        };
        s.switch_to_workspace("/r/SCHOOL", &db).unwrap();
        assert_eq!(
            s.worktrees[0].name, "school/home",
            "home group is keyed by the DB slug, not the raw basename"
        );
        assert_eq!(s.worktrees[0].kind, GroupKind::Home);

        // A different path with the same basename gets the -2 suffixed slug.
        let mut s2 = Session {
            id: "/r/old".into(),
            ..Default::default()
        };
        s2.switch_to_workspace("/elsewhere/SCHOOL", &db).unwrap();
        assert_eq!(s2.worktrees[0].name, "school-2/home");
    }

    #[test]
    fn resurrect_normalizes_legacy_home_prefix_and_preserves_active() {
        let db = temp_db();
        let repo = "/r/SCHOOL";
        // Legacy layout: raw-basename home group + canonical branch group,
        // with the active tab persisted under the legacy name.
        let legacy = Session {
            id: repo.into(),
            worktrees: vec![
                WorktreeGroup::new("school/feat", GroupKind::Branch, "/wt/feat"),
                WorktreeGroup::new("SCHOOL/home", GroupKind::Home, repo),
            ],
            active: 1,
        };
        legacy.persist(&db, repo, 1).unwrap();

        let s = Session::resurrect(&db, repo).unwrap();
        let names: Vec<_> = s.worktrees.iter().map(|g| g.name.as_str()).collect();
        // home leads the raw vec; the branch trails it.
        assert_eq!(names, vec!["school/home", "school/feat"]);
        assert_eq!(
            s.active_group().unwrap().name,
            "school/home",
            "active group (home) survives the rename"
        );
    }

    #[test]
    fn resurrect_drops_foreign_workspace_groups_and_keeps_legacy_home_and_terminals() {
        let db = temp_db();
        let repo = "/r/SCHOOL";
        let legacy = Session {
            id: repo.into(),
            worktrees: vec![
                WorktreeGroup::new("SCHOOL/home", GroupKind::Home, repo),
                WorktreeGroup::new("lib/feat", GroupKind::Branch, "/wt/lib-feat"),
                WorktreeGroup::new("terminals/ops", GroupKind::Terminal, ""),
            ],
            active: 0,
        };
        legacy.persist(&db, repo, 1).unwrap();

        let loaded = Session::resurrect(&db, repo).unwrap();
        let names: Vec<_> = loaded.worktrees.iter().map(|g| g.name.as_str()).collect();
        assert!(
            names.contains(&"school/home"),
            "legacy home prefix is renamed"
        );
        assert!(
            names.contains(&"terminals/ops"),
            "terminal group is preserved"
        );
        assert!(!names.contains(&"lib/feat"), "foreign group is pruned");

        loaded.persist(&db, repo, 2).unwrap();
        let round_trip = Session::resurrect(&db, repo).unwrap();
        assert!(
            round_trip.worktrees.iter().all(|g| g.name != "lib/feat"),
            "persist after pruning must not restore the foreign group"
        );
    }

    #[test]
    fn accepted_workspace_switch_prune_kills_daemon_sessions_after_apply() {
        let db = temp_db();
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().to_string_lossy().into_owned();
        let home = thegn_core::repo::home_tab(&thegn_core::repo::repo_slug_with(
            &db,
            std::path::Path::new(&repo),
        ));
        let sid = format!("pruned-foreign-{}", std::process::id());
        let mut foreign = WorktreeGroup::new("lib/feat", GroupKind::Branch, "/wt/lib-feat");
        foreign.tabs[0].pane_sessions.insert(
            0,
            ProviderSession {
                provider: "daemon".into(),
                id: String::new(),
                session: sid.clone(),
            },
        );
        let legacy = Session {
            id: repo.clone(),
            worktrees: vec![WorktreeGroup::new(home, GroupKind::Home, &repo), foreign],
            active: 0,
        };
        legacy.persist(&db, &repo, 1).unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let prepared = Session::prepare_workspace_switch(
            &repo,
            &db,
            &thegn_core::config::Config::default(),
            thegn_core::repo::main_worktree(std::path::Path::new(&repo)).is_some(),
        )
        .unwrap();

        assert!(
            prepared.worktrees.iter().all(|g| g.name != "lib/feat"),
            "the foreign group is pruned"
        );
        assert!(!crate::handlers::daemon_lifecycle::take_latched_orphan_kill(&sid));
        let mut session = Session::default();
        let _entered = runtime.enter();
        session.apply_workspace_switch(&repo, prepared, &thegn_core::config::Config::default());
        assert!(
            crate::handlers::daemon_lifecycle::take_latched_orphan_kill(&sid),
            "accepted cold apply dispatches the pruned group's daemon session kill"
        );
    }

    #[test]
    fn discarded_workspace_switch_prune_does_not_kill_daemon_sessions() {
        let db = temp_db();
        let scratch = tempfile::tempdir().unwrap();
        let repo = scratch.path().to_string_lossy().into_owned();
        let home = thegn_core::repo::home_tab(&thegn_core::repo::repo_slug_with(
            &db,
            std::path::Path::new(&repo),
        ));
        let sid = format!("pruned-discarded-{}", std::process::id());
        let mut foreign = WorktreeGroup::new("lib/feat", GroupKind::Branch, "/wt/lib-feat");
        foreign.tabs[0].pane_sessions.insert(
            0,
            ProviderSession {
                provider: "daemon".into(),
                id: String::new(),
                session: sid.clone(),
            },
        );
        Session {
            id: repo.clone(),
            worktrees: vec![WorktreeGroup::new(home, GroupKind::Home, &repo), foreign],
            active: 0,
        }
        .persist(&db, &repo, 1)
        .unwrap();

        let prepared = Session::prepare_workspace_switch(
            &repo,
            &db,
            &thegn_core::config::Config::default(),
            thegn_core::repo::main_worktree(std::path::Path::new(&repo)).is_some(),
        )
        .unwrap();
        assert!(prepared.worktrees.iter().all(|g| g.name != "lib/feat"));
        let mut pending = crate::workspace_switch_prep::PendingSwitch::default();
        let request = pending.begin(crate::workspace_switch_prep::SwitchRequestSpec {
            target: repo.clone(),
            group: None,
            after: crate::workspace_switch_prep::AfterSwitch::default(),
        });
        let route = crate::workspace_switch_prep::route_created(
            request.clone(),
            Ok(crate::workspace_switch_prep::CreateOutcome::Repo {
                root: repo.clone(),
                prepared,
                sidebar_entry: None,
            }),
            pending.current(request.seq),
            &repo,
        );
        assert!(matches!(
            route,
            crate::workspace_switch_prep::CreatedRoute::AlreadyOpen { .. }
        ));
        assert!(
            !crate::handlers::daemon_lifecycle::take_latched_orphan_kill(&sid),
            "discarding a cold result preserves the daemon session"
        );
    }

    #[test]
    fn resurrect_keeps_registered_old_prefix_and_slugified_legacy_branch() {
        let db = temp_db();
        let repo = "/r/SCHOOL";
        let wt = temp_worktree_dir("legacy-prefix-session-match");
        db.put_worktree("old/feat", repo, &wt, "feat", None, None)
            .unwrap();
        let session = Session {
            id: repo.into(),
            worktrees: vec![
                WorktreeGroup::new("app/home", GroupKind::Home, repo),
                WorktreeGroup::new("old/feat", GroupKind::Branch, &wt),
                WorktreeGroup::new("SCHOOL/feat", GroupKind::Branch, "/wt/school-feat"),
            ],
            active: 0,
        };
        session.persist(&db, repo, 1).unwrap();

        let loaded = Session::resurrect(&db, repo).unwrap();
        let names: Vec<_> = loaded
            .worktrees
            .iter()
            .map(|group| group.name.as_str())
            .collect();

        assert!(
            names.contains(&"old/feat"),
            "registered path is retained despite its old tab prefix"
        );
        assert!(
            names.contains(&"SCHOOL/feat"),
            "legacy branch prefix that slugifies to the canonical slug is retained"
        );
    }

    #[test]
    fn registered_path_match_accepts_session_name_with_a_different_repo_root() {
        let row = thegn_core::models::WorktreeRow {
            worktree: "/wt/old-feat".into(),
            branch: "feat".into(),
            agent: String::new(),
            created_at: 0,
            repo_root: "/different/repo/root".into(),
            tab_name: "old/feat".into(),
            session_name: "/r/SCHOOL".into(),
            location: String::new(),
            position: 0,
            sandbox_backend: None,
            observed_backend: None,
            folder_id: None,
            env_name: None,
            sandbox_profile: None,
        };

        let paths = registered_group_paths(&[row], "/r/SCHOOL");

        assert!(paths.contains("/wt/old-feat"));
    }

    #[test]
    fn resurrect_skips_home_rename_that_would_collide() {
        let db = temp_db();
        let repo = "/r/SCHOOL";
        let legacy = Session {
            id: repo.into(),
            worktrees: vec![
                WorktreeGroup::new("school/home", GroupKind::Home, repo),
                WorktreeGroup::new("SCHOOL/home", GroupKind::Home, "/r/other-checkout"),
            ],
            active: 0,
        };
        legacy.persist(&db, repo, 1).unwrap();

        let s = Session::resurrect(&db, repo).unwrap();
        let names: Vec<_> = s.worktrees.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["school/home", "SCHOOL/home"],
            "a rename that would duplicate an existing group name is skipped"
        );
    }

    #[test]
    fn resurrect_two_legacy_home_groups_dont_rename_to_same_name() {
        let db = temp_db();
        let repo = "/r/SCHOOL";
        // Two legacy home groups whose raw prefixes differ ("SCHOOL" vs "School")
        // but both canonicalize to the same slug. Only the first may take the
        // canonical name; the second keeps its legacy name so the two rows stay
        // distinct (unique per session; duplicates collapse on persist).
        let legacy = Session {
            id: repo.into(),
            worktrees: vec![
                WorktreeGroup::new("SCHOOL/home", GroupKind::Home, repo),
                WorktreeGroup::new("School/home", GroupKind::Home, "/r/other-checkout"),
            ],
            active: 0,
        };
        legacy.persist(&db, repo, 1).unwrap();

        let s = Session::resurrect(&db, repo).unwrap();
        let names: Vec<_> = s.worktrees.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(
            names.iter().filter(|n| **n == "school/home").count(),
            1,
            "at most one group takes the canonical name"
        );
        // Distinctness preserved: two rows, no collision.
        let unique: std::collections::HashSet<_> = names.iter().collect();
        assert_eq!(unique.len(), names.len(), "group names stay unique");
    }

    /// A real directory outside any plausible `worktrees_dir`, for rows the
    /// local-dir check must see as present (git is the source of truth: a LOCAL
    /// row whose dir is gone is stale and never resurrects).
    fn temp_worktree_dir(tag: &str) -> String {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "tg-host-wt-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&p); // best-effort: cleanup: the target may already be gone; a failed removal never fails the caller
        std::fs::create_dir_all(&p).unwrap();
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn resurrect_adopts_a_row_whose_recorded_repo_root_differs() {
        // THE-73: the registry row's `repo_path` is bookkeeping — whatever
        // string the REGISTERING process resolved (a different `$HOME`, a
        // symlinked checkout, a differently-normalised root). The identity is
        // the DB-assigned slug, and the row's `{slug}/…` tab prefix already
        // carries it, so the row must be adopted even though the recorded root
        // doesn't byte-match this session's path — and regardless of where on
        // disk the worktree lives.
        let db = temp_db();
        let repo = "/home/me/code/school";
        let slug = thegn_core::repo::repo_slug_with(&db, std::path::Path::new(repo));
        let wt = temp_worktree_dir("foreign-root");
        db.put_worktree(
            &format!("{slug}/foo"),
            "/other-home/me/code/school",
            &wt,
            "foo",
            None,
            None,
        )
        .unwrap();

        let s = Session::resurrect(&db, repo).unwrap();
        let adopted = s
            .worktrees
            .iter()
            .find(|g| g.name == format!("{slug}/foo"))
            .expect("a slug-prefixed registry row is adopted whatever root it recorded");
        assert_eq!(adopted.path, wt);
        assert_eq!(adopted.kind, GroupKind::Branch);
    }

    #[test]
    fn resurrect_still_ignores_another_workspaces_row() {
        // Widening arm 2 must not make adoption promiscuous: a row whose tab
        // carries a DIFFERENT slug belongs to another workspace, and its dir
        // existing is not license to pull it into this session's tree.
        let db = temp_db();
        let repo = "/home/me/code/school";
        let slug = thegn_core::repo::repo_slug_with(&db, std::path::Path::new(repo));
        let other =
            thegn_core::repo::repo_slug_with(&db, std::path::Path::new("/home/me/code/elsewhere"));
        assert_ne!(slug, other, "fixture sanity: two distinct workspaces");
        let wt = temp_worktree_dir("other-workspace");
        db.put_worktree(
            &format!("{other}/foo"),
            "/home/me/code/elsewhere",
            &wt,
            "foo",
            None,
            None,
        )
        .unwrap();

        let s = Session::resurrect(&db, repo).unwrap();
        assert!(
            s.worktrees.is_empty(),
            "another workspace's row is not adopted: {:?}",
            s.worktrees.iter().map(|g| &g.name).collect::<Vec<_>>()
        );
    }

    #[test]
    fn resurrect_does_not_duplicate_an_already_known_group() {
        // The `!known(...)` guard still holds now that arm 2 matches more rows:
        // a registry row for a group the persisted layout already carries must
        // not be adopted a second time.
        let db = temp_db();
        let repo = "/home/me/code/school";
        let slug = thegn_core::repo::repo_slug_with(&db, std::path::Path::new(repo));
        let wt = temp_worktree_dir("already-known");
        let tab = format!("{slug}/foo");
        let persisted = Session {
            id: repo.into(),
            worktrees: vec![WorktreeGroup::new(
                tab.clone(),
                GroupKind::Branch,
                wt.clone(),
            )],
            active: 0,
        };
        persisted.persist(&db, repo, 1).unwrap();
        // Same tab name, a repo_path that doesn't match the session path.
        db.put_worktree(&tab, "/other-home/me/code/school", &wt, "foo", None, None)
            .unwrap();

        let s = Session::resurrect(&db, repo).unwrap();
        assert_eq!(
            s.worktrees.iter().filter(|g| g.name == tab).count(),
            1,
            "the registry row does not duplicate the persisted group"
        );
    }

    #[test]
    fn switch_to_workspace_deferred_keeps_a_remote_worktree_the_shim_would_drop() {
        // THE-73: the workspace switch used to resurrect through the
        // default-config shim, whose empty `cfg.env` cannot recognise a
        // non-local placement — so a worktree living off-host (here: cleanly
        // inheriting an ssh ambient default) was classified local, failed the
        // `is_dir` check and vanished from the tree on click. With the real
        // config threaded through it survives.
        use thegn_core::config::{Config, EnvConfig, PlacementMode};
        let db = temp_db();
        let repo = "/home/me/code/ssh-repo";
        let slug = thegn_core::repo::repo_slug_with(&db, std::path::Path::new(repo));
        let tab = format!("{slug}/feat");
        // No `location`, no pinned `env_name`, and a dir that isn't on this host.
        db.put_worktree(&tab, repo, "/off-host/nowhere/feat", "feat", None, None)
            .unwrap();

        let mut cfg = Config::default();
        cfg.env.insert(
            "ageless".into(),
            EnvConfig {
                placement: PlacementMode::Ssh,
                ..Default::default()
            },
        );
        cfg.sandbox.default_env = "ageless".into();

        let mut s = Session::default();
        s.switch_to_workspace_deferred(repo, &db, &cfg).unwrap();
        assert!(
            s.worktrees.iter().any(|g| g.name == tab),
            "a remote worktree survives the switch when the real config is threaded through"
        );

        // The shim's view, pinned for contrast: with no envs the same row is
        // classified local and dropped for its missing dir.
        let mut shim = Session::default();
        shim.switch_to_workspace_deferred(repo, &db, &Config::default())
            .unwrap();
        assert!(
            !shim.worktrees.iter().any(|g| g.name == tab),
            "sanity: the default-config shim is what dropped it"
        );
    }

    #[test]
    fn adopt_missing_registered_appends_a_row_the_live_session_lacks() {
        // THE-73: a warm workspace switch replays the tree as it was parked, so
        // a worktree registered meanwhile (`thegn wt new` from another shell)
        // is only in the DB. Adopting it must APPEND — `active` is an index, so
        // a re-sort would move the user's focus and reorder their tabs.
        let db = temp_db();
        let repo = "/home/me/code/school";
        let slug = thegn_core::repo::repo_slug_with(&db, std::path::Path::new(repo));
        // Registered while the workspace was parked; its dir is far outside any
        // plausible `worktrees_dir` and its recorded root doesn't byte-match.
        let wt = temp_worktree_dir("live-append");
        db.put_worktree(
            &format!("{slug}/foo"),
            "/other-home/me/code/school",
            &wt,
            "foo",
            None,
            None,
        )
        .unwrap();

        let mut s = Session {
            id: repo.into(),
            worktrees: vec![
                WorktreeGroup::new(format!("{slug}/home"), GroupKind::Home, repo),
                WorktreeGroup::new(format!("{slug}/zzz"), GroupKind::Branch, "/tmp/zzz"),
            ],
            active: 1,
        };

        let n = s.adopt_missing_registered(&db, &thegn_core::config::Config::default());
        assert_eq!(n, 1, "exactly the one row the session lacked");
        assert_eq!(
            s.worktrees
                .iter()
                .map(|g| g.name.as_str())
                .collect::<Vec<_>>(),
            vec![
                format!("{slug}/home").as_str(),
                format!("{slug}/zzz").as_str(),
                format!("{slug}/foo").as_str(),
            ],
            "appended last; the pre-existing groups keep their order"
        );
        assert_eq!(s.worktrees[2].path, wt);
        assert_eq!(
            s.worktrees[s.active].name,
            format!("{slug}/zzz"),
            "focus stays on the SAME group by name, not just the same index"
        );
    }

    #[test]
    fn adopt_missing_registered_is_a_no_op_when_the_registry_matches() {
        let db = temp_db();
        let repo = "/home/me/code/school";
        let slug = thegn_core::repo::repo_slug_with(&db, std::path::Path::new(repo));
        let wt = temp_worktree_dir("already-live");
        let tab = format!("{slug}/foo");
        db.put_worktree(&tab, repo, &wt, "foo", None, None).unwrap();

        let before = vec![
            WorktreeGroup::new(format!("{slug}/home"), GroupKind::Home, repo),
            WorktreeGroup::new(tab, GroupKind::Branch, &wt),
        ];
        let mut s = Session {
            id: repo.into(),
            worktrees: before.clone(),
            active: 0,
        };

        let n = s.adopt_missing_registered(&db, &thegn_core::config::Config::default());
        assert_eq!(n, 0);
        assert_eq!(s.worktrees, before, "nothing mutated");
        assert_eq!(s.active, 0);
    }

    #[test]
    fn adopt_missing_registered_ignores_a_non_path_session_id() {
        // `put_worktree` stamps `session_name = db::session()`, which is the
        // literal "default" on every machine that hasn't set `THEGN_SESSION` —
        // so a session whose id happens to BE "default" would match arm 1 and
        // hoover up every row in the registry. A non-path id has no workspace
        // identity and must adopt nothing.
        let db = temp_db();
        let wt = temp_worktree_dir("non-path-id");
        db.put_worktree(
            "elsewhere/foo",
            "/home/me/code/elsewhere",
            &wt,
            "foo",
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            db.worktrees().unwrap()[0].session_name,
            thegn_core::db::session(),
            "fixture sanity: the row carries the ambient session name"
        );

        for id in ["default", ""] {
            let mut s = Session {
                id: id.into(),
                worktrees: Vec::new(),
                active: 0,
            };
            let n = s.adopt_missing_registered(&db, &thegn_core::config::Config::default());
            assert_eq!(n, 0, "session id {id:?} adopts nothing");
            assert!(s.worktrees.is_empty());
        }
    }

    #[test]
    fn epoch_is_unique_per_group_and_ignored_by_equality() {
        let first = WorktreeGroup::new("app/feat", GroupKind::Branch, "/wt/feat");
        let second = WorktreeGroup::new("app/feat", GroupKind::Branch, "/wt/feat");
        assert_ne!(first.epoch, second.epoch);
        assert_eq!(first, second);

        let session = Session {
            id: "s".into(),
            worktrees: vec![first.clone()],
            active: 0,
        };
        let hydrated = session.clone_for_hydrate();
        assert_eq!(hydrated.worktrees[0].epoch, first.epoch);
    }

    #[test]
    fn prepare_then_apply_matches_resurrected_second_workspace() {
        let scratch = tempfile::tempdir().unwrap();
        let db = Db::open_at(&scratch.path().join("db.sqlite")).unwrap();
        let first_repo = scratch.path().join("prepared-switch-a");
        let repo = scratch.path().join("prepared-switch-b");
        std::fs::create_dir(&first_repo).unwrap();
        std::fs::create_dir(&repo).unwrap();
        let first_repo = first_repo.to_string_lossy().into_owned();
        let repo = repo.to_string_lossy().into_owned();
        let first_slug = thegn_core::repo::repo_slug_with(&db, std::path::Path::new(&first_repo));
        let slug = thegn_core::repo::repo_slug_with(&db, std::path::Path::new(&repo));
        let first = Session {
            id: first_repo.clone(),
            worktrees: vec![WorktreeGroup::new(
                format!("{first_slug}/main"),
                GroupKind::Home,
                &first_repo,
            )],
            active: 0,
        };
        first.persist(&db, &first_repo, 10).unwrap();
        let second = Session {
            id: repo.clone(),
            worktrees: vec![WorktreeGroup::new(
                format!("{slug}/main"),
                GroupKind::Home,
                &repo,
            )],
            active: 0,
        };
        second.persist(&db, &repo, 11).unwrap();

        let mut split = first;
        let prepared = Session::prepare_workspace_switch(
            &repo,
            &db,
            &thegn_core::config::Config::default(),
            thegn_core::repo::main_worktree(std::path::Path::new(&repo)).is_some(),
        )
        .unwrap();
        split.apply_workspace_switch(&repo, prepared, &thegn_core::config::Config::default());
        let expected =
            Session::resurrect_with_cfg(&db, &repo, &thegn_core::config::Config::default())
                .unwrap();
        assert_eq!(split.id, repo);
        assert_eq!(split.worktrees, expected.worktrees);
        assert_eq!(split.active, expected.active);
    }

    #[test]
    fn prepare_empty_workspace_seeds_workspace_row_and_slug_home_group() {
        let scratch = tempfile::tempdir().unwrap();
        let db = Db::open_at(&scratch.path().join("db.sqlite")).unwrap();
        let repo = scratch.path().join("empty-workspace");
        std::fs::create_dir(&repo).unwrap();
        let repo = repo.to_string_lossy().into_owned();
        let slug = thegn_core::repo::repo_slug_with(&db, std::path::Path::new(&repo));
        let prepared = Session::prepare_workspace_switch(
            &repo,
            &db,
            &thegn_core::config::Config::default(),
            thegn_core::repo::main_worktree(std::path::Path::new(&repo)).is_some(),
        )
        .unwrap();
        assert_eq!(
            prepared.worktrees[0].name,
            thegn_core::repo::home_tab(&slug)
        );
        assert!(
            db.workspaces()
                .unwrap()
                .iter()
                .any(|row| row.repo_path == repo)
        );
    }

    #[test]
    fn adopt_prepare_apply_matches_adopt_missing_registered() {
        let scratch = tempfile::tempdir().unwrap();
        let db = Db::open_at(&scratch.path().join("db.sqlite")).unwrap();
        let repo = "/home/me/code/adopt-prepared";
        let slug = thegn_core::repo::repo_slug_with(&db, std::path::Path::new(repo));
        let worktree = scratch.path().join("worktree");
        std::fs::create_dir(&worktree).unwrap();
        let worktree = worktree.to_string_lossy().into_owned();
        db.put_worktree(
            &format!("{slug}/extra"),
            repo,
            &worktree,
            "extra",
            None,
            None,
        )
        .unwrap();
        let original = Session {
            id: repo.into(),
            worktrees: vec![WorktreeGroup::new(
                format!("{slug}/main"),
                GroupKind::Home,
                repo,
            )],
            active: 0,
        };
        let mut direct = original.clone();
        direct.adopt_missing_registered(&db, &thegn_core::config::Config::default());
        let prepared = Session::prepare_registered_adoption(
            &original.id,
            &original.worktrees,
            &db,
            &thegn_core::config::Config::default(),
        );
        let mut split = original;
        split.apply_registered_adoption(prepared);
        assert_eq!(split.worktrees, direct.worktrees);
        assert_eq!(split.active, direct.active);
    }

    #[test]
    fn adoption_does_not_resurrect_a_group_removed_between_prepare_and_apply() {
        let scratch = tempfile::tempdir().unwrap();
        let db = Db::open_at(&scratch.path().join("db.sqlite")).unwrap();
        let repo = "/home/me/code/adopt-race";
        let slug = thegn_core::repo::repo_slug_with(&db, std::path::Path::new(repo));
        let worktree = scratch.path().join("registered");
        std::fs::create_dir(&worktree).unwrap();
        let worktree = worktree.to_string_lossy().into_owned();
        db.put_worktree(
            &format!("{slug}/registered"),
            repo,
            &worktree,
            "registered",
            None,
            None,
        )
        .unwrap();
        let prepared_existing = vec![
            WorktreeGroup::new(format!("{slug}/home"), GroupKind::Home, repo),
            WorktreeGroup::new("removed/branch", GroupKind::Branch, "/gone"),
        ];
        let rows = Session::prepare_registered_adoption(
            repo,
            &prepared_existing,
            &db,
            &thegn_core::config::Config::default(),
        );
        let mut live = Session {
            id: repo.into(),
            worktrees: vec![prepared_existing[0].clone()],
            active: 0,
        };
        live.apply_registered_adoption(rows);
        assert!(
            !live
                .worktrees
                .iter()
                .any(|group| group.name == "removed/branch")
        );
        assert!(
            live.worktrees
                .iter()
                .any(|group| group.name == format!("{slug}/registered"))
        );
    }

    #[test]
    fn slug_unresolved_adoption_skips_foreign_prefix() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("db.sqlite");
        let db = Db::open_at(&path).unwrap();
        assert_eq!(
            db.slug_for_repo("/elsewhere/same-name", "same-name")
                .unwrap(),
            "same-name"
        );
        let foreign = scratch.path().join("foreign");
        std::fs::create_dir(&foreign).unwrap();
        let foreign = foreign.to_string_lossy().into_owned();
        db.put_worktree(
            "same-name/feat",
            "/elsewhere/same-name",
            &foreign,
            "feat",
            None,
            None,
        )
        .unwrap();
        let ro = Db::open_read_only_wal_at(&path)
            .unwrap()
            .expect("db file exists");

        let adopted = Session::prepare_registered_adoption(
            "/home/me/code/same-name",
            &[],
            &ro,
            &thegn_core::config::Config::default(),
        );
        assert!(!adopted.iter().any(|group| group.name == "same-name/feat"));
    }

    #[test]
    fn slug_unresolved_resurrect_keeps_every_group() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("db.sqlite");
        let db = Db::open_at(&path).unwrap();
        assert_eq!(
            db.slug_for_repo("/elsewhere/same-name", "same-name")
                .unwrap(),
            "same-name"
        );
        let repo = "/home/me/code/same-name";
        let topic = scratch.path().join("topic");
        std::fs::create_dir(&topic).unwrap();
        let persisted = Session {
            id: repo.into(),
            worktrees: vec![
                WorktreeGroup::new("same-name-2/home", GroupKind::Home, repo),
                WorktreeGroup::new(
                    "same-name-2/topic",
                    GroupKind::Branch,
                    topic.to_string_lossy().into_owned(),
                ),
            ],
            active: 0,
        };
        persisted.persist(&db, repo, 0).unwrap();
        let ro = Db::open_read_only_wal_at(&path)
            .unwrap()
            .expect("db file exists");

        let resurrected =
            Session::resurrect_with_cfg(&ro, repo, &thegn_core::config::Config::default()).unwrap();
        assert_eq!(
            resurrected
                .worktrees
                .iter()
                .map(|group| group.name.as_str())
                .collect::<Vec<_>>(),
            ["same-name-2/home", "same-name-2/topic"]
        );
    }

    #[test]
    fn slug_unresolved_workspace_switch_errors() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("db.sqlite");
        let db = Db::open_at(&path).unwrap();
        assert_eq!(
            db.slug_for_repo("/elsewhere/same-name", "same-name")
                .unwrap(),
            "same-name"
        );
        let ro = Db::open_read_only_wal_at(&path)
            .unwrap()
            .expect("db file exists");

        assert!(
            Session::prepare_workspace_switch(
                "/home/me/code/same-name",
                &ro,
                &thegn_core::config::Config::default(),
                false,
            )
            .is_err()
        );
    }

    #[test]
    fn workspace_slug_hint_prefers_the_home_group() {
        let session = Session {
            id: "/r/app".into(),
            worktrees: vec![
                WorktreeGroup::new("app-2/feat", GroupKind::Branch, "/r/app-feat"),
                WorktreeGroup::new("app-2/home", GroupKind::Home, "/r/app"),
            ],
            active: 0,
        };

        assert_eq!(session.workspace_slug_hint(), Some("app-2".to_string()));
    }

    #[test]
    fn workspace_slug_hint_ignores_terminals_and_disagreeing_branches() {
        let disagreeing = Session {
            id: "/r/app".into(),
            worktrees: vec![
                WorktreeGroup::new("ssh/box", GroupKind::Terminal, "/remote"),
                WorktreeGroup::new("a/x", GroupKind::Branch, "/r/a"),
                WorktreeGroup::new("b/y", GroupKind::Branch, "/r/b"),
            ],
            active: 0,
        };
        assert_eq!(disagreeing.workspace_slug_hint(), None);

        let agreeing = Session {
            id: "/r/app".into(),
            worktrees: vec![
                WorktreeGroup::new("ssh/box", GroupKind::Terminal, "/remote"),
                WorktreeGroup::new("a/x", GroupKind::Branch, "/r/a"),
            ],
            active: 0,
        };
        assert_eq!(agreeing.workspace_slug_hint(), Some("a".to_string()));

        let empty = Session {
            id: "/r/app".into(),
            worktrees: Vec::new(),
            active: 0,
        };
        assert_eq!(empty.workspace_slug_hint(), None);

        let empty_id = Session {
            id: String::new(),
            worktrees: vec![WorktreeGroup::new("a/home", GroupKind::Home, "")],
            active: 0,
        };
        assert_eq!(empty_id.workspace_slug_hint(), None);
    }

    /// Three tabs "1 2 3": tab 0 holds panes 1+2 split, tab 1 pane 3, tab 2 pane 4.
    fn rearrange_session() -> Session {
        let mut g = WorktreeGroup::new("app/home", GroupKind::Home, "/tmp/app");
        g.tabs = vec![Tab::new("1"), Tab::new("2"), Tab::new("3")];
        g.tabs[0].center = CenterTree::Leaf(1);
        g.tabs[0].center.split(1, Dir::Row, 2);
        g.tabs[0].focused_pane = 2;
        g.tabs[1].center = CenterTree::Leaf(3);
        g.tabs[1].focused_pane = 3;
        g.tabs[2].center = CenterTree::Leaf(4);
        g.tabs[2].focused_pane = 4;
        Session {
            id: "/tmp/app".into(),
            worktrees: vec![g],
            active: 0,
        }
    }

    fn tab_panes(s: &Session) -> Vec<Vec<u32>> {
        s.worktrees[0]
            .tabs
            .iter()
            .map(|t| t.center.pane_ids())
            .collect()
    }

    #[test]
    fn move_active_tab_reorders_without_wrapping() {
        let mut s = rearrange_session();
        assert!(!s.move_active_tab(false), "no wrap past the left edge");
        assert!(s.move_active_tab(true));
        assert_eq!(s.worktrees[0].active_tab, 1);
        assert_eq!(tab_panes(&s), vec![vec![3], vec![1, 2], vec![4]]);
        assert!(s.move_active_tab(true));
        assert!(!s.move_active_tab(true), "no wrap past the right edge");
        assert_eq!(tab_panes(&s), vec![vec![3], vec![4], vec![1, 2]]);
        assert_eq!(s.worktrees[0].active_tab, 2);
        let titles: Vec<&str> = s.worktrees[0]
            .tabs
            .iter()
            .map(|t| t.title.as_str())
            .collect();
        assert_eq!(titles, ["1", "2", "3"]);
    }

    #[test]
    fn move_tab_to_drags_a_tab_to_a_slot() {
        let mut s = rearrange_session();
        assert!(!s.move_tab_to(1, 1));
        assert!(!s.move_tab_to(0, 3));
        assert!(s.move_tab_to(0, 2));
        assert_eq!(tab_panes(&s), vec![vec![3], vec![4], vec![1, 2]]);
        assert_eq!(s.worktrees[0].active_tab, 2);
        assert!(s.move_tab_to(2, 0));
        assert_eq!(tab_panes(&s), vec![vec![1, 2], vec![3], vec![4]]);
    }

    #[test]
    fn tab_order_survives_the_layout_snapshot() {
        let mut s = rearrange_session();
        assert!(s.move_active_tab(true));
        let snap = s.layout_snapshot("sess", 0);
        let order: Vec<i64> = snap.tabs.iter().map(|t| t.ordinal).collect();
        assert_eq!(order, vec![0, 1, 2]);
        let panes: Vec<String> = snap.tabs.iter().map(|t| t.pane_tree.clone()).collect();
        assert_eq!(Tab::from_row(&snap.tabs[1]).center.pane_ids(), vec![1, 2]);
        assert_eq!(Tab::from_row(&snap.tabs[0]).center.pane_ids(), vec![3]);
        assert_eq!(panes.len(), 3);
        assert_eq!(snap.groups[0].active_tab, 1);
    }

    #[test]
    fn break_pane_to_tab_keeps_the_pane_id() {
        let mut s = rearrange_session();
        seed_pane_hints(&mut s.worktrees[0].tabs[0], 2);
        assert!(s.break_pane_to_tab(2));
        assert_eq!(tab_panes(&s), vec![vec![1], vec![2], vec![3], vec![4]]);
        assert_eq!(s.worktrees[0].active_tab, 1);
        assert_eq!(s.worktrees[0].tabs[1].focused_pane, 2);
        assert_eq!(
            s.worktrees[0].tabs[1].pane_cwds.get(&2).map(String::as_str),
            Some("/tmp/app/sub")
        );
        assert_eq!(
            s.worktrees[0].tabs[1]
                .pane_cmds
                .get(&2)
                .and_then(|cmd| cmd.cwd.as_deref()),
            Some("/tmp/app/sub")
        );
        assert_eq!(
            s.worktrees[0].tabs[1]
                .pane_sessions
                .get(&2)
                .map(|session| session.session.as_str()),
            Some("session-2")
        );
        assert_eq!(
            s.worktrees[0].tabs[1]
                .pane_scrollback
                .get(&2)
                .map(String::as_str),
            Some("scrollback-2")
        );
        assert!(s.worktrees[0].tabs[0].pane_cwds.is_empty());
        // A tab's only pane cannot be broken out.
        assert!(!s.break_pane_to_tab(2));
    }

    #[test]
    fn move_pane_to_adjacent_tab_keeps_the_pane_id() {
        let mut s = rearrange_session();
        seed_pane_hints(&mut s.worktrees[0].tabs[0], 2);
        assert!(
            !s.move_pane_to_adjacent_tab(2, false),
            "no tab before the first"
        );
        assert!(s.move_pane_to_adjacent_tab(2, true));
        assert_eq!(tab_panes(&s), vec![vec![1], vec![3, 2], vec![4]]);
        assert_eq!(s.worktrees[0].active_tab, 1);
        assert_eq!(s.worktrees[0].tabs[1].focused_pane, 2);
        assert_eq!(
            s.worktrees[0].tabs[1].pane_cwds.get(&2).map(String::as_str),
            Some("/tmp/app/sub")
        );
        assert_eq!(
            s.worktrees[0].tabs[1]
                .pane_cmds
                .get(&2)
                .and_then(|cmd| cmd.cwd.as_deref()),
            Some("/tmp/app/sub")
        );
        assert_eq!(
            s.worktrees[0].tabs[1]
                .pane_sessions
                .get(&2)
                .map(|session| session.session.as_str()),
            Some("session-2")
        );
        assert_eq!(
            s.worktrees[0].tabs[1]
                .pane_scrollback
                .get(&2)
                .map(String::as_str),
            Some("scrollback-2")
        );
        // Moving back left leaves tab 1 with its original pane.
        assert!(s.move_pane_to_adjacent_tab(2, false));
        assert_eq!(tab_panes(&s), vec![vec![1, 2], vec![3], vec![4]]);
        // A tab's last pane stays put.
        assert!(!s.move_pane_to_adjacent_tab(4, false));
    }

    fn seed_pane_hints(tab: &mut Tab, pane: u32) {
        tab.pane_cwds.insert(pane, "/tmp/app/sub".into());
        tab.pane_cmds.insert(
            pane,
            PaneCmd {
                argv: vec!["editor".into()],
                cwd: Some("/tmp/app/sub".into()),
            },
        );
        tab.pane_sessions.insert(
            pane,
            ProviderSession {
                provider: "test".into(),
                id: "sandbox".into(),
                session: format!("session-{pane}"),
            },
        );
        tab.pane_scrollback
            .insert(pane, format!("scrollback-{pane}"));
    }
}
