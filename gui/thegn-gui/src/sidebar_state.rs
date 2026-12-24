//! What the sidebar knows beyond the daemon's worktree list, and the pure
//! decisions made on it.
//!
//! The TUI's sidebar rows carry an activity dot, an attention tier, dirty /
//! ahead / behind badges, a PR and a CI glyph, a pin and a folder. None of
//! that is in `worktrees.list`. It is the **proposed `sidebar` view topic**
//! ([`SidebarDetail`], advertised as the `sidebar.v1` feature): one body, whole,
//! replacing the previous one, like every other topic. Against a daemon that
//! does not publish it the rows draw what the roster alone says and the
//! sidebar says so ("not available on this daemon") instead of faking it.
//!
//! This module also holds the decisions the sidebar makes on its rows, as pure
//! functions with their own tests: which row chips fit a width
//! ([`fit_chips`]), where a dragged or stepped worktree lands ([`plan_drop`],
//! [`plan_step`]), and whether a row survives the filter ([`matches_filter`]).

use serde::{Deserialize, Serialize};

use crate::model::{RowKey, RowKind, SidebarRow};

/// The digit hint (1..=9) for each sidebar row: worktree rows numbered in order, repo rows
/// numbered in order, everything else `None`. Matches `summon_worktree` / `summon_project`.
pub fn summon_digits(rows: &[SidebarRow]) -> Vec<Option<u8>> {
    let (mut worktree, mut repo) = (0usize, 0usize);
    rows.iter()
        .map(|row| match &row.key {
            RowKey::Worktree(_) => {
                worktree += 1;
                (worktree <= 9).then_some(worktree as u8)
            }
            RowKey::Repo(_) => {
                repo += 1;
                (repo <= 9).then_some(repo as u8)
            }
            _ => None,
        })
        .collect()
}

/// How urgently a worktree wants the user, most urgent first (`Ord`): the
/// TUI's attention tiers. Ascending order puts the most urgent first.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    /// Something is stopped waiting on the user.
    Blocked,
    /// Something failed and needs a decision.
    Failure,
    /// Work finished and awaits a look.
    Waiting,
    /// A one-keystroke win (a green, approved PR).
    Ready,
    /// In progress; nothing to do.
    Working,
    /// Nothing to report (also any tier a newer daemon invents).
    #[default]
    #[serde(other)]
    Idle,
}

impl Tier {
    /// The tier an agent-activity word implies (`working`, `blocked`, `done`).
    pub fn from_activity(word: &str) -> Self {
        match word {
            "blocked" => Self::Blocked,
            "working" => Self::Working,
            "done" => Self::Waiting,
            _ => Self::Idle,
        }
    }

    /// Whether the tier asks for the user (blocked, failed or finished).
    pub fn needs_user(self) -> bool {
        self <= Self::Waiting
    }

    /// The more urgent of two tiers.
    pub fn or_more_urgent(self, other: Self) -> Self {
        self.min(other)
    }

    /// A word for tooltips and the context menu.
    pub fn word(self) -> &'static str {
        match self {
            Self::Blocked => "blocked on you",
            Self::Failure => "failed",
            Self::Waiting => "finished",
            Self::Ready => "ready",
            Self::Working => "working",
            Self::Idle => "idle",
        }
    }
}

/// A pull request's state, as the badge colours it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrState {
    /// Open, not ready.
    Draft,
    /// Merged.
    Merged,
    /// Closed without merging.
    Closed,
    /// Open and ready for review (also any state a newer daemon invents).
    #[default]
    #[serde(other)]
    Open,
}

/// A worktree's pull request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct PrBadge {
    /// PR number.
    pub number: u64,
    /// Its state.
    pub state: PrState,
}

/// The latest CI result of a worktree's branch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiState {
    /// Failed.
    Fail,
    /// Running.
    Running,
    /// Queued.
    Pending,
    /// Passed (also any result a newer daemon invents).
    #[default]
    #[serde(other)]
    Pass,
}

/// What the daemon says about one worktree beyond its registration.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorktreeDetail {
    /// Which worktree (its path, as `worktrees.list` gives it).
    pub path: String,
    /// Changed files.
    pub dirty: u32,
    /// Commits ahead of its upstream.
    pub ahead: u32,
    /// Commits behind it.
    pub behind: u32,
    /// Its pull request, if any.
    pub pr: Option<PrBadge>,
    /// Its latest CI result, if any.
    pub ci: Option<CiState>,
    /// The daemon's attention tier for it.
    pub tier: Tier,
    /// Pinned to the top of its project.
    pub pinned: bool,
    /// The folder it is filed in.
    pub folder: Option<String>,
}

/// A repo-local sidebar folder.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FolderInfo {
    /// The project it belongs to.
    pub repo_root: String,
    /// Its name.
    pub name: String,
}

/// The proposed `sidebar` topic's body.
///
/// `worktrees` lists the worktrees in the user's **manual order** (per project,
/// the order of appearance); `folders` likewise. A worktree that is not listed
/// is drawn after the listed ones, by branch.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SidebarDetail {
    /// Per-worktree facts, in manual order.
    pub worktrees: Vec<WorktreeDetail>,
    /// Folders, in manual order.
    pub folders: Vec<FolderInfo>,
    /// Names of the configured worktree templates.
    pub templates: Vec<String>,
}

impl SidebarDetail {
    /// The detail of the worktree at `path`.
    pub fn get(&self, path: &str) -> Option<&WorktreeDetail> {
        self.worktrees.iter().find(|w| w.path == path)
    }

    /// The configured template names.
    pub fn template_names(&self) -> &[String] {
        &self.templates
    }
}

// ---- chips ------------------------------------------------------------------

/// A badge on the right of a worktree row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChipKind {
    /// Live sessions in the worktree.
    Live,
    /// Ahead / behind its upstream.
    Sync,
    /// Uncommitted changes.
    Dirty,
    /// The pull request.
    Pr,
    /// The CI result.
    Ci,
}

impl ChipKind {
    /// Most important first: when the row is narrow the chips at the end go
    /// first (the TUI drops CI, then the PR, then dirty, then the commits).
    pub const BY_PRIORITY: [ChipKind; 5] = [
        ChipKind::Live,
        ChipKind::Sync,
        ChipKind::Dirty,
        ChipKind::Pr,
        ChipKind::Ci,
    ];
}

/// Which of `chips` (`(kind, width)`, in display order) fit in `avail`, with
/// `gap` between neighbours. The lowest-priority chips go first, and once one
/// does not fit, nothing less important is shown either: a row never keeps a
/// CI glyph while it hides the PR beside it. The result is in display order.
pub fn fit_chips(chips: &[(ChipKind, f32)], avail: f32, gap: f32) -> Vec<ChipKind> {
    let mut kept: Vec<ChipKind> = Vec::new();
    let mut used = 0.0f32;
    for kind in ChipKind::BY_PRIORITY {
        let Some((_, w)) = chips.iter().find(|(k, _)| *k == kind) else {
            continue;
        };
        let next = used + w + if kept.is_empty() { 0.0 } else { gap };
        if next > avail {
            break;
        }
        used = next;
        kept.push(kind);
    }
    chips
        .iter()
        .map(|(k, _)| *k)
        .filter(|k| kept.contains(k))
        .collect()
}

/// The worktree `attention-next` goes to when no pane has rung: worktrees that
/// need the user, most urgent tier first and in sidebar order within a tier,
/// the next one after `from` (wrapping). `None` when none needs the user, or
/// the only one is where the user already is.
pub fn next_attention(rows: &[SidebarRow], from: Option<&str>) -> Option<String> {
    let mut cand: Vec<(Tier, usize, &str)> = rows
        .iter()
        .enumerate()
        .filter_map(|(i, r)| match &r.kind {
            RowKind::Worktree { path, badges, .. } if badges.tier.needs_user() => {
                Some((badges.tier, i, path.as_str()))
            }
            _ => None,
        })
        .collect();
    cand.sort();
    let at = from.and_then(|f| cand.iter().position(|(_, _, p)| *p == f));
    let next = at.map_or(0, |i| (i + 1) % cand.len().max(1));
    let (_, _, pick) = cand.get(next)?;
    (Some(*pick) != from).then(|| (*pick).to_string())
}

/// The text of a sync chip: `↑2↓1`, `↑2`, `↓1`.
pub fn sync_label(ahead: u32, behind: u32) -> String {
    match (ahead, behind) {
        (0, 0) => String::new(),
        (a, 0) => format!("↑{a}"),
        (0, b) => format!("↓{b}"),
        (a, b) => format!("↑{a}↓{b}"),
    }
}

// ---- filter -----------------------------------------------------------------

/// Whether `haystack` contains every whitespace-separated term of `filter`
/// (case-insensitive). An empty filter matches everything.
pub fn matches_filter(filter: &str, haystack: &str) -> bool {
    let hay = haystack.to_lowercase();
    filter
        .split_whitespace()
        .all(|t| hay.contains(&t.to_lowercase()))
}

// ---- reordering ---------------------------------------------------------------

/// Where a worktree should land, as the request the daemon gets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MovePlan {
    /// The worktree to move.
    pub path: String,
    /// Its project.
    pub repo_root: String,
    /// Land before this worktree; `None` lands at the end of the run.
    pub before: Option<String>,
    /// The run to land in: a folder's name, or `None` for the loose list.
    pub folder: Option<String>,
}

/// Why a move is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The row is not a worktree (or there is no such row).
    NotMovable,
    /// `home` is anchored at the top of its project and never moves.
    Home,
    /// Nothing lands above `home`.
    AboveHome,
    /// Dragging across projects is refused.
    OtherProject,
    /// It would not change anything.
    NoChange,
}

impl Refusal {
    /// The status-line sentence.
    pub fn why(self) -> &'static str {
        match self {
            Self::NotMovable => "only worktrees can be reordered",
            Self::Home => "home stays at the top of its project",
            Self::AboveHome => "nothing goes above home",
            Self::OtherProject => "a worktree stays in its own project",
            Self::NoChange => "already there",
        }
    }
}

fn is_home(branch: &str) -> bool {
    branch == "main" || branch == "master"
}

/// The project row `i` belongs to: the nearest repo header above it.
fn repo_of(rows: &[SidebarRow], i: usize) -> Option<&str> {
    rows.get(..=i)?.iter().rev().find_map(|r| match &r.key {
        RowKey::Repo(root) => Some(root.as_str()),
        _ => None,
    })
}

/// A worktree row's facts.
fn worktree_at(rows: &[SidebarRow], i: usize) -> Option<(&str, &str, Option<&str>)> {
    match &rows.get(i)?.kind {
        RowKind::Worktree {
            path,
            branch,
            folder,
            ..
        } => Some((path.as_str(), branch.as_str(), folder.as_deref())),
        _ => None,
    }
}

/// Where the worktree on row `from` lands when dropped on row `to` (the row
/// dropped on moves aside). Dropping on a folder header files it at the end of
/// that folder; on its project header it leaves its folder for the end of the
/// loose list.
pub fn plan_drop(rows: &[SidebarRow], from: usize, to: usize) -> Result<MovePlan, Refusal> {
    let (path, branch, _) = worktree_at(rows, from).ok_or(Refusal::NotMovable)?;
    if is_home(branch) {
        return Err(Refusal::Home);
    }
    let repo = repo_of(rows, from).ok_or(Refusal::NotMovable)?;
    if repo_of(rows, to) != Some(repo) {
        return Err(Refusal::OtherProject);
    }
    let plan = |before: Option<&str>, folder: Option<&str>| MovePlan {
        path: path.to_string(),
        repo_root: repo.to_string(),
        before: before.map(str::to_string),
        folder: folder.map(str::to_string),
    };
    match &rows.get(to).ok_or(Refusal::NotMovable)?.kind {
        RowKind::Worktree {
            path: target,
            branch: tb,
            folder,
            ..
        } => {
            if target == path {
                return Err(Refusal::NoChange);
            }
            if is_home(tb) {
                return Err(Refusal::AboveHome);
            }
            Ok(plan(Some(target), folder.as_deref()))
        }
        RowKind::Folder { name, .. } => Ok(plan(None, Some(name))),
        RowKind::Repo { .. } => Ok(plan(None, None)),
        RowKind::Session { .. } | RowKind::Other { .. } => Err(Refusal::NotMovable),
    }
}

/// One run of a project's worktrees: the loose list (`None`) or a folder.
struct Run {
    folder: Option<String>,
    collapsed: bool,
    paths: Vec<String>,
}

/// The runs of project `repo` as the rows show them. `home` is not in the
/// loose run: it is anchored.
fn runs_of(rows: &[SidebarRow], repo: &str) -> Vec<Run> {
    let mut runs = vec![Run {
        folder: None,
        collapsed: false,
        paths: Vec::new(),
    }];
    let mut inside = false;
    for r in rows {
        match (&r.key, &r.kind) {
            (RowKey::Repo(root), _) => inside = root == repo,
            (
                _,
                RowKind::Folder {
                    name,
                    collapsed,
                    repo_root,
                    ..
                },
            ) if inside && repo_root == repo => {
                runs.push(Run {
                    folder: Some(name.clone()),
                    collapsed: *collapsed,
                    paths: Vec::new(),
                });
            }
            (
                _,
                RowKind::Worktree {
                    path,
                    branch,
                    folder,
                    ..
                },
            ) if inside && !is_home(branch) => {
                let at = runs
                    .iter()
                    .rposition(|run| run.folder.as_deref() == folder.as_deref())
                    .unwrap_or(0);
                if let Some(run) = runs.get_mut(at) {
                    run.paths.push(path.clone());
                }
            }
            _ => {}
        }
    }
    runs
}

/// Where the worktree on row `from` lands when moved one step `up` or down
/// (Ctrl+Alt+↑↓). Past the end of a run it crosses into the neighbouring one,
/// leaving or joining a folder as it goes; a collapsed folder is stepped over.
pub fn plan_step(rows: &[SidebarRow], from: usize, up: bool) -> Result<MovePlan, Refusal> {
    let (path, branch, _) = worktree_at(rows, from).ok_or(Refusal::NotMovable)?;
    if is_home(branch) {
        return Err(Refusal::Home);
    }
    let repo = repo_of(rows, from).ok_or(Refusal::NotMovable)?;
    let runs = runs_of(rows, repo);
    let (ri, pi) = runs
        .iter()
        .enumerate()
        .find_map(|(ri, run)| run.paths.iter().position(|p| p == path).map(|pi| (ri, pi)))
        .ok_or(Refusal::NotMovable)?;
    let plan = |before: Option<&str>, folder: Option<&str>| MovePlan {
        path: path.to_string(),
        repo_root: repo.to_string(),
        before: before.map(str::to_string),
        folder: folder.map(str::to_string),
    };
    let run = &runs[ri];
    if up {
        if pi > 0 {
            return Ok(plan(Some(&run.paths[pi - 1]), run.folder.as_deref()));
        }
        // Crossing to the end of the previous run that is open.
        return match runs[..ri].iter().rev().find(|r| !r.collapsed) {
            Some(prev) => Ok(plan(None, prev.folder.as_deref())),
            None if ri == 0 => Err(Refusal::AboveHome),
            None => Err(Refusal::NoChange),
        };
    }
    if pi + 1 < run.paths.len() {
        // After the next sibling = before the one that follows it.
        return Ok(plan(
            run.paths.get(pi + 2).map(String::as_str),
            run.folder.as_deref(),
        ));
    }
    match runs[ri + 1..].iter().find(|r| !r.collapsed) {
        Some(next) => Ok(plan(
            next.paths.first().map(String::as_str),
            next.folder.as_deref(),
        )),
        None => Err(Refusal::NoChange),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Badges, RowKind};

    fn repo(root: &str) -> SidebarRow {
        SidebarRow {
            key: RowKey::Repo(root.into()),
            kind: RowKind::Repo {
                name: root.into(),
                worktrees: 0,
                collapsed: false,
            },
            depth: 0,
        }
    }

    fn wt(root: &str, name: &str, branch: &str, folder: Option<&str>) -> SidebarRow {
        let path = format!("{root}/{name}");
        SidebarRow {
            key: RowKey::Worktree(path.clone()),
            kind: RowKind::Worktree {
                path,
                branch: branch.into(),
                live: 0,
                repo_root: root.into(),
                folder: folder.map(String::from),
                badges: Badges::default(),
            },
            depth: if folder.is_some() { 2 } else { 1 },
        }
    }

    #[test]
    fn summon_digits_numbers_worktrees_and_repos() {
        let rows = vec![
            repo("/a"),
            wt("/a", "x", "x", None),
            wt("/a", "y", "y", None),
            SidebarRow {
                key: RowKey::Session("s".into()),
                kind: RowKind::Session {
                    id: "s".into(),
                    label: "shell".into(),
                    state: crate::model::SessionState::Live,
                    worktree: None,
                },
                depth: 1,
            },
            repo("/b"),
            wt("/b", "z", "z", None),
        ];
        assert_eq!(
            summon_digits(&rows),
            vec![Some(1), Some(1), Some(2), None, Some(2), Some(3)]
        );
    }

    #[test]
    fn summon_digits_stop_after_nine_worktrees() {
        let mut rows = vec![repo("/a")];
        rows.extend((1..=10).map(|n| wt("/a", &format!("wt-{n}"), "branch", None)));
        let digits = summon_digits(&rows);
        assert_eq!(digits[1..10], (1..=9).map(Some).collect::<Vec<_>>());
        assert_eq!(digits[10], None);
    }

    fn folder(root: &str, name: &str, collapsed: bool) -> SidebarRow {
        SidebarRow {
            key: RowKey::Folder(root.into(), name.into()),
            kind: RowKind::Folder {
                name: name.into(),
                repo_root: root.into(),
                count: 0,
                collapsed,
            },
            depth: 1,
        }
    }

    /// `/a`: home, loose x y z, folder `wip` holding p q; `/b`: home, w.
    fn tree() -> Vec<SidebarRow> {
        vec![
            repo("/a"),
            wt("/a", "home", "main", None),
            wt("/a", "x", "x", None),
            wt("/a", "y", "y", None),
            wt("/a", "z", "z", None),
            folder("/a", "wip", false),
            wt("/a", "p", "p", Some("wip")),
            wt("/a", "q", "q", Some("wip")),
            repo("/b"),
            wt("/b", "home", "main", None),
            wt("/b", "w", "w", None),
        ]
    }

    fn dropped(
        from: usize,
        to: usize,
    ) -> Result<(String, Option<String>, Option<String>), Refusal> {
        plan_drop(&tree(), from, to).map(|p| (p.path, p.before, p.folder))
    }

    #[test]
    fn dropping_on_a_row_takes_its_place_and_its_folder() {
        assert_eq!(
            dropped(4, 2),
            Ok(("/a/z".into(), Some("/a/x".into()), None))
        );
        // Into a folder, onto a member: joins that folder before the member.
        assert_eq!(
            dropped(2, 7),
            Ok(("/a/x".into(), Some("/a/q".into()), Some("wip".into())))
        );
    }

    #[test]
    fn dropping_on_a_folder_header_files_at_its_end_and_on_the_project_header_unfiles() {
        assert_eq!(dropped(2, 5), Ok(("/a/x".into(), None, Some("wip".into()))));
        assert_eq!(dropped(6, 0), Ok(("/a/p".into(), None, None)));
    }

    #[test]
    fn home_is_anchored_projects_are_not_crossed_and_no_op_drops_are_refused() {
        assert_eq!(dropped(1, 3), Err(Refusal::Home));
        assert_eq!(dropped(3, 1), Err(Refusal::AboveHome));
        assert_eq!(dropped(3, 10), Err(Refusal::OtherProject));
        assert_eq!(dropped(3, 3), Err(Refusal::NoChange));
        assert_eq!(
            dropped(0, 3),
            Err(Refusal::NotMovable),
            "a project header is not a worktree"
        );
        assert_eq!(
            dropped(3, 99),
            Err(Refusal::OtherProject),
            "a row that does not exist is no row of this project"
        );
    }

    fn step(
        from: usize,
        up: bool,
        rows: &[SidebarRow],
    ) -> Result<(Option<String>, Option<String>), Refusal> {
        plan_step(rows, from, up).map(|p| (p.before, p.folder))
    }

    #[test]
    fn stepping_swaps_with_the_neighbour_inside_a_run() {
        let rows = tree();
        // y up: before x.
        assert_eq!(step(3, true, &rows), Ok((Some("/a/x".into()), None)));
        // x down: after y = before z.
        assert_eq!(step(2, false, &rows), Ok((Some("/a/z".into()), None)));
        // y down: after z = the end of the run.
        assert_eq!(step(3, false, &rows), Ok((None, None)));
    }

    #[test]
    fn stepping_past_a_run_crosses_into_the_neighbour_and_leaves_or_joins_its_folder() {
        let rows = tree();
        // z down: joins the first folder at its start.
        assert_eq!(
            step(4, false, &rows),
            Ok((Some("/a/p".into()), Some("wip".into())))
        );
        // p up (top of the folder): leaves to the end of the loose list.
        assert_eq!(step(6, true, &rows), Ok((None, None)));
        // q down at the last run's bottom, and x up at the loose top, change nothing.
        assert_eq!(step(7, false, &rows), Err(Refusal::NoChange));
        assert_eq!(step(2, true, &rows), Err(Refusal::AboveHome));
        assert_eq!(step(1, true, &rows), Err(Refusal::Home));
    }

    #[test]
    fn a_collapsed_folder_is_stepped_over() {
        let mut rows = tree();
        rows[5] = folder("/a", "wip", true);
        // Collapsed folders hide their members; z has nowhere to go.
        rows.truncate(6);
        assert_eq!(step(4, false, &rows), Err(Refusal::NoChange));
    }

    #[test]
    fn chips_drop_from_the_least_important_end_and_never_skip_one() {
        let chips = [
            (ChipKind::Live, 20.0),
            (ChipKind::Sync, 30.0),
            (ChipKind::Dirty, 10.0),
            (ChipKind::Pr, 40.0),
            (ChipKind::Ci, 10.0),
        ];
        let all = fit_chips(&chips, 1000.0, 4.0);
        assert_eq!(all.len(), 5);
        // 20 + 4 + 30 + 4 + 10 = 68 fits; the PR (44 more) does not, and the
        // cheap CI chip behind it must not sneak in.
        assert_eq!(
            fit_chips(&chips, 70.0, 4.0),
            vec![ChipKind::Live, ChipKind::Sync, ChipKind::Dirty]
        );
        assert_eq!(fit_chips(&chips, 19.0, 4.0), Vec::<ChipKind>::new());
        // Display order is kept even though priority order differs.
        let reordered = [(ChipKind::Dirty, 10.0), (ChipKind::Live, 10.0)];
        assert_eq!(
            fit_chips(&reordered, 100.0, 4.0),
            vec![ChipKind::Dirty, ChipKind::Live]
        );
    }

    fn with_tier(mut row: SidebarRow, t: Tier) -> SidebarRow {
        if let RowKind::Worktree { badges, .. } = &mut row.kind {
            badges.tier = t;
        }
        row
    }

    #[test]
    fn attention_goes_to_the_most_urgent_worktree_first_and_then_cycles() {
        let rows = vec![
            repo("/a"),
            with_tier(wt("/a", "home", "main", None), Tier::Waiting),
            with_tier(wt("/a", "x", "x", None), Tier::Working),
            with_tier(wt("/a", "y", "y", None), Tier::Failure),
            with_tier(wt("/a", "z", "z", None), Tier::Blocked),
        ];
        // Blocked, failure, waiting: urgency first, sidebar order within a tier.
        assert_eq!(next_attention(&rows, None).as_deref(), Some("/a/z"));
        assert_eq!(next_attention(&rows, Some("/a/z")).as_deref(), Some("/a/y"));
        assert_eq!(
            next_attention(&rows, Some("/a/y")).as_deref(),
            Some("/a/home")
        );
        assert_eq!(
            next_attention(&rows, Some("/a/home")).as_deref(),
            Some("/a/z"),
            "wraps"
        );
        // From a worktree that does not need anything: the most urgent.
        assert_eq!(next_attention(&rows, Some("/a/x")).as_deref(), Some("/a/z"));
        // Nothing needs the user, or only where they already are.
        let calm = vec![
            repo("/a"),
            with_tier(wt("/a", "x", "x", None), Tier::Working),
        ];
        assert_eq!(next_attention(&calm, None), None);
        let one = vec![
            repo("/a"),
            with_tier(wt("/a", "x", "x", None), Tier::Blocked),
        ];
        assert_eq!(next_attention(&one, Some("/a/x")), None);
        assert_eq!(next_attention(&one, None).as_deref(), Some("/a/x"));
    }

    #[test]
    fn the_filter_needs_every_term_anywhere_in_the_text() {
        assert!(matches_filter("", "anything"));
        assert!(matches_filter("MERRY str", "thegn tg/merry-stream"));
        assert!(!matches_filter("merry river", "thegn tg/merry-stream"));
        assert!(matches_filter("  ", "x"));
    }

    #[test]
    fn tiers_rank_blocked_first_and_unknown_words_are_idle() {
        assert!(
            Tier::Blocked < Tier::Failure
                && Tier::Failure < Tier::Waiting
                && Tier::Waiting < Tier::Working
        );
        assert_eq!(Tier::from_activity("blocked"), Tier::Blocked);
        assert_eq!(Tier::from_activity("done"), Tier::Waiting);
        assert_eq!(Tier::from_activity("idle"), Tier::Idle);
        assert_eq!(Tier::Working.or_more_urgent(Tier::Waiting), Tier::Waiting);
        assert!(Tier::Waiting.needs_user() && !Tier::Working.needs_user());
        let t: Tier = serde_json::from_str("\"from_the_future\"").unwrap();
        assert_eq!(
            t,
            Tier::Idle,
            "a tier a newer daemon invents is idle, not an error"
        );
    }

    #[test]
    fn the_topic_body_reads_with_missing_and_unknown_fields() {
        let d: SidebarDetail = serde_json::from_str(
            r#"{"worktrees":[{"path":"/a/x","dirty":3,"pr":{"number":7,"state":"merged"},"ci":"running","extra":1}],"folders":[{"repo_root":"/a","name":"wip"}]}"#,
        )
        .unwrap();
        let w = d.get("/a/x").unwrap();
        assert_eq!((w.dirty, w.ahead, w.ci), (3, 0, Some(CiState::Running)));
        assert_eq!(
            w.pr,
            Some(PrBadge {
                number: 7,
                state: PrState::Merged
            })
        );
        assert!(d.templates.is_empty());
        assert_eq!(sync_label(2, 1), "↑2↓1");
        assert_eq!(sync_label(0, 3), "↓3");
        assert_eq!(sync_label(0, 0), "");
    }
}
