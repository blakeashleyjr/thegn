//! The sidebar's derived pipeline **folders**: under each workspace, one
//! `Pipelines` folder holding one folder per pipeline the dispatch roster
//! knows — named from the roster's canonical issue identity — with every
//! worktree that pipeline's roster rows reference inside it. A settled leaf
//! can be omitted later when it has no sidebar target. Unprefixed ids
//! join a matching provider lane only when that key identifies one provider.
//!
//! Pure — a fold over roster rows already in memory. It runs on the hydration
//! thread beside the other roster derivations
//! (`monitor_pipeline::{stage_badges, summary, stage_blocked}`), so it opens no
//! DB, spawns nothing and adds no wake source.
//!
//! **Every roster row participates, whatever its status**. The roster is
//! SQLite state that outlives the sessions and UI process, so the folders
//! survive a restart. The sidebar can hide a settled leaf whose worktree no
//! longer resolves, while unresolved leaves with active or unknown rows stay
//! visible. (A lane with no rows does not exist; the lanes are a view of the
//! roster, never state of their own.)

use thegn_core::issue::AgentDispatch;

/// Stable lexical identity for absolute and relative worktree path spellings.
/// No filesystem lookup is needed, so sidebar rebuilds stay cheap and path
/// aliases containing redundant separators or dot components compare equal.
pub(crate) fn path_identity(path: &str) -> String {
    use std::path::{Component, PathBuf};

    let mut normalized = PathBuf::new();
    for component in std::path::Path::new(path).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if normalized.file_name().is_some() => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized.to_string_lossy().into_owned()
}

/// The last component after lexical normalisation: `/wt/a/` and `/wt/a/.`
/// both name `a`. The borrowed `util::basename` alone would return an empty
/// string for the trailing separator and `.` for the terminal dot component.
fn path_basename(path: &str) -> String {
    thegn_core::util::basename(&path_identity(path)).to_string()
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum LaneId {
    Issue {
        provider: Option<String>,
        key: String,
    },
    Raw(String),
}

/// One derived lane folder: all the roster's rows for one issue (or, absent an
/// issue id, for one worktree).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Lane {
    /// Stable canonical identity — the earliest canonical issue spelling,
    /// else the raw trimmed id or worktree basename. Keys collapse state.
    pub key: String,
    /// The folder's name. The lane is **named from the canonical issue id**
    /// (degrading to the worktree basename when the rows carry none); its
    /// worktrees hang below it as leaves, so the label needs no suffix.
    pub label: String,
    /// True when every roster row of the lane is terminal (merged, done,
    /// failed, abandoned). Lanes with no roster rows are never finished.
    pub finished: bool,
    /// Latest dispatch or exit time across the lane's rows (ms); `0` with no rows.
    pub last_ms: i64,
    /// Every worktree the lane's roster rows reference — rows of **any**
    /// status — deduped by path, oldest reference first.
    pub worktrees: Vec<LaneWorktree>,
}

/// One worktree a lane's roster rows reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaneWorktree {
    /// Full worktree path — the identity the sidebar resolves a jump against.
    pub path: String,
    /// `path`'s basename — what the leaf row shows.
    pub name: String,
    /// The earliest dispatch in this lane referencing the worktree (ms): the
    /// leaf order is the order work arrived in it.
    pub at_ms: i64,
    /// True when every roster row in this lane that names this path is terminal.
    pub settled: bool,
}

/// Fold the roster into the sidebar's lane folders.
///
/// - **Every row participates** — `queued`, `running`, `merged`, `failed`, all
///   of them. The roster is a ledger, not a live-session view, so a lane
///   survives a restart and outlives its last active dispatch.
/// - **Lane key / name**: issue ids use canonical provider and case-insensitive
///   key identity. An unprefixed key joins a prefixed lane only when exactly
///   one provider has that key; ambiguous unprefixed ids stay separate. Invalid
///   ids retain their raw trimmed identity. Blank ids use the worktree basename.
///   A row with neither is skipped — it has no identity to file under.
/// - **Worktrees**: distinct by full path; ordered by the earliest dispatch
///   that references them, tie-broken by name, so the tree never reshuffles
///   frame to frame.
/// - **Lane order**: earliest `dispatched_at_ms` of the lane's rows first
///   (the order work started — the same reading
///   `monitor_pipeline::ordered_rows` uses), tie-broken by key.
#[cfg(test)]
pub(crate) fn lanes(dispatches: &[AgentDispatch]) -> Vec<Lane> {
    lanes_with_persisted_paths(dispatches, &[])
}

/// Fold roster lane names together with the DB's unbounded durable ownership
/// paths. Paths no longer represented in the roster get a stable path-keyed
/// lane, so the worktree stays findable without inventing persisted UI state.
pub(crate) fn lanes_with_persisted_paths(
    dispatches: &[AgentDispatch],
    persisted_paths: &[String],
) -> Vec<Lane> {
    use std::collections::{HashMap, HashSet};

    // A worktree can be referenced by rows in more than one displayed lane.
    // Its unresolved leaf is settled only when every roster row naming the
    // path is terminal, regardless of which lane owns the visible copy.
    let mut settled_by_path: HashMap<String, bool> = HashMap::new();
    for dispatch in dispatches {
        let path = dispatch.worktree_path.trim();
        if path.is_empty() {
            continue;
        }
        settled_by_path
            .entry(path_identity(path))
            .and_modify(|settled| *settled &= dispatch.status.is_terminal())
            .or_insert_with(|| dispatch.status.is_terminal());
    }

    // Count distinct providers per canonical key before assigning unprefixed
    // rows; an unprefixed id cannot choose between multiple providers.
    let mut providers_by_key: HashMap<String, HashSet<String>> = HashMap::new();
    for d in dispatches {
        if let Some(LaneId::Issue {
            provider: Some(provider),
            key,
        }) = lane_identity(d)
        {
            providers_by_key.entry(key).or_default().insert(provider);
        }
    }

    // Group in first-seen order. The final lane sort is independent of this
    // order, while retaining it makes row collection deterministic.
    let mut ids: Vec<LaneId> = Vec::new();
    let mut by_id: HashMap<LaneId, Vec<&AgentDispatch>> = HashMap::new();
    for d in dispatches {
        let Some(mut id) = lane_identity(d) else {
            continue;
        };
        if let LaneId::Issue {
            provider: None,
            key,
        } = &id
            && let Some(providers) = providers_by_key.get(key)
            && providers.len() == 1
        {
            id = LaneId::Issue {
                provider: providers.iter().next().cloned(),
                key: key.clone(),
            };
        }
        let slot = by_id.entry(id.clone()).or_insert_with(|| {
            ids.push(id.clone());
            Vec::new()
        });
        slot.push(d);
    }

    // The displayed key is also the public row identity used for collapse and
    // pin state. Preserve the pre-canonical fold's uniqueness by coalescing
    // any distinct identities that resolve to the same display spelling.
    let mut keys: Vec<String> = Vec::new();
    let mut rows_by_key: HashMap<String, Vec<&AgentDispatch>> = HashMap::new();
    for id in ids {
        let Some(rows) = by_id.remove(&id) else {
            continue;
        };
        if rows.is_empty() {
            continue;
        }
        let key = lane_display_key(&id, &rows);
        let slot = rows_by_key.entry(key.clone()).or_insert_with(|| {
            keys.push(key.clone());
            Vec::new()
        });
        slot.extend(rows);
    }

    let mut lanes: Vec<(i64, Lane)> = keys
        .into_iter()
        .filter_map(|key| {
            let rows = rows_by_key.remove(&key)?;
            if rows.is_empty() {
                return None;
            }
            // Distinct worktrees, keeping the earliest reference to each.
            let mut seen: Vec<LaneWorktree> = Vec::new();
            for d in &rows {
                let path = d.worktree_path.trim();
                if path.is_empty() {
                    continue;
                }
                let path_key = path_identity(path);
                if let Some(w) = seen.iter_mut().find(|w| path_identity(&w.path) == path_key) {
                    w.at_ms = w.at_ms.min(d.dispatched_at_ms);
                    w.settled &= d.status.is_terminal();
                } else {
                    seen.push(LaneWorktree {
                        path: path.to_string(),
                        name: thegn_core::pipeline_report::display_cell(&path_basename(path)),
                        at_ms: d.dispatched_at_ms,
                        settled: d.status.is_terminal(),
                    });
                }
            }
            seen.sort_by(|a, b| a.at_ms.cmp(&b.at_ms).then_with(|| a.name.cmp(&b.name)));
            let earliest = rows.iter().map(|d| d.dispatched_at_ms).min()?;
            let finished = rows.iter().all(|d| d.status.is_terminal());
            let last_ms = rows
                .iter()
                .map(|d| d.dispatched_at_ms.max(d.exited_at_ms.unwrap_or(0)))
                .max()
                .unwrap_or(0);
            Some((
                earliest,
                Lane {
                    label: thegn_core::pipeline_report::display_cell(lane_label(&key)),
                    key,
                    finished,
                    last_ms,
                    worktrees: seen,
                },
            ))
        })
        .collect();

    lanes.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.key.cmp(&b.1.key)));
    let mut lanes: Vec<Lane> = lanes
        .into_iter()
        .map(|(_, mut lane)| {
            for worktree in &mut lane.worktrees {
                if let Some(settled) = settled_by_path.get(&path_identity(&worktree.path)) {
                    worktree.settled = *settled;
                }
            }
            lane
        })
        .collect();
    let mut seen_paths: HashSet<String> = lanes
        .iter()
        .flat_map(|lane| {
            lane.worktrees
                .iter()
                .map(|worktree| path_identity(&worktree.path))
        })
        .collect();
    let mut durable_only: Vec<&str> = persisted_paths
        .iter()
        .map(String::as_str)
        .filter(|path| !path.trim().is_empty())
        .collect();
    durable_only.sort_unstable();
    durable_only.retain(|path| seen_paths.insert(path_identity(path)));
    let durable_keys: HashSet<String> = durable_only
        .iter()
        .map(|path| format!("durable worktree:{}", path_identity(path)))
        .collect();
    let mut occupied_keys: HashSet<String> = lanes.iter().map(|lane| lane.key.clone()).collect();
    for lane in &mut lanes {
        if durable_keys.contains(&lane.key) {
            let original = lane.key.clone();
            occupied_keys.remove(&original);
            let mut candidate = format!("roster {original}");
            while occupied_keys.contains(&candidate) || durable_keys.contains(&candidate) {
                candidate.push_str(" roster");
            }
            occupied_keys.insert(candidate.clone());
            lane.key = candidate;
        }
    }
    lanes.extend(durable_only.into_iter().map(|path| Lane {
        // The whitespace namespace is reserved against canonical ids; any
        // raw roster key that equals this durable identity is disambiguated.
        key: format!("durable worktree:{}", path_identity(path)),
        label: thegn_core::pipeline_report::display_cell(&path_basename(path)),
        finished: false,
        last_ms: 0,
        worktrees: vec![LaneWorktree {
            path: path.to_string(),
            name: thegn_core::pipeline_report::display_cell(&path_basename(path)),
            at_ms: i64::MAX,
            settled: false,
        }],
    }));
    lanes
}

/// A lane's display name: its key without the `local:` provider prefix, which
/// says nothing to a reader (other providers' prefixes still disambiguate).
pub(crate) fn lane_label(key: &str) -> &str {
    key.strip_prefix("local:").unwrap_or(key)
}

/// True for the integration and release worktrees of a batch
/// (`tg/b171-integration`, `tg-b171-release`, ...). No issue pipeline drives
/// them, so the sidebar files them with ordinary worktrees. Takes a path or a
/// branch name; only the last path segment is read.
pub(crate) fn is_integration_path(path: &str) -> bool {
    // Production callers pass path_identity keys; also tolerate raw branch
    // names and paths with trailing separators without allocating a PathBuf.
    let name = thegn_core::util::basename(path.trim().trim_end_matches(['/', '\\']));
    let rest = name
        .strip_prefix("tg-")
        .or_else(|| name.strip_prefix("tg/"))
        .unwrap_or(name);
    let Some((token, tail)) = rest.split_once('-') else {
        return false;
    };
    let letters = token.chars().take_while(char::is_ascii_alphabetic).count();
    let digits = token.len() - letters;
    if !(1..=3).contains(&letters) || !(1..=6).contains(&digits) {
        return false;
    }
    if !token[letters..].chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    ["integration", "release"]
        .iter()
        .any(|word| tail == *word || tail.strip_prefix(word).is_some_and(|r| r.starts_with('-')))
}

/// Drop worktrees whose directory is gone, then every lane left with none.
///
/// The roster stays in the DB as history; only the sidebar view forgets lanes
/// whose worktrees were closed, removed, or merged and pruned. `exists` is the
/// filesystem probe (injected so the fold stays testable).
pub(crate) fn prune_missing_lanes(lanes: Vec<Lane>, exists: impl Fn(&str) -> bool) -> Vec<Lane> {
    lanes
        .into_iter()
        .filter_map(|mut lane| {
            lane.worktrees.retain(|worktree| exists(&worktree.path));
            (!lane.worktrees.is_empty()).then_some(lane)
        })
        .collect()
}

/// The grouping identity before unprefixed-provider ambiguity is resolved.
fn lane_identity(d: &AgentDispatch) -> Option<LaneId> {
    let issue = d.issue_id.trim();
    if !issue.is_empty() {
        return Some(
            match thegn_core::pipeline_identity::canonical_issue_id(issue) {
                Ok(canonical) => {
                    let (provider, key) = thegn_core::pipeline_identity::split_issue_id(&canonical);
                    LaneId::Issue {
                        provider: provider.map(str::to_string),
                        key: key.to_ascii_uppercase(),
                    }
                }
                Err(_) => LaneId::Raw(issue.to_string()),
            },
        );
    }
    let wt = path_basename(d.worktree_path.trim());
    (!wt.is_empty()).then_some(LaneId::Raw(wt))
}

/// Choose a stable display spelling: the earliest prefixed row when present,
/// otherwise the earliest row. Dispatch id breaks timestamp ties.
fn lane_display_key(id: &LaneId, rows: &[&AgentDispatch]) -> String {
    match id {
        LaneId::Raw(raw) => raw.clone(),
        LaneId::Issue {
            provider: Some(provider),
            key: _,
        } => {
            let row = rows
                .iter()
                .filter_map(|d| {
                    let issue = d.issue_id.trim();
                    let canonical =
                        thegn_core::pipeline_identity::canonical_issue_id(issue).ok()?;
                    let (row_provider, _) =
                        thegn_core::pipeline_identity::split_issue_id(&canonical);
                    (row_provider == Some(provider.as_str())).then_some((*d, canonical))
                })
                .min_by_key(|(d, _)| (d.dispatched_at_ms, d.id));
            let (_, canonical) = row.expect("prefixed lane must have a canonical row");
            canonical
        }
        LaneId::Issue {
            provider: None,
            key,
        } => {
            let Some(row) = rows.iter().min_by_key(|d| (d.dispatched_at_ms, d.id)) else {
                return key.clone();
            };
            match thegn_core::pipeline_identity::canonical_issue_id(row.issue_id.trim()) {
                Ok(canonical) => canonical,
                Err(_) => key.clone(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use thegn_core::issue::AgentDispatchStatus;

    fn dispatch(
        id: i64,
        issue: &str,
        worktree: &str,
        status: AgentDispatchStatus,
        at_ms: i64,
    ) -> AgentDispatch {
        AgentDispatch {
            id,
            issue_id: issue.to_string(),
            worktree_path: worktree.to_string(),
            agent_name: "claude".into(),
            dispatched_at_ms: at_ms,
            status,
            stage: None,
            parent_id: None,
            session_id: None,
            artifact_path: None,
            note: None,
            chunk_path: None,
            report: None,
            exit_code: None,
            exited_at_ms: None,
        }
    }

    fn key_of(lanes: &[Lane]) -> Vec<&str> {
        lanes.iter().map(|l| l.key.as_str()).collect()
    }

    fn wt_names(lane: &Lane) -> Vec<&str> {
        lane.worktrees.iter().map(|w| w.name.as_str()).collect()
    }

    // The directive's core property: the folders are derived from the roster's
    // rows of ANY status, and the roster is SQLite state — so the same fold
    // over the same rows after a restart yields the same folders. A lane does
    // not vanish when its last dispatch goes terminal.
    #[test]
    fn integration_and_release_worktrees_are_recognized() {
        for yes in [
            "tg/b171-integration",
            "/wt/tg-b171-release",
            "tg-b9-integration-2",
            "b215-release",
        ] {
            assert!(is_integration_path(yes), "{yes}");
        }
        for no in [
            "tg/b171-factory",
            "tg-integration",
            "main",
            "tg/the-2741-release-notes",
            "tg/b171-integrations",
        ] {
            assert!(!is_integration_path(no), "{no}");
        }
    }

    #[test]
    fn the_label_drops_the_local_prefix_and_keeps_other_providers() {
        assert_eq!(lane_label("local:tg-b1-x"), "tg-b1-x");
        assert_eq!(lane_label("linear:THE-5"), "linear:THE-5");
    }

    #[test]
    fn a_lane_is_finished_only_when_every_row_is_terminal() {
        let both = lanes(&[
            dispatch(1, "THE-1", "/wt/a", AgentDispatchStatus::Merged, 10),
            dispatch(2, "THE-1", "/wt/a", AgentDispatchStatus::Failed, 20),
        ]);
        assert!(both[0].finished);
        assert!(both[0].worktrees[0].settled);
        assert_eq!(both[0].last_ms, 20);
        let mixed = lanes(&[
            dispatch(1, "THE-2", "/wt/b", AgentDispatchStatus::Merged, 10),
            dispatch(2, "THE-2", "/wt/b", AgentDispatchStatus::Running, 20),
        ]);
        assert!(!mixed[0].finished);
        assert!(!mixed[0].worktrees[0].settled);
    }

    #[test]
    fn a_path_stays_unsettled_when_another_lane_has_a_nonterminal_row() {
        let lanes = lanes(&[
            dispatch(1, "THE-1", "/wt/shared", AgentDispatchStatus::Done, 10),
            dispatch(2, "THE-2", "/wt/shared", AgentDispatchStatus::Unknown, 20),
        ]);

        assert_eq!(lanes.len(), 2);
        assert!(lanes.iter().all(|lane| !lane.worktrees[0].settled));
    }

    #[test]
    fn a_lane_survives_its_rows_going_terminal() {
        let rows = vec![dispatch(
            1,
            "THE-74",
            "/wt/tg-the-74",
            AgentDispatchStatus::Merged,
            1_000,
        )];
        let out = lanes(&rows);
        assert_eq!(key_of(&out), vec!["THE-74"], "a finished lane stays");
        assert_eq!(wt_names(&out[0]), vec!["tg-the-74"]);
    }

    #[test]
    fn rows_of_every_status_file_into_the_same_lane() {
        let rows = vec![
            dispatch(1, "THE-74", "/wt/a", AgentDispatchStatus::Queued, 1_000),
            dispatch(2, "THE-74", "/wt/a", AgentDispatchStatus::Running, 2_000),
            dispatch(3, "THE-74", "/wt/b", AgentDispatchStatus::Failed, 3_000),
            dispatch(4, "THE-74", "/wt/b", AgentDispatchStatus::Done, 4_000),
        ];
        let out = lanes(&rows);
        assert_eq!(key_of(&out), vec!["THE-74"]);
        assert_eq!(wt_names(&out[0]), vec!["a", "b"], "one leaf per path");
    }

    #[test]
    fn the_lane_is_named_from_the_rosters_issue_id() {
        let rows = vec![dispatch(
            1,
            "linear:T-99",
            "/wt/tg-t-99",
            AgentDispatchStatus::Running,
            1_000,
        )];
        let out = lanes(&rows);
        assert_eq!(out[0].key, "linear:T-99");
        assert_eq!(out[0].label, "linear:T-99");
    }

    #[test]
    fn hostile_lane_labels_are_safe_while_identities_stay_raw() {
        let issue = "THE-1\r\n\x1b]52;c;QQ==\x07\u{202e}";
        let worktree = "/wt/a\nb\u{2028}c";
        let out = lanes(&[dispatch(
            1,
            issue,
            worktree,
            AgentDispatchStatus::Running,
            1_000,
        )]);
        assert_eq!(out[0].key, issue.trim());
        assert_eq!(out[0].worktrees[0].path, worktree);
        assert_safe_cell(&out[0].label);
        assert_safe_cell(&out[0].worktrees[0].name);

        let fallback_path = "/wt/a\nb\u{2028}c";
        let fallback = lanes(&[dispatch(
            2,
            "  ",
            fallback_path,
            AgentDispatchStatus::Running,
            2_000,
        )]);
        assert_eq!(fallback[0].key, "a\nb\u{2028}c");
        assert_eq!(fallback[0].worktrees[0].path, fallback_path);
        assert_safe_cell(&fallback[0].label);
        assert_safe_cell(&fallback[0].worktrees[0].name);
    }

    fn assert_safe_cell(value: &str) {
        assert!(
            value
                .chars()
                .all(|c| !c.is_control() && !thegn_core::pipeline_report::is_format_control(c)),
            "unsafe display cell: {value:?}"
        );
    }

    #[test]
    fn a_blank_issue_id_degrades_to_the_worktree_basename() {
        let rows = vec![dispatch(
            1,
            "   ",
            "/wt/tg-no-issue",
            AgentDispatchStatus::Running,
            1_000,
        )];
        let out = lanes(&rows);
        assert_eq!(out[0].key, "tg-no-issue");
        assert_eq!(out[0].label, "tg-no-issue");
    }

    #[test]
    fn a_trailing_separator_still_names_the_worktree() {
        // An alias spelled with a trailing `/` (path_identity treats it as the
        // same worktree) must not yield an empty leaf name or lose its lane.
        let out = lanes(&[dispatch(
            1,
            "THE-74",
            "/wt/tg-the-74/",
            AgentDispatchStatus::Running,
            1_000,
        )]);
        assert_eq!(wt_names(&out[0]), vec!["tg-the-74"]);

        let fallback = lanes(&[dispatch(
            2,
            "",
            "/wt/tg-no-issue/",
            AgentDispatchStatus::Running,
            1_000,
        )]);
        assert_eq!(key_of(&fallback), vec!["tg-no-issue"], "lane not dropped");
        assert_eq!(wt_names(&fallback[0]), vec!["tg-no-issue"]);

        let durable = lanes_with_persisted_paths(&[], &["/repo/wt/old/".to_string()]);
        assert_eq!(durable[0].label, "old");
        assert_eq!(wt_names(&durable[0]), vec!["old"]);

        assert!(is_integration_path("/wt/tg-b171-release/"));
    }

    #[test]
    fn a_row_with_no_identity_at_all_is_skipped() {
        let rows = vec![dispatch(1, "", "", AgentDispatchStatus::Running, 1_000)];
        assert!(lanes(&rows).is_empty(), "nothing to file it under");
    }

    #[test]
    fn two_lanes_never_merge() {
        let rows = vec![
            dispatch(1, "THE-74", "/wt/a", AgentDispatchStatus::Running, 2_000),
            dispatch(2, "THE-9", "/wt/b", AgentDispatchStatus::Running, 1_000),
        ];
        // THE-9 started first, so it leads — the order work started.
        assert_eq!(key_of(&lanes(&rows)), vec!["THE-9", "THE-74"]);
    }

    #[test]
    fn a_worktree_repeated_across_rows_is_one_leaf() {
        let rows = vec![
            dispatch(
                1,
                "THE-74",
                "/wt/tg-the-74",
                AgentDispatchStatus::Merged,
                5_000,
            ),
            dispatch(
                2,
                "THE-74",
                "/wt/tg-the-74",
                AgentDispatchStatus::Running,
                1_000,
            ),
        ];
        let out = lanes(&rows);
        assert_eq!(wt_names(&out[0]), vec!["tg-the-74"], "deduped by path");
        // The leaf keeps its EARLIEST reference, not its latest.
        assert_eq!(out[0].worktrees[0].at_ms, 1_000);
    }

    #[test]
    fn repeated_stage_paths_and_path_aliases_make_one_leaf() {
        let rows = vec![
            dispatch(
                1,
                "THE-74",
                "/wt/./pipeline",
                AgentDispatchStatus::Running,
                2_000,
            ),
            dispatch(
                2,
                "THE-74",
                "/wt/pipeline",
                AgentDispatchStatus::Done,
                1_000,
            ),
        ];
        let out = lanes(&rows);
        assert_eq!(out[0].worktrees.len(), 1);
        assert_eq!(out[0].worktrees[0].at_ms, 1_000);
        // One alias is still Running, so the single leaf is not settled.
        assert!(!out[0].worktrees[0].settled);
    }

    #[test]
    fn lanes_whose_worktrees_are_gone_are_pruned() {
        let rows = vec![
            dispatch(1, "THE-1", "/wt/gone", AgentDispatchStatus::Merged, 1_000),
            dispatch(2, "THE-2", "/wt/live", AgentDispatchStatus::Done, 2_000),
            dispatch(3, "THE-2", "/wt/gone2", AgentDispatchStatus::Done, 3_000),
        ];
        let paths = vec!["/wt/gone3".to_string(), "/wt/live".to_string()];
        let out = prune_missing_lanes(lanes_with_persisted_paths(&rows, &paths), |p| {
            p == "/wt/live"
        });
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].key, "THE-2");
        assert_eq!(out[0].worktrees.len(), 1);
        assert_eq!(out[0].worktrees[0].path, "/wt/live");
    }

    #[test]
    fn durable_paths_without_roster_rows_get_stable_path_lanes() {
        let paths = vec![
            "/repo/worktrees/old-pipeline".to_string(),
            "/repo/worktrees/old-pipeline".to_string(),
        ];
        let first = lanes_with_persisted_paths(&[], &paths);
        let second = lanes_with_persisted_paths(&[], &paths);
        assert_eq!(first, second);
        assert_eq!(first.len(), 1, "duplicate durable paths collapse");
        assert_eq!(
            first[0].key,
            "durable worktree:/repo/worktrees/old-pipeline"
        );
        assert_eq!(first[0].worktrees[0].path, paths[0]);
    }

    #[test]
    fn durable_path_lane_keys_cannot_collide_with_roster_issue_keys() {
        let roster = vec![
            dispatch(
                1,
                "worktree:/x",
                "/wt/canonical",
                AgentDispatchStatus::Running,
                1_000,
            ),
            dispatch(
                2,
                "durable worktree:/x",
                "/wt/raw",
                AgentDispatchStatus::Running,
                2_000,
            ),
        ];
        let out = lanes_with_persisted_paths(&roster, &["/x".to_string()]);

        assert_eq!(out.len(), 3);
        let keys: HashSet<&str> = out.iter().map(|lane| lane.key.as_str()).collect();
        assert_eq!(
            keys.len(),
            out.len(),
            "all roster and durable keys are unique"
        );
        assert!(keys.contains("roster durable worktree:/x"));
        assert!(keys.contains("durable worktree:/x"));

        let without_roster = lanes_with_persisted_paths(&[], &["/x".to_string()]);
        let with_unrelated_roster = lanes_with_persisted_paths(
            &[dispatch(
                3,
                "THE-3",
                "/wt/unrelated",
                AgentDispatchStatus::Running,
                3_000,
            )],
            &["/x".to_string()],
        );
        fn durable_key(lanes: &[Lane]) -> &str {
            lanes
                .iter()
                .find(|lane| lane.worktrees.iter().any(|worktree| worktree.path == "/x"))
                .map(|lane| lane.key.as_str())
                .unwrap()
        }
        assert_eq!(
            durable_key(&without_roster),
            durable_key(&with_unrelated_roster)
        );
    }

    #[test]
    fn durable_path_alias_key_uses_normalized_path_identity() {
        let dotted = lanes_with_persisted_paths(&[], &["/r/./wt".to_string()]);
        let normalized = lanes_with_persisted_paths(&[], &["/r/wt".to_string()]);

        assert_eq!(dotted[0].key, normalized[0].key);
        assert_eq!(dotted[0].key, "durable worktree:/r/wt");
    }

    #[test]
    fn worktrees_order_by_their_earliest_dispatch_then_name() {
        let rows = vec![
            dispatch(1, "THE-74", "/wt/zzz", AgentDispatchStatus::Done, 1_000),
            dispatch(2, "THE-74", "/wt/aaa", AgentDispatchStatus::Running, 2_000),
            dispatch(3, "THE-74", "/wt/aaa", AgentDispatchStatus::Queued, 3_000),
        ];
        let out = lanes(&rows);
        // zzz was referenced first, even though aaa's name sorts lower.
        assert_eq!(wt_names(&out[0]), vec!["zzz", "aaa"]);
    }

    #[test]
    fn lanes_order_by_earliest_dispatch_then_key() {
        let rows = vec![
            dispatch(1, "THE-74", "/wt/a", AgentDispatchStatus::Running, 2_000),
            dispatch(2, "THE-74", "/wt/b", AgentDispatchStatus::Running, 5_000),
            dispatch(3, "THE-9", "/wt/c", AgentDispatchStatus::Running, 2_000),
        ];
        // Same earliest stamp → key breaks the tie deterministically.
        assert_eq!(key_of(&lanes(&rows)), vec!["THE-74", "THE-9"]);
    }

    #[test]
    fn an_empty_roster_yields_no_lanes() {
        assert!(lanes(&[]).is_empty());
    }

    #[test]
    fn a_lane_whose_rows_carry_no_worktree_still_exists() {
        // An issue id without a resolvable worktree path is still a lane; its
        // folder just has no leaves to show yet.
        let rows = vec![dispatch(
            1,
            "THE-74",
            "",
            AgentDispatchStatus::Running,
            1_000,
        )];
        let out = lanes(&rows);
        assert_eq!(key_of(&out), vec!["THE-74"]);
        assert!(out[0].worktrees.is_empty());
    }

    #[test]
    fn the_fold_is_stable_across_repeated_calls() {
        // Restart semantics: the same rows must fold to the same folders,
        // every time — no call-order or liveness dependence.
        let rows = vec![
            dispatch(1, "THE-74", "/wt/a", AgentDispatchStatus::Done, 3_000),
            dispatch(2, "THE-9", "/wt/b", AgentDispatchStatus::Running, 1_000),
            dispatch(3, "THE-74", "/wt/c", AgentDispatchStatus::Queued, 2_000),
        ];
        let first = lanes(&rows);
        let second = lanes(&rows);
        assert_eq!(first, second);
        assert_eq!(key_of(&first), vec!["THE-9", "THE-74"]);
    }

    #[test]
    fn provider_case_and_whitespace_aliases_fold_into_one_lane() {
        let rows = vec![
            dispatch(
                1,
                "LINEAR:THE-74",
                "/wt/a",
                AgentDispatchStatus::Running,
                1_000,
            ),
            dispatch(
                2,
                " linear:THE-74 ",
                "/wt/b",
                AgentDispatchStatus::Queued,
                2_000,
            ),
            dispatch(
                3,
                "linear:the-74",
                "/wt/c",
                AgentDispatchStatus::Done,
                3_000,
            ),
        ];

        let out = lanes(&rows);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].key, "linear:THE-74");
        assert_eq!(wt_names(&out[0]), vec!["a", "b", "c"]);
    }

    #[test]
    fn an_unprefixed_row_joins_the_only_provider_lane_for_its_key() {
        let rows = vec![
            dispatch(1, "THE-74", "/wt/a", AgentDispatchStatus::Running, 1_000),
            dispatch(
                2,
                "linear:THE-74",
                "/wt/b",
                AgentDispatchStatus::Queued,
                2_000,
            ),
        ];

        let out = lanes(&rows);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].key, "linear:THE-74");
        assert_eq!(wt_names(&out[0]), vec!["a", "b"]);
    }

    #[test]
    fn an_unprefixed_row_next_to_two_providers_stays_its_own_lane() {
        let rows = vec![
            dispatch(
                1,
                "jira:X-1",
                "/wt/jira",
                AgentDispatchStatus::Running,
                1_000,
            ),
            dispatch(
                2,
                "linear:X-1",
                "/wt/linear",
                AgentDispatchStatus::Running,
                2_000,
            ),
            dispatch(3, "X-1", "/wt/plain", AgentDispatchStatus::Running, 3_000),
        ];

        let out = lanes(&rows);
        assert_eq!(out.len(), 3);
        assert_eq!(key_of(&out), vec!["jira:X-1", "linear:X-1", "X-1"]);
    }

    #[test]
    fn distinct_providers_with_one_key_stay_distinct() {
        let rows = vec![
            dispatch(
                1,
                "jira:X-1",
                "/wt/jira",
                AgentDispatchStatus::Running,
                1_000,
            ),
            dispatch(
                2,
                "linear:X-1",
                "/wt/linear",
                AgentDispatchStatus::Running,
                2_000,
            ),
        ];

        assert_eq!(key_of(&lanes(&rows)), vec!["jira:X-1", "linear:X-1"]);
    }

    #[test]
    fn the_lane_key_is_stable_as_the_lane_advances() {
        let first = lanes(&[dispatch(
            1,
            "linear:THE-74",
            "/wt/a",
            AgentDispatchStatus::Running,
            1_000,
        )]);
        let advanced = lanes(&[
            dispatch(
                1,
                "linear:THE-74",
                "/wt/a",
                AgentDispatchStatus::Running,
                1_000,
            ),
            dispatch(
                2,
                "LINEAR:THE-74",
                "/wt/b",
                AgentDispatchStatus::Queued,
                2_000,
            ),
            dispatch(3, "THE-74", "/wt/c", AgentDispatchStatus::Done, 3_000),
        ]);

        assert_eq!(key_of(&first), vec!["linear:THE-74"]);
        assert_eq!(key_of(&advanced), vec!["linear:THE-74"]);
    }

    #[test]
    fn a_basename_lane_and_a_same_text_issue_lane_never_share_a_key() {
        let rows = vec![
            dispatch(1, "", "/wt/THE-74", AgentDispatchStatus::Running, 1_000),
            dispatch(
                2,
                "THE-74",
                "/wt/issue",
                AgentDispatchStatus::Running,
                2_000,
            ),
        ];

        let out = lanes(&rows);
        assert_eq!(out.len(), 1, "equal display keys must coalesce");
        let keys = key_of(&out);
        assert_eq!(keys, vec!["THE-74"]);
        assert_eq!(
            keys.iter().collect::<std::collections::HashSet<_>>().len(),
            keys.len()
        );
        assert_eq!(wt_names(&out[0]), vec!["THE-74", "issue"]);
    }

    #[test]
    fn ambiguous_unprefixed_issue_and_same_text_basename_coalesce() {
        let rows = vec![
            dispatch(
                1,
                "jira:X-1",
                "/wt/jira",
                AgentDispatchStatus::Running,
                1_000,
            ),
            dispatch(
                2,
                "linear:X-1",
                "/wt/linear",
                AgentDispatchStatus::Running,
                2_000,
            ),
            dispatch(3, "X-1", "/wt/plain", AgentDispatchStatus::Running, 3_000),
            dispatch(4, "", "/wt/X-1", AgentDispatchStatus::Running, 4_000),
        ];

        let out = lanes(&rows);
        assert_eq!(key_of(&out), vec!["jira:X-1", "linear:X-1", "X-1"]);
        assert_eq!(
            out.iter()
                .map(|lane| lane.key.as_str())
                .collect::<std::collections::HashSet<_>>()
                .len(),
            out.len()
        );
        assert_eq!(wt_names(&out[2]), vec!["plain", "X-1"]);
    }

    #[test]
    fn refused_raw_issue_ids_stay_separate_from_valid_ids_with_related_text() {
        let rows = vec![
            dispatch(
                1,
                "THE-74\u{7}",
                "/wt/raw",
                AgentDispatchStatus::Running,
                1_000,
            ),
            dispatch(
                2,
                "THE-74",
                "/wt/valid",
                AgentDispatchStatus::Running,
                2_000,
            ),
        ];

        let out = lanes(&rows);
        assert_eq!(out.len(), 2);
        assert_eq!(key_of(&out), vec!["THE-74\u{7}", "THE-74"]);
        assert_eq!(
            out.iter()
                .map(|lane| lane.key.as_str())
                .collect::<std::collections::HashSet<_>>()
                .len(),
            out.len()
        );
    }

    #[test]
    fn earliest_prefixed_case_variant_sets_the_canonical_lane_key() {
        let rows = vec![
            dispatch(
                1,
                "linear:the-74",
                "/wt/a",
                AgentDispatchStatus::Running,
                1_000,
            ),
            dispatch(
                2,
                "LINEAR:THE-74",
                "/wt/b",
                AgentDispatchStatus::Running,
                2_000,
            ),
        ];

        assert_eq!(key_of(&lanes(&rows)), vec!["linear:the-74"]);
    }
}
