//! The sidebar model: worktrees grouped by repo, each with its sessions,
//! built as a pure function of the `worktrees.list` / `sessions.list` DTOs.

use std::collections::{BTreeMap, HashMap, HashSet};

use thegn_client::SessionInfo;
use thegn_proto::control_dto::WorktreeInfo;

use crate::sidebar_state::{CiState, PrBadge, SidebarDetail, Tier, matches_filter};

/// Stable identity of a sidebar row (selection survives a re-list).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RowKey {
    /// A repo header, by repo root.
    Repo(String),
    /// A worktree, by path.
    Worktree(String),
    /// A session, by id.
    Session(String),
    /// A folder, by project root and name.
    Folder(String, String),
    /// The header of sessions that belong to no listed worktree.
    Other,
}

/// The key a folder's collapsed state is kept under (alongside the repo
/// roots in the same set): the unit separator cannot occur in a path.
pub fn folder_key(root: &str, name: &str) -> String {
    format!("{root}\u{1f}{name}")
}

/// What a session row shows as its marker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionState {
    /// Running, nothing more known.
    Live,
    /// Running and producing (agent `working`).
    Active,
    /// Waiting on the user (agent `blocked`).
    Waiting,
    /// Finished (agent `done` or idle).
    Done,
    /// The process exited.
    Exited,
}

/// What a worktree row shows beyond its branch: the daemon's `sidebar` detail
/// merged with what the roster implies.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Badges {
    /// The most urgent of the daemon's tier and the sessions' activity.
    pub tier: Tier,
    /// Changed files.
    pub dirty: u32,
    /// Commits ahead of upstream.
    pub ahead: u32,
    /// Commits behind it.
    pub behind: u32,
    /// The pull request.
    pub pr: Option<PrBadge>,
    /// The CI result.
    pub ci: Option<CiState>,
    /// Pinned to the top of the project.
    pub pinned: bool,
}

/// One sidebar row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowKind {
    /// Repo header: display name, worktree count.
    Repo {
        /// Repo directory name.
        name: String,
        /// Worktrees under it.
        worktrees: usize,
        /// Collapsed (its worktrees are hidden).
        collapsed: bool,
    },
    /// A worktree.
    Worktree {
        /// Absolute path.
        path: String,
        /// Branch name.
        branch: String,
        /// Live sessions in it.
        live: usize,
        /// Its project's root.
        repo_root: String,
        /// The folder it is filed in.
        folder: Option<String>,
        /// Activity, git and review facts.
        badges: Badges,
    },
    /// A repo-local folder of worktrees.
    Folder {
        /// Its name.
        name: String,
        /// Its project's root.
        repo_root: String,
        /// Worktrees shown in it.
        count: usize,
        /// Collapsed (its worktrees are hidden).
        collapsed: bool,
    },
    /// A session.
    Session {
        /// Session id.
        id: String,
        /// Display label.
        label: String,
        /// Marker.
        state: SessionState,
        /// Owning worktree path, if any.
        worktree: Option<String>,
    },
    /// "Other sessions" header.
    Other {
        /// How many.
        count: usize,
    },
}

/// A row: identity, content and indent depth.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidebarRow {
    /// Identity.
    pub key: RowKey,
    /// Content.
    pub kind: RowKind,
    /// Indent level (0 headers, 1 worktrees and folders, 2 their sessions and
    /// filed worktrees, 3 filed worktrees' sessions).
    pub depth: u8,
}

/// The repo directory name for a repo root.
pub fn repo_name(root: &str) -> &str {
    root.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(root)
}

/// A session's display label: program (basename) and a short id.
pub fn session_label(s: &SessionInfo) -> String {
    let short: String = s.id.chars().take(10).collect();
    format!("{} · {short}", display_program(&s.program))
}

/// Shell words that are never a program name (an inline `sh -c '<script>'`
/// can make a daemon heuristic report one).
const SHELL_WORDS: &[&str] = &[
    "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac",
    "in", "function", "select", "time", "exec", "eval", "export", "set", "true", "false",
];

/// The program name to display: the basename, or `sh` when it is empty, a
/// shell keyword, or not a plausible command name (`[A-Za-z0-9._+-]` only).
pub fn display_program(program: &str) -> &str {
    let base = program.trim().rsplit('/').next().unwrap_or("").trim();
    let plausible = !base.is_empty()
        && base
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'))
        && !SHELL_WORDS.contains(&base);
    if plausible { base } else { "sh" }
}

fn state_of(s: &SessionInfo, activity: &HashMap<String, String>) -> SessionState {
    if s.exited_at_ms.is_some() {
        return SessionState::Exited;
    }
    match activity.get(&s.id).map(String::as_str) {
        Some("working") => SessionState::Active,
        Some("blocked") => SessionState::Waiting,
        Some("done") | Some("idle") => SessionState::Done,
        _ => SessionState::Live,
    }
}

/// The worktree a session belongs to: its `worktree` hint when listed, else
/// the longest listed worktree path its cwd is inside.
pub fn owner<'a>(s: &SessionInfo, paths: &[&'a str]) -> Option<&'a str> {
    if let Some(w) = s.worktree.as_deref()
        && let Some(p) = paths.iter().find(|p| **p == w)
    {
        return Some(p);
    }
    let cwd = s.cwd.as_deref()?;
    paths
        .iter()
        .filter(|p| {
            cwd == **p
                || cwd
                    .strip_prefix(**p)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
        .max_by_key(|p| p.len())
        .copied()
}

/// How the rows are built beyond the two lists.
#[derive(Clone, Copy)]
pub struct SidebarOpts<'a> {
    /// Collapsed repos (by root) and folders (by [`folder_key`]).
    pub collapsed: &'a HashSet<String>,
    /// The daemon's `sidebar` topic, when it publishes one.
    pub detail: Option<&'a SidebarDetail>,
    /// The filter-as-you-type text; empty shows everything.
    pub filter: &'a str,
    /// Worktree paths this seat pinned (its client settings).
    pub pins: &'a [String],
}

/// [`build_sidebar_with`] without detail or filter.
pub fn build_sidebar(
    worktrees: &[WorktreeInfo],
    sessions: &[SessionInfo],
    activity: &HashMap<String, String>,
    collapsed: &HashSet<String>,
) -> Vec<SidebarRow> {
    build_sidebar_with(
        worktrees,
        sessions,
        activity,
        SidebarOpts {
            collapsed,
            detail: None,
            filter: "",
            pins: &[],
        },
    )
}

fn is_home(branch: &str) -> bool {
    branch == "main" || branch == "master"
}

/// A worktree about to be placed.
struct Item<'a> {
    w: &'a WorktreeInfo,
    /// Position in the daemon's manual order (unlisted ones sort last).
    order: usize,
    pinned: bool,
    folder: Option<String>,
}

/// Build the rows. Per project: the `main`/`master` worktree first (it is
/// anchored), then pinned ones, then the rest in the daemon's manual order
/// (else by branch), then the project's folders, each with its worktrees; under
/// each worktree its sessions (live first, then by id). Sessions in no listed
/// worktree come last, under "Other". With a filter, only matching worktrees
/// (and the headers above them) remain, and nothing is collapsed.
pub fn build_sidebar_with(
    worktrees: &[WorktreeInfo],
    sessions: &[SessionInfo],
    activity: &HashMap<String, String>,
    opts: SidebarOpts<'_>,
) -> Vec<SidebarRow> {
    let paths: Vec<&str> = worktrees.iter().map(|w| w.path.as_str()).collect();
    let mut by_wt: HashMap<&str, Vec<&SessionInfo>> = HashMap::new();
    let mut orphans = Vec::new();
    for s in sessions {
        match owner(s, &paths) {
            Some(p) => by_wt.entry(p).or_default().push(s),
            None => orphans.push(s),
        }
    }
    let filtering = !opts.filter.trim().is_empty();
    let detail_ix: HashMap<&str, (usize, &crate::sidebar_state::WorktreeDetail)> = opts
        .detail
        .map(|d| {
            d.worktrees
                .iter()
                .enumerate()
                .map(|(i, w)| (w.path.as_str(), (i, w)))
                .collect()
        })
        .unwrap_or_default();
    let mut repos: BTreeMap<(String, String), Vec<&WorktreeInfo>> = BTreeMap::new();
    for w in worktrees {
        repos
            .entry((repo_name(&w.repo_root).to_lowercase(), w.repo_root.clone()))
            .or_default()
            .push(w);
    }
    let session_rows = |list: &mut Vec<&SessionInfo>, out: &mut Vec<SidebarRow>, depth: u8| {
        list.sort_by(|a, b| {
            (a.exited_at_ms.is_some(), &a.id).cmp(&(b.exited_at_ms.is_some(), &b.id))
        });
        for s in list.iter() {
            out.push(SidebarRow {
                key: RowKey::Session(s.id.clone()),
                kind: RowKind::Session {
                    id: s.id.clone(),
                    label: session_label(s),
                    state: state_of(s, activity),
                    worktree: s.worktree.clone(),
                },
                depth,
            });
        }
    };
    let mut out = Vec::new();
    for ((_, root), wts) in repos {
        let project = repo_name(&root).to_string();
        let mut items: Vec<Item<'_>> = wts
            .into_iter()
            .map(|w| {
                let d = detail_ix.get(w.path.as_str());
                Item {
                    w,
                    order: d.map_or(usize::MAX, |(i, _)| *i),
                    pinned: d.is_some_and(|(_, d)| d.pinned) || opts.pins.contains(&w.path),
                    // The anchored worktree is never filed.
                    folder: d
                        .and_then(|(_, d)| d.folder.clone())
                        .filter(|_| !is_home(&w.branch)),
                }
            })
            .collect();
        // A worktree's sessions (all of them, exited too) feed the filter.
        let hay = |it: &Item<'_>, by_wt: &HashMap<&str, Vec<&SessionInfo>>| {
            let mut h = format!(
                "{} {} {}",
                project,
                it.w.branch,
                it.folder.as_deref().unwrap_or("")
            );
            if let Some((_, d)) = detail_ix.get(it.w.path.as_str())
                && let Some(pr) = d.pr
            {
                h.push_str(&format!(" #{}", pr.number));
            }
            for s in by_wt.get(it.w.path.as_str()).into_iter().flatten() {
                h.push(' ');
                h.push_str(&session_label(s));
            }
            h
        };
        if filtering {
            items.retain(|it| matches_filter(opts.filter, &hay(it, &by_wt)));
            if items.is_empty() {
                continue;
            }
        }
        items.sort_by(|a, b| {
            (!is_home(&a.w.branch), !a.pinned, a.order, &a.w.branch).cmp(&(
                !is_home(&b.w.branch),
                !b.pinned,
                b.order,
                &b.w.branch,
            ))
        });
        let is_collapsed = !filtering && opts.collapsed.contains(&root);
        out.push(SidebarRow {
            key: RowKey::Repo(root.clone()),
            kind: RowKind::Repo {
                name: project.clone(),
                worktrees: items.len(),
                collapsed: is_collapsed,
            },
            depth: 0,
        });
        if is_collapsed {
            continue;
        }
        // Folders: the daemon's order, then any a worktree names that it did not list.
        let mut folders: Vec<String> = opts
            .detail
            .map(|d| {
                d.folders
                    .iter()
                    .filter(|f| f.repo_root == root)
                    .map(|f| f.name.clone())
                    .collect()
            })
            .unwrap_or_default();
        let mut extra: Vec<String> = items
            .iter()
            .filter_map(|it| it.folder.clone())
            .filter(|f| !folders.contains(f))
            .collect();
        extra.sort();
        extra.dedup();
        folders.extend(extra);
        let mut emit = |it: &Item<'_>, out: &mut Vec<SidebarRow>, depth: u8| {
            let mut list = by_wt.remove(it.w.path.as_str()).unwrap_or_default();
            let live = list.iter().filter(|s| s.exited_at_ms.is_none()).count();
            let mut badges = detail_ix
                .get(it.w.path.as_str())
                .map(|(_, d)| Badges {
                    tier: d.tier,
                    dirty: d.dirty,
                    ahead: d.ahead,
                    behind: d.behind,
                    pr: d.pr,
                    ci: d.ci,
                    pinned: d.pinned,
                })
                .unwrap_or_default();
            // A seat pin shows even for a worktree the daemon has no detail on.
            badges.pinned = it.pinned;
            for s in list.iter().filter(|s| s.exited_at_ms.is_none()) {
                if let Some(word) = activity.get(&s.id) {
                    badges.tier = badges.tier.or_more_urgent(Tier::from_activity(word));
                }
            }
            out.push(SidebarRow {
                key: RowKey::Worktree(it.w.path.clone()),
                kind: RowKind::Worktree {
                    path: it.w.path.clone(),
                    branch: it.w.branch.clone(),
                    live,
                    repo_root: root.clone(),
                    folder: it.folder.clone(),
                    badges,
                },
                depth,
            });
            session_rows(&mut list, out, depth + 1);
        };
        for it in items.iter().filter(|it| it.folder.is_none()) {
            emit(it, &mut out, 1);
        }
        for name in folders {
            let members: Vec<&Item<'_>> = items
                .iter()
                .filter(|it| it.folder.as_deref() == Some(name.as_str()))
                .collect();
            if filtering && members.is_empty() {
                continue;
            }
            let folded = !filtering && opts.collapsed.contains(&folder_key(&root, &name));
            out.push(SidebarRow {
                key: RowKey::Folder(root.clone(), name.clone()),
                kind: RowKind::Folder {
                    name: name.clone(),
                    repo_root: root.clone(),
                    count: members.len(),
                    collapsed: folded,
                },
                depth: 1,
            });
            if !folded {
                for it in members {
                    emit(it, &mut out, 2);
                }
            }
        }
    }
    orphans.retain(|s| matches_filter(opts.filter, &session_label(s)));
    if !orphans.is_empty() {
        out.push(SidebarRow {
            key: RowKey::Other,
            kind: RowKind::Other {
                count: orphans.len(),
            },
            depth: 0,
        });
        session_rows(&mut orphans, &mut out, 1);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wt(path: &str, branch: &str, root: &str) -> WorktreeInfo {
        WorktreeInfo {
            id: String::new(),
            path: path.into(),
            branch: branch.into(),
            repo_root: root.into(),
            location: String::new(),
            created_at: 0,
        }
    }

    fn sess(id: &str, worktree: Option<&str>, cwd: Option<&str>) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            worktree: worktree.map(String::from),
            cwd: cwd.map(String::from),
            program: "/bin/zsh".into(),
            ..Default::default()
        }
    }

    #[test]
    fn groups_by_repo_and_matches_sessions_by_hint_then_cwd() {
        let wts = vec![
            wt("/r/b/feat", "feat/x", "/r/b"),
            wt("/r/a/main", "main", "/r/a"),
            wt("/r/a/topic", "alpha", "/r/a"),
            wt("/r/b/main", "main", "/r/b"),
        ];
        let mut exited = sess("s3", Some("/r/a/topic"), None);
        exited.exited_at_ms = Some(5);
        let ss = vec![
            sess("s1", Some("/r/a/topic"), None),
            sess("s2", None, Some("/r/b/feat/src/deep")),
            exited,
            sess("s4", None, Some("/elsewhere")),
            sess("s5", None, Some("/r/b/feature-not-a-child")),
        ];
        let mut act = HashMap::new();
        act.insert("s1".to_string(), "blocked".to_string());
        let rows = build_sidebar(&wts, &ss, &act, &HashSet::new());
        let keys: Vec<String> = rows
            .iter()
            .map(|r| match &r.key {
                RowKey::Repo(p) => format!("R {p}"),
                RowKey::Worktree(p) => format!("W {p}"),
                RowKey::Session(s) => format!("S {s}"),
                RowKey::Folder(r, n) => format!("F {r} {n}"),
                RowKey::Other => "O".into(),
            })
            .collect();
        assert_eq!(
            keys,
            vec![
                "R /r/a",
                "W /r/a/main",
                "W /r/a/topic",
                "S s1",
                "S s3",
                "R /r/b",
                "W /r/b/main",
                "W /r/b/feat",
                "S s2",
                "O",
                "S s4",
                "S s5",
            ]
        );
        let s1 = rows
            .iter()
            .find(|r| r.key == RowKey::Session("s1".into()))
            .unwrap();
        assert!(
            matches!(&s1.kind, RowKind::Session { state: SessionState::Waiting, label, .. } if label == "zsh · s1")
        );
        let topic = rows
            .iter()
            .find(|r| r.key == RowKey::Worktree("/r/a/topic".into()))
            .unwrap();
        assert!(matches!(topic.kind, RowKind::Worktree { live: 1, .. }));
        let s3 = rows
            .iter()
            .find(|r| r.key == RowKey::Session("s3".into()))
            .unwrap();
        assert!(matches!(
            s3.kind,
            RowKind::Session {
                state: SessionState::Exited,
                ..
            }
        ));
    }

    #[test]
    fn implausible_program_names_display_as_sh() {
        assert_eq!(display_program("/usr/bin/cargo"), "cargo");
        assert_eq!(display_program("rust-analyzer"), "rust-analyzer");
        assert_eq!(display_program("g++"), "g++");
        assert_eq!(display_program("i=0;"), "sh");
        assert_eq!(display_program("while"), "sh");
        assert_eq!(display_program(""), "sh");
        assert_eq!(display_program("echo hi"), "sh");
    }

    #[test]
    fn collapsed_repos_hide_their_worktrees() {
        let wts = vec![wt("/r/a/main", "main", "/r/a")];
        let collapsed: HashSet<String> = ["/r/a".to_string()].into();
        let rows = build_sidebar(
            &wts,
            &[sess("s", Some("/r/a/main"), None)],
            &HashMap::new(),
            &collapsed,
        );
        assert_eq!(rows.len(), 1);
        assert!(matches!(
            rows[0].kind,
            RowKind::Repo {
                collapsed: true,
                worktrees: 1,
                ..
            }
        ));
    }

    use crate::sidebar_state::{FolderInfo, WorktreeDetail};

    fn detail(path: &str, f: impl FnOnce(&mut WorktreeDetail)) -> WorktreeDetail {
        let mut d = WorktreeDetail {
            path: path.into(),
            ..Default::default()
        };
        f(&mut d);
        d
    }

    fn keys(rows: &[SidebarRow]) -> Vec<String> {
        rows.iter()
            .map(|r| match &r.key {
                RowKey::Repo(p) => format!("R {p}"),
                RowKey::Worktree(p) => format!("W {}", p.rsplit('/').next().unwrap_or(p)),
                RowKey::Session(s) => format!("S {s}"),
                RowKey::Folder(_, n) => format!("F {n}"),
                RowKey::Other => "O".into(),
            })
            .collect()
    }

    fn opts<'a>(
        collapsed: &'a HashSet<String>,
        detail: Option<&'a SidebarDetail>,
        filter: &'a str,
    ) -> SidebarOpts<'a> {
        SidebarOpts {
            collapsed,
            detail,
            filter,
            pins: &[],
        }
    }

    fn project() -> Vec<WorktreeInfo> {
        vec![
            wt("/r/a/home", "main", "/r/a"),
            wt("/r/a/x", "x", "/r/a"),
            wt("/r/a/y", "y", "/r/a"),
            wt("/r/a/z", "z", "/r/a"),
        ]
    }

    #[test]
    fn home_stays_first_pinned_follows_and_the_manual_order_beats_the_branch() {
        let d = SidebarDetail {
            worktrees: vec![
                detail("/r/a/z", |_| {}),
                detail("/r/a/y", |d| d.pinned = true),
                detail("/r/a/x", |_| {}),
            ],
            ..Default::default()
        };
        let none = HashSet::new();
        let rows = build_sidebar_with(&project(), &[], &HashMap::new(), opts(&none, Some(&d), ""));
        // Home, then the pinned y, then the manual order z, x.
        assert_eq!(keys(&rows), ["R /r/a", "W home", "W y", "W z", "W x"]);
        let y = rows
            .iter()
            .find(|r| r.key == RowKey::Worktree("/r/a/y".into()))
            .unwrap();
        assert!(matches!(
            &y.kind,
            RowKind::Worktree {
                badges: Badges { pinned: true, .. },
                ..
            }
        ));
    }

    #[test]
    fn a_seat_pin_sorts_like_a_detail_pin() {
        let none = HashSet::new();
        let pins = ["/r/a/z".to_string()];
        let rows = build_sidebar_with(
            &project(),
            &[],
            &HashMap::new(),
            SidebarOpts {
                pins: &pins,
                ..opts(&none, None, "")
            },
        );
        assert_eq!(keys(&rows), ["R /r/a", "W home", "W z", "W x", "W y"]);
        assert!(matches!(
            &rows[2].kind,
            RowKind::Worktree {
                badges: Badges { pinned: true, .. },
                ..
            }
        ));
    }

    #[test]
    fn folders_follow_the_loose_worktrees_and_hide_their_members_when_collapsed() {
        let d = SidebarDetail {
            worktrees: vec![
                detail("/r/a/y", |d| d.folder = Some("wip".into())),
                detail("/r/a/home", |d| d.folder = Some("wip".into())),
            ],
            folders: vec![
                FolderInfo {
                    repo_root: "/r/a".into(),
                    name: "wip".into(),
                },
                FolderInfo {
                    repo_root: "/r/a".into(),
                    name: "empty".into(),
                },
            ],
            ..Default::default()
        };
        let none = HashSet::new();
        let rows = build_sidebar_with(&project(), &[], &HashMap::new(), opts(&none, Some(&d), ""));
        assert_eq!(
            keys(&rows),
            ["R /r/a", "W home", "W x", "W z", "F wip", "W y", "F empty"],
            "home is never filed"
        );
        let depths: Vec<u8> = rows.iter().map(|r| r.depth).collect();
        assert_eq!(depths, [0, 1, 1, 1, 1, 2, 1]);
        let folded: HashSet<String> = [folder_key("/r/a", "wip")].into();
        let rows = build_sidebar_with(
            &project(),
            &[],
            &HashMap::new(),
            opts(&folded, Some(&d), ""),
        );
        assert_eq!(
            keys(&rows),
            ["R /r/a", "W home", "W x", "W z", "F wip", "F empty"]
        );
        assert!(matches!(
            &rows[4].kind,
            RowKind::Folder {
                count: 1,
                collapsed: true,
                ..
            }
        ));
        // A folder a worktree names but the daemon did not list still shows.
        let d2 = SidebarDetail {
            worktrees: vec![detail("/r/a/x", |d| d.folder = Some("ghost".into()))],
            ..Default::default()
        };
        let rows = build_sidebar_with(&project(), &[], &HashMap::new(), opts(&none, Some(&d2), ""));
        assert!(keys(&rows).contains(&"F ghost".to_string()));
    }

    #[test]
    fn the_tier_is_the_more_urgent_of_the_daemons_and_the_sessions() {
        let d = SidebarDetail {
            worktrees: vec![detail("/r/a/x", |d| d.tier = Tier::Working)],
            ..Default::default()
        };
        let mut act = HashMap::new();
        act.insert("s1".to_string(), "blocked".to_string());
        act.insert("s2".to_string(), "working".to_string());
        let ss = vec![
            sess("s1", Some("/r/a/x"), None),
            sess("s2", Some("/r/a/y"), None),
        ];
        let none = HashSet::new();
        let rows = build_sidebar_with(&project(), &ss, &act, opts(&none, Some(&d), ""));
        let tier = |p: &str| match &rows
            .iter()
            .find(|r| r.key == RowKey::Worktree(p.into()))
            .unwrap()
            .kind
        {
            RowKind::Worktree { badges, .. } => badges.tier,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            tier("/r/a/x"),
            Tier::Blocked,
            "a blocked agent outranks the daemon's working"
        );
        assert_eq!(tier("/r/a/y"), Tier::Working, "the roster alone is enough");
        assert_eq!(tier("/r/a/z"), Tier::Idle);
    }

    #[test]
    fn the_filter_keeps_matching_worktrees_with_their_headers_and_ignores_collapsing() {
        let wts = vec![
            wt("/r/a/main", "main", "/r/a"),
            wt("/r/a/river", "tg/river", "/r/a"),
            wt("/r/b/main", "main", "/r/b"),
        ];
        let ss = vec![sess("s9", Some("/r/b/main"), None)];
        let folded: HashSet<String> = ["/r/a".to_string()].into();
        let rows = build_sidebar_with(&wts, &ss, &HashMap::new(), opts(&folded, None, "river"));
        assert_eq!(
            keys(&rows),
            ["R /r/a", "W river"],
            "the other project has no match and the fold does not hide it"
        );
        // A project name matches all of its worktrees; a session label matches its worktree.
        let rows = build_sidebar_with(&wts, &ss, &HashMap::new(), opts(&HashSet::new(), None, "b"));
        assert_eq!(keys(&rows), ["R /r/b", "W main", "S s9"]);
        let rows = build_sidebar_with(
            &wts,
            &ss,
            &HashMap::new(),
            opts(&HashSet::new(), None, "zsh s9"),
        );
        assert_eq!(keys(&rows), ["R /r/b", "W main", "S s9"]);
        assert!(
            build_sidebar_with(
                &wts,
                &ss,
                &HashMap::new(),
                opts(&HashSet::new(), None, "nothing like it")
            )
            .is_empty()
        );
        // Orphan sessions are filtered too.
        let orphan = vec![
            sess("lost-1", None, Some("/elsewhere")),
            sess("lost-2", None, Some("/elsewhere")),
        ];
        let rows = build_sidebar_with(
            &[],
            &orphan,
            &HashMap::new(),
            opts(&HashSet::new(), None, "lost-2"),
        );
        assert_eq!(keys(&rows), ["O", "S lost-2"]);
    }
}
