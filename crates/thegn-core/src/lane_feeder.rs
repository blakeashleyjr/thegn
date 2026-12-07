//! Pure candidate selection and brief input handling for the lane feeder.
//!
//! Tracker access, lane persistence, and branch discovery belong to callers.

use crate::issue::{Issue, IssueStatus};
use std::collections::HashSet;

/// Filters applied before an issue can be queued as a lane.
#[derive(Debug, Clone, Default)]
pub struct CandidateFilters {
    /// Optional issue key prefix, such as `THE-`.
    pub key_prefix: Option<String>,
    /// Restrict candidates to this status subset. Empty keeps all active states.
    pub statuses: Vec<IssueStatus>,
    /// An issue must carry this label when configured.
    pub required_label: Option<String>,
    /// Issues carrying any of these labels are excluded.
    pub excluded_labels: Vec<String>,
    /// Labels which promote an issue ahead of other candidates.
    pub launch_labels: Vec<String>,
    /// Maximum number of candidates to return; `0` means no limit.
    pub max: usize,
    /// Optional title exclusion expression.
    pub skip_title_regex: Option<String>,
    /// Sort keys, such as `label:launch`, `priority`, and `newest`.
    pub order: Vec<String>,
}

/// An eligible tracker issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub issue: Issue,
}

/// Select open issues, excluding held, attempted, branched, blocked, and
/// actively dispatched work. A blocker identity is considered resolved only
/// when it appears in `terminal_issues`.
pub fn select_candidates(
    issues: &[Issue],
    attempted: &HashSet<String>,
    held: &HashSet<String>,
    existing_lane_branches: &HashSet<String>,
    active_dispatches: &HashSet<String>,
    terminal_issues: &HashSet<String>,
    filters: &CandidateFilters,
) -> Vec<Candidate> {
    let skip_title_regex = match filters
        .skip_title_regex
        .as_deref()
        .map(regex::Regex::new)
        .transpose()
    {
        Ok(regex) => regex,
        Err(_) => return Vec::new(),
    };
    let mut candidates: Vec<Candidate> = issues
        .iter()
        .filter(|issue| issue.status.is_active())
        .filter(|issue| {
            issue
                .blocked_by
                .iter()
                .all(|id| terminal_issues.contains(id))
        })
        .filter(|issue| filters.statuses.is_empty() || filters.statuses.contains(&issue.status))
        .filter(|issue| {
            filters
                .key_prefix
                .as_ref()
                .is_none_or(|prefix| issue.number.starts_with(prefix))
        })
        .filter(|issue| {
            skip_title_regex
                .as_ref()
                .is_none_or(|regex| !regex.is_match(&issue.title))
        })
        .filter(|issue| {
            filters
                .required_label
                .as_deref()
                .is_none_or(|label| has_label(issue, label))
        })
        .filter(|issue| {
            !filters
                .excluded_labels
                .iter()
                .any(|label| has_label(issue, label))
        })
        .filter(|issue| !contains_issue(attempted, issue))
        .filter(|issue| !contains_issue(held, issue))
        .filter(|issue| !contains_issue(existing_lane_branches, issue))
        .filter(|issue| !contains_issue(active_dispatches, issue))
        .cloned()
        .map(|issue| Candidate { issue })
        .collect();

    candidates.sort_by(|left, right| compare_order(left, right, filters));
    if filters.max > 0 {
        candidates.truncate(filters.max);
    }
    candidates
}

fn compare_order(
    left: &Candidate,
    right: &Candidate,
    filters: &CandidateFilters,
) -> std::cmp::Ordering {
    let order = if filters.order.is_empty() {
        vec![
            "label:launch".to_owned(),
            "priority".to_owned(),
            "newest".to_owned(),
        ]
    } else {
        filters.order.clone()
    };
    for key in order {
        let comparison = match key.as_str() {
            "priority" => left.issue.priority.cmp(&right.issue.priority),
            "newest" => issue_number(&right.issue.number).cmp(&issue_number(&left.issue.number)),
            "oldest" => issue_number(&left.issue.number).cmp(&issue_number(&right.issue.number)),
            key if key.starts_with("label:") => {
                let label = &key[6..];
                let has = |candidate: &Issue| {
                    if label == "launch" && !filters.launch_labels.is_empty() {
                        filters
                            .launch_labels
                            .iter()
                            .any(|configured| has_label(candidate, configured))
                    } else {
                        has_label(candidate, label)
                    }
                };
                has(&right.issue).cmp(&has(&left.issue))
            }
            _ => std::cmp::Ordering::Equal,
        };
        if comparison != std::cmp::Ordering::Equal {
            return comparison;
        }
    }
    left.issue.number.cmp(&right.issue.number)
}

fn issue_number(number: &str) -> u64 {
    number
        .rsplit_once('-')
        .map_or(number, |(_, suffix)| suffix)
        .parse()
        .unwrap_or(0)
}

/// Bound untrusted tracker text and remove terminal controls before using it
/// as agent prompt input. Newlines and tabs remain useful in issue bodies.
pub fn sanitize_issue_body(body: &str) -> String {
    body.chars()
        .filter(|ch| !ch.is_control() || *ch == '\n' || *ch == '\t')
        .take(12_000)
        .collect()
}

fn has_label(issue: &Issue, label: &str) -> bool {
    issue
        .labels
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(label))
}

fn contains_issue(set: &HashSet<String>, issue: &Issue) -> bool {
    set.contains(&issue.id) || set.contains(&issue.number)
}

#[cfg(test)]
mod tests {
    use super::{CandidateFilters, sanitize_issue_body, select_candidates};
    use crate::issue::{Issue, IssuePriority, IssueStatus};
    use std::collections::HashSet;

    fn issue(number: &str, priority: IssuePriority, updated_at_ms: i64, labels: &[&str]) -> Issue {
        Issue {
            id: format!("linear:{number}"),
            number: number.into(),
            provider: "linear".into(),
            title: number.into(),
            status: IssueStatus::Todo,
            priority,
            labels: labels.iter().map(|label| (*label).into()).collect(),
            updated_at_ms,
            ..Default::default()
        }
    }

    fn empty() -> HashSet<String> {
        HashSet::new()
    }

    #[test]
    fn candidates_sort_launch_then_priority_then_newest_issue_number() {
        let issues = [
            issue("THE-1", IssuePriority::Urgent, 10, &[]),
            issue("THE-2", IssuePriority::High, 20, &["launch"]),
            issue("THE-3", IssuePriority::High, 30, &["launch"]),
        ];
        let filters = CandidateFilters {
            launch_labels: vec!["Launch".into()],
            ..Default::default()
        };
        let selected = select_candidates(
            &issues,
            &empty(),
            &empty(),
            &empty(),
            &empty(),
            &empty(),
            &filters,
        );
        assert_eq!(
            selected
                .iter()
                .map(|candidate| candidate.issue.number.as_str())
                .collect::<Vec<_>>(),
            ["THE-3", "THE-2", "THE-1"]
        );
    }

    #[test]
    fn held_attempted_branched_blocked_and_dispatched_issues_are_skipped() {
        let mut held = empty();
        held.insert("THE-1".into());
        let mut attempted = empty();
        attempted.insert("linear:THE-2".into());
        let mut branches = empty();
        branches.insert("THE-3".into());
        let mut dispatches = empty();
        dispatches.insert("linear:THE-4".into());
        let mut blocked = issue("THE-5", IssuePriority::Low, 0, &[]);
        blocked.blocked_by.push("linear:THE-99".into());
        let issues = [
            issue("THE-1", IssuePriority::Low, 0, &[]),
            issue("THE-2", IssuePriority::Low, 0, &[]),
            issue("THE-3", IssuePriority::Low, 0, &[]),
            issue("THE-4", IssuePriority::Low, 0, &[]),
            blocked,
            issue("THE-6", IssuePriority::Low, 0, &[]),
        ];
        let selected = select_candidates(
            &issues,
            &attempted,
            &held,
            &branches,
            &dispatches,
            &empty(),
            &CandidateFilters::default(),
        );
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].issue.number, "THE-6");
    }

    #[test]
    fn only_terminal_blocker_identities_allow_a_candidate() {
        let mut open_blocker = issue("THE-1", IssuePriority::High, 0, &[]);
        open_blocker.blocked_by.push("linear:THE-10".into());
        let mut closed_blocker = issue("THE-2", IssuePriority::High, 0, &[]);
        closed_blocker.blocked_by.push("linear:THE-11".into());
        let terminal = HashSet::from(["linear:THE-11".to_owned()]);
        let selected = select_candidates(
            &[open_blocker, closed_blocker],
            &empty(),
            &empty(),
            &empty(),
            &empty(),
            &terminal,
            &CandidateFilters::default(),
        );
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].issue.number, "THE-2");
    }

    #[test]
    fn candidate_filters_apply_prefix_labels_status_and_limit() {
        let issues = [
            issue("THE-1", IssuePriority::High, 10, &["ready"]),
            issue("THE-2", IssuePriority::Urgent, 20, &["ready"]),
            issue("THE-3", IssuePriority::Urgent, 30, &["ready", "skip"]),
            issue("THE-5", IssuePriority::Low, 50, &["ready"]),
            issue("OTHER-2", IssuePriority::Urgent, 60, &["ready"]),
            {
                let mut done = issue("THE-4", IssuePriority::Urgent, 40, &["ready"]);
                done.status = IssueStatus::Done;
                done
            },
        ];
        let filters = CandidateFilters {
            key_prefix: Some("THE-".into()),
            required_label: Some("READY".into()),
            excluded_labels: vec!["skip".into()],
            max: 1,
            ..Default::default()
        };
        let selected = select_candidates(
            &issues,
            &empty(),
            &empty(),
            &empty(),
            &empty(),
            &empty(),
            &filters,
        );
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].issue.number, "THE-2");

        let mut suffix_id = issue("OTHER-3", IssuePriority::Urgent, 70, &["ready"]);
        suffix_id.id = "opaque:THE-".into();
        assert!(
            select_candidates(
                &[suffix_id],
                &empty(),
                &empty(),
                &empty(),
                &empty(),
                &empty(),
                &CandidateFilters {
                    key_prefix: Some("THE-".into()),
                    ..Default::default()
                },
            )
            .is_empty()
        );

        let required = CandidateFilters {
            required_label: Some("ready".into()),
            ..Default::default()
        };
        let excluded = CandidateFilters {
            excluded_labels: vec!["skip".into()],
            ..Default::default()
        };
        let status = CandidateFilters {
            statuses: vec![IssueStatus::Backlog],
            ..Default::default()
        };
        assert_eq!(
            select_candidates(
                &[issue("THE-11", IssuePriority::Low, 0, &[])],
                &empty(),
                &empty(),
                &empty(),
                &empty(),
                &empty(),
                &required,
            )
            .len(),
            0
        );
        assert_eq!(
            select_candidates(
                &[issue("THE-12", IssuePriority::Low, 0, &["skip"])],
                &empty(),
                &empty(),
                &empty(),
                &empty(),
                &empty(),
                &excluded,
            )
            .len(),
            0
        );
        assert_eq!(
            select_candidates(
                &[issue("THE-13", IssuePriority::Low, 0, &[])],
                &empty(),
                &empty(),
                &empty(),
                &empty(),
                &empty(),
                &status,
            )
            .len(),
            0
        );
        let mut title = issue("THE-14", IssuePriority::Low, 0, &[]);
        title.title = "experimental spike".into();
        assert!(
            select_candidates(
                &[title],
                &empty(),
                &empty(),
                &empty(),
                &empty(),
                &empty(),
                &CandidateFilters {
                    skip_title_regex: Some("spike".into()),
                    ..Default::default()
                },
            )
            .is_empty()
        );
    }

    #[test]
    fn configured_order_uses_issue_number_and_accepts_nondefault_order() {
        let issues = [
            issue("THE-101", IssuePriority::Low, 100, &["launch"]),
            issue("THE-102", IssuePriority::Urgent, 1, &["launch"]),
            issue("THE-99", IssuePriority::Urgent, 200, &["launch"]),
        ];
        let defaults = select_candidates(
            &issues,
            &empty(),
            &empty(),
            &empty(),
            &empty(),
            &empty(),
            &CandidateFilters {
                launch_labels: vec!["launch".into()],
                ..Default::default()
            },
        );
        assert_eq!(
            defaults
                .iter()
                .map(|candidate| candidate.issue.number.as_str())
                .collect::<Vec<_>>(),
            ["THE-102", "THE-99", "THE-101"]
        );
        let nondefault = select_candidates(
            &issues,
            &empty(),
            &empty(),
            &empty(),
            &empty(),
            &empty(),
            &CandidateFilters {
                order: vec!["newest".into()],
                ..Default::default()
            },
        );
        assert_eq!(
            nondefault
                .iter()
                .map(|candidate| candidate.issue.number.as_str())
                .collect::<Vec<_>>(),
            ["THE-102", "THE-101", "THE-99"]
        );
    }

    #[test]
    fn issue_body_strips_terminal_controls_and_caps_characters() {
        assert_eq!(
            sanitize_issue_body("one\u{1b}[31m\ttwo\n"),
            "one[31m\ttwo\n"
        );
        assert_eq!(sanitize_issue_body(&"x".repeat(12_001)).len(), 12_000);
    }
}
