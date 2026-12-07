//! Pure candidate selection and brief input handling for the lane feeder.
//!
//! Tracker access, lane persistence, and branch discovery belong to callers.

use crate::issue::{Issue, IssuePriority};
use std::collections::HashSet;

/// Filters applied before an issue can be queued as a lane.
#[derive(Debug, Clone, Default)]
pub struct CandidateFilters {
    /// Optional issue key prefix, such as `THE-`.
    pub key_prefix: Option<String>,
    /// An issue must carry this label when configured.
    pub required_label: Option<String>,
    /// Issues carrying any of these labels are excluded.
    pub excluded_labels: Vec<String>,
    /// Labels which promote an issue ahead of other candidates.
    pub launch_labels: Vec<String>,
    /// Maximum number of candidates to return; `0` means no limit.
    pub max: usize,
}

/// An eligible tracker issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub issue: Issue,
}

/// Select open issues, excluding held, attempted, branched, blocked, and
/// actively dispatched work. Results sort by launch label, priority, then
/// newest tracker update.
pub fn select_candidates(
    issues: &[Issue],
    attempted: &HashSet<String>,
    held: &HashSet<String>,
    existing_lane_branches: &HashSet<String>,
    active_dispatches: &HashSet<String>,
    filters: &CandidateFilters,
) -> Vec<Candidate> {
    let mut candidates: Vec<Candidate> = issues
        .iter()
        .filter(|issue| issue.status.is_active())
        .filter(|issue| issue.blocked_by.is_empty())
        .filter(|issue| {
            filters
                .key_prefix
                .as_ref()
                .is_none_or(|prefix| issue.number.starts_with(prefix) || issue.id.ends_with(prefix))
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

    candidates.sort_by(|left, right| {
        let left_launch = has_any_label(&left.issue, &filters.launch_labels);
        let right_launch = has_any_label(&right.issue, &filters.launch_labels);
        right_launch
            .cmp(&left_launch)
            .then_with(|| {
                priority_rank(left.issue.priority).cmp(&priority_rank(right.issue.priority))
            })
            .then_with(|| right.issue.updated_at_ms.cmp(&left.issue.updated_at_ms))
            .then_with(|| left.issue.id.cmp(&right.issue.id))
    });
    if filters.max > 0 {
        candidates.truncate(filters.max);
    }
    candidates
}

/// Bound untrusted tracker text and remove terminal controls before using it
/// as agent prompt input. Newlines and tabs remain useful in issue bodies.
pub fn sanitize_issue_body(body: &str) -> String {
    body.chars()
        .filter(|ch| !ch.is_control() || *ch == '\n' || *ch == '\t')
        .take(12_000)
        .collect()
}

fn has_any_label(issue: &Issue, labels: &[String]) -> bool {
    labels.iter().any(|label| has_label(issue, label))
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

fn priority_rank(priority: IssuePriority) -> u8 {
    match priority {
        IssuePriority::Urgent => 0,
        IssuePriority::High => 1,
        IssuePriority::Medium => 2,
        IssuePriority::Low => 3,
        IssuePriority::None => 4,
    }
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
    fn candidates_sort_launch_then_priority_then_newest() {
        let issues = [
            issue("THE-1", IssuePriority::Urgent, 10, &[]),
            issue("THE-2", IssuePriority::High, 20, &["launch"]),
            issue("THE-3", IssuePriority::High, 30, &["launch"]),
        ];
        let filters = CandidateFilters {
            launch_labels: vec!["Launch".into()],
            ..Default::default()
        };
        let selected = select_candidates(&issues, &empty(), &empty(), &empty(), &empty(), &filters);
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
            &CandidateFilters::default(),
        );
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].issue.number, "THE-6");
    }

    #[test]
    fn candidate_filters_apply_prefix_labels_status_and_limit() {
        let issues = [
            issue("THE-1", IssuePriority::High, 10, &["ready"]),
            issue("OTHER-2", IssuePriority::Urgent, 20, &["ready"]),
            issue("THE-3", IssuePriority::Urgent, 30, &["skip"]),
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
        let selected = select_candidates(&issues, &empty(), &empty(), &empty(), &empty(), &filters);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].issue.number, "THE-1");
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
