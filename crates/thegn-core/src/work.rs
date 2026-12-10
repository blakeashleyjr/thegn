//! Unified "My Work" domain types — the cross-repo, cross-tool actionable feed.
//!
//! A `WorkRow` flattens an assigned issue (any provider), a pull request
//! awaiting the user's attention, or a high-priority notification into one
//! sortable record. The aggregator (host side) builds these from the issue
//! router + `gh search` + the notification inbox; they round-trip through the
//! `my_work_cache` DB row and feed the `Mine` panel section.

use serde::{Deserialize, Serialize};

/// Cache-scope sentinel for the cross-repo "all repos" feed (the toggle view),
/// distinct from any real repo-root path used for the default repo-scoped feed.
pub const ALL_SCOPE: &str = "*";

/// Which actionable bucket a row belongs to — the section's grouped headers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkGroup {
    /// An issue assigned to me, across any tracker.
    #[default]
    Assigned,
    /// A pull request requesting my review.
    ReviewRequested,
    /// My open PRs, plus mentions / blocker-resolved notifications.
    NeedsAttention,
}

impl WorkGroup {
    pub fn label(self) -> &'static str {
        match self {
            WorkGroup::Assigned => "Assigned to me",
            WorkGroup::ReviewRequested => "Review requested",
            WorkGroup::NeedsAttention => "Needs attention",
        }
    }

    /// Display order (lower sorts first).
    pub fn order(self) -> u8 {
        match self {
            WorkGroup::ReviewRequested => 0, // reviewing others unblocks them — first
            WorkGroup::NeedsAttention => 1,
            WorkGroup::Assigned => 2,
        }
    }
}

/// The underlying entity a row points at.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkKind {
    #[default]
    Issue,
    Pr,
    Notification,
}

/// One actionable row in the unified "My Work" feed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkRow {
    pub group: WorkGroup,
    pub kind: WorkKind,
    /// Provider slug for the sigil: `"linear" | "github" | "jira"` (`""` = none).
    pub provider: String,
    /// Human-readable key/number, e.g. `"ABC-12"`, `"#42"`.
    pub number: String,
    pub title: String,
    /// `owner/repo` (PRs) or tracker scope; `""` when not applicable.
    #[serde(default)]
    pub repo: String,
    pub url: String,
    /// Sort weight within a group (higher = more urgent / more recent).
    #[serde(default)]
    pub urgency: u8,
    /// `"<provider>:<key>"` when this row maps to a tracked issue — enables
    /// branch-from-issue and worktree linkage.
    #[serde(default)]
    pub issue_id: Option<String>,
    /// Provider-suggested branch name, when known.
    #[serde(default)]
    pub branch_hint: Option<String>,
    /// The worktree this row is already linked to, if any (jump target).
    #[serde(default)]
    pub worktree_path: Option<String>,
    /// Local workspace root used to branch this row in the correct repo.
    #[serde(default)]
    pub repo_root: Option<String>,
    /// The tracker account that produced this issue row (from `Issue.account`);
    /// `None` for PRs, notifications and older caches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Tracker integration URLs attached to this issue (for repo inference).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub integration_urls: Vec<String>,
}

impl WorkRow {
    /// Whether this row already has a worktree to jump into (vs. needing one
    /// created via branch-from-issue).
    pub fn is_linked(&self) -> bool {
        self.worktree_path.as_deref().is_some_and(|p| !p.is_empty())
    }
}

/// The cached "My Work" feed for one scope: the rows plus an optional note the
/// aggregator wants surfaced in the panel (e.g. "repo scope unavailable — no
/// `origin` remote"). This is the `my_work_cache` JSON shape; older rows were a
/// bare `Vec<WorkRow>`, which [`MyWorkFeed::from_cache_json`] still accepts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MyWorkFeed {
    pub rows: Vec<WorkRow>,
    #[serde(default)]
    pub note: String,
    /// Origin identity captured by the producer. `cache_version` distinguishes
    /// a sampled absent origin from an unstamped legacy feed.
    #[serde(default)]
    pub source_repo: Option<crate::forge::model::ForgeRepoIdentity>,
    /// Version 1 distinguishes a freshly sampled absent origin from legacy
    /// rows that never recorded repository provenance.
    #[serde(default)]
    pub cache_version: u8,
    /// Exact tracker rows supported by local repo evidence.
    #[serde(default)]
    pub issue_scope: Option<Vec<crate::issue::IssueRef>>,
    /// Accounts whose effective repo pin already defines their scope.
    #[serde(default)]
    pub issue_scope_accounts: Vec<String>,
}

impl MyWorkFeed {
    /// Scope cached rows without hiding local tracker work in a repository
    /// that has no origin. The global feed deliberately retains mixed origins.
    #[must_use]
    pub fn for_scope(
        mut self,
        origin: Option<&crate::forge::model::ForgeRepoIdentity>,
        all: bool,
    ) -> Self {
        if all {
            return self;
        }
        if self.cache_version == 0 || self.source_repo.as_ref() != origin {
            self.rows.clear();
            self.note.clear();
        } else {
            if self.cache_version == 1 && self.issue_scope.is_none() {
                self.note = append_note(
                    &self.note,
                    "issues from all teams · set [issues.linear] team_id in .thegn.toml",
                );
            }
            if let Some(issue_refs) = &self.issue_scope {
                let issue_scope_accounts = &self.issue_scope_accounts;
                self.rows.retain(|row| {
                    row.kind != WorkKind::Issue
                        || row.provider == "github"
                        || row.account.as_ref().is_some_and(|account| {
                            row.issue_id.as_ref().is_some_and(|id| {
                                issue_refs.iter().any(|issue_ref| {
                                    issue_ref.provider == row.provider.as_str()
                                        && issue_ref.account == account.as_str()
                                        && issue_ref.id == id.as_str()
                                })
                            })
                        })
                        || row
                            .account
                            .as_ref()
                            .is_some_and(|account| issue_scope_accounts.contains(account))
                        || origin.is_some_and(|origin| {
                            row.integration_urls.iter().any(|url| {
                                crate::forge::model::repo_identity_from_pr_url(url)
                                    .or_else(|| {
                                        crate::forge::model::repo_identity_from_remote_url(url)
                                    })
                                    .is_some_and(|linked| linked.matches(origin))
                            })
                        })
                });
                self.note = append_note(&self.note, "issues scoped by repository history");
            }
            self.rows.retain(|row| {
                row.kind != WorkKind::Pr
                    || origin.is_some_and(|expected| {
                        crate::forge::model::pr_url_in_repo_identity(&row.url, expected)
                    })
            });
        }
        self
    }

    /// Parse a cache row, accepting both the current wrapper shape and the
    /// legacy bare-`Vec<WorkRow>` shape (pre-note caches keep working).
    pub fn from_cache_json(json: &str) -> Option<MyWorkFeed> {
        if let Ok(feed) = serde_json::from_str::<MyWorkFeed>(json) {
            return Some(feed);
        }
        serde_json::from_str::<Vec<WorkRow>>(json)
            .ok()
            .map(|rows| MyWorkFeed {
                rows,
                note: String::new(),
                source_repo: None,
                cache_version: 0,
                issue_scope: None,
                issue_scope_accounts: Vec::new(),
            })
    }
}

fn append_note(current: &str, addition: &str) -> String {
    if current.is_empty() {
        addition.to_string()
    } else {
        format!("{current} · {addition}")
    }
}

/// Sort rows into their display order: by group, then urgency (desc), then
/// number for stability.
pub fn sort_rows(rows: &mut [WorkRow]) {
    rows.sort_by(|a, b| {
        a.group
            .order()
            .cmp(&b.group.order())
            .then(b.urgency.cmp(&a.urgency))
            .then(a.number.cmp(&b.number))
            .then(a.account.cmp(&b.account))
    });
}

#[cfg(test)]
mod spec {
    use super::*;

    #[test]
    fn group_order_puts_review_first_assigned_last() {
        assert!(WorkGroup::ReviewRequested.order() < WorkGroup::NeedsAttention.order());
        assert!(WorkGroup::NeedsAttention.order() < WorkGroup::Assigned.order());
    }

    #[test]
    fn is_linked_reflects_worktree_path() {
        let mut row = WorkRow::default();
        assert!(!row.is_linked());
        row.worktree_path = Some(String::new());
        assert!(!row.is_linked());
        row.worktree_path = Some("/tmp/wt".into());
        assert!(row.is_linked());
    }

    #[test]
    fn sort_groups_then_urgency_then_number() {
        let mut rows = vec![
            WorkRow {
                group: WorkGroup::Assigned,
                number: "ABC-2".into(),
                urgency: 5,
                ..Default::default()
            },
            WorkRow {
                group: WorkGroup::ReviewRequested,
                number: "#9".into(),
                urgency: 1,
                ..Default::default()
            },
            WorkRow {
                group: WorkGroup::Assigned,
                number: "ABC-1".into(),
                urgency: 9,
                ..Default::default()
            },
        ];
        sort_rows(&mut rows);
        // Review-requested group first, then assigned sorted by urgency desc.
        assert_eq!(rows[0].group, WorkGroup::ReviewRequested);
        assert_eq!(rows[1].number, "ABC-1"); // urgency 9 before 5
        assert_eq!(rows[2].number, "ABC-2");
    }

    #[test]
    fn work_row_roundtrips_through_serde() {
        let row = WorkRow {
            group: WorkGroup::ReviewRequested,
            kind: WorkKind::Pr,
            provider: "github".into(),
            number: "#42".into(),
            title: "Fix the bug".into(),
            repo: "acme/widget".into(),
            url: "https://github.com/acme/widget/pull/42".into(),
            urgency: 3,
            issue_id: None,
            branch_hint: None,
            worktree_path: Some("/tmp/wt".into()),
            repo_root: Some("/tmp/repo".into()),
            account: None,
            integration_urls: Vec::new(),
        };
        let json = serde_json::to_string(&row).unwrap();
        let back: WorkRow = serde_json::from_str(&json).unwrap();
        assert_eq!(row, back);
    }

    #[test]
    fn account_field_is_optional_and_omitted_when_none() {
        let row = WorkRow::default();
        let json = serde_json::to_value(&row).unwrap();
        assert!(json.get("account").is_none());

        let row = WorkRow {
            account: Some("work".into()),
            ..Default::default()
        };
        let json = serde_json::to_string(&row).unwrap();
        let back: WorkRow = serde_json::from_str(&json).unwrap();
        assert_eq!(back.account.as_deref(), Some("work"));

        let legacy = r#"{"group":"assigned","kind":"issue","provider":"linear",
            "number":"ABC-1","title":"t","url":"u"}"#;
        let back: WorkRow = serde_json::from_str(legacy).unwrap();
        assert_eq!(back.account, None);
    }

    #[test]
    fn account_breaks_sort_ties_deterministically() {
        let mut rows = vec![
            WorkRow {
                number: "ENG-1".into(),
                account: Some("work".into()),
                ..Default::default()
            },
            WorkRow {
                number: "ENG-1".into(),
                account: Some("home".into()),
                ..Default::default()
            },
        ];
        sort_rows(&mut rows);
        assert_eq!(rows[0].account.as_deref(), Some("home"));
    }

    #[test]
    fn work_row_without_repo_root_parses() {
        let json = r#"{"group":"assigned","kind":"issue","provider":"linear","number":"ABC-1","title":"Issue","repo":"","url":"","urgency":0,"issue_id":null,"branch_hint":null,"worktree_path":null}"#;
        let row: WorkRow = serde_json::from_str(json).unwrap();
        assert_eq!(row.repo_root, None);
    }

    #[test]
    fn feed_roundtrips_and_accepts_legacy_bare_rows() {
        let feed = MyWorkFeed {
            rows: vec![WorkRow {
                number: "#1".into(),
                ..Default::default()
            }],
            note: "repo scope unavailable".into(),
            source_repo: None,
            cache_version: 0,
            issue_scope: None,
            issue_scope_accounts: Vec::new(),
        };
        let json = serde_json::to_string(&feed).unwrap();
        assert_eq!(MyWorkFeed::from_cache_json(&json), Some(feed));

        // Legacy caches stored a bare Vec<WorkRow>; still parse, empty note.
        let legacy = r##"[{"group":"assigned","kind":"issue","provider":"github",
            "number":"#2","title":"t","url":"u"}]"##;
        let feed = MyWorkFeed::from_cache_json(legacy).unwrap();
        assert_eq!(feed.rows.len(), 1);
        assert!(feed.note.is_empty());

        // Garbage parses to None, not a panic.
        assert_eq!(MyWorkFeed::from_cache_json("not json"), None);
    }

    #[test]
    fn repo_scope_filters_tracker_accounts_by_exact_inferred_issue_refs() {
        let origin =
            crate::forge::model::repo_identity_from_remote_url("https://github.com/acme/repo")
                .unwrap();
        let row = |account: &str, number: &str| WorkRow {
            kind: WorkKind::Issue,
            provider: "linear".into(),
            number: number.into(),
            issue_id: Some(format!("linear:{number}")),
            account: Some(account.into()),
            ..Default::default()
        };
        let scope = vec![
            crate::issue::IssueRef::new("linear", "blakeashleyjr", "linear:THE-3036").unwrap(),
        ];
        let feed = MyWorkFeed {
            rows: vec![row("blakeashleyjr", "THE-3036"), row("ageless", "AGE-22")],
            source_repo: Some(origin.clone()),
            cache_version: 1,
            issue_scope: Some(scope),
            ..Default::default()
        };

        let scoped = feed.clone().for_scope(Some(&origin), false);
        assert_eq!(scoped.rows.len(), 1);
        assert_eq!(scoped.rows[0].account.as_deref(), Some("blakeashleyjr"));
        assert!(scoped.note.contains("repository history"));
        assert_eq!(feed.for_scope(Some(&origin), true).rows.len(), 2);
    }

    #[test]
    fn explicit_account_scope_survives_other_account_inferred_evidence() {
        let origin =
            crate::forge::model::repo_identity_from_remote_url("https://github.com/acme/repo")
                .unwrap();
        let make_row = |account: &str, key: &str| WorkRow {
            kind: WorkKind::Issue,
            provider: "linear".into(),
            number: key.into(),
            issue_id: Some(format!("linear:{key}")),
            account: Some(account.into()),
            ..Default::default()
        };
        let feed = MyWorkFeed {
            rows: vec![
                make_row("the-account", "THE-1"),
                make_row("age-account", "AGE-1"),
            ],
            source_repo: Some(origin.clone()),
            cache_version: 2,
            issue_scope: Some(vec![
                crate::issue::IssueRef::new("linear", "the-account", "linear:THE-1").unwrap(),
            ]),
            issue_scope_accounts: vec!["age-account".into()],
            ..Default::default()
        };
        let scoped = feed.for_scope(Some(&origin), false);
        assert_eq!(scoped.rows.len(), 2);
        assert!(
            scoped
                .rows
                .iter()
                .any(|row| row.account.as_deref() == Some("age-account"))
        );
    }

    #[test]
    fn version_one_cache_without_issue_scope_gets_unscoped_notice() {
        let origin =
            crate::forge::model::repo_identity_from_remote_url("https://github.com/acme/repo")
                .unwrap();
        let json = serde_json::json!({
            "rows": [{
                "group": "assigned",
                "kind": "issue",
                "provider": "linear",
                "number": "THE-1",
                "title": "",
                "url": "https://linear.app/acme/issue/THE-1"
            }],
            "note": "",
            "source_repo": origin,
            "cache_version": 1
        })
        .to_string();
        let feed = MyWorkFeed::from_cache_json(&json).unwrap();
        let scoped = feed.for_scope(Some(&origin), false);
        assert_eq!(scoped.rows.len(), 1);
        assert!(scoped.note.contains("issues from all teams"));
        assert!(scoped.note.contains("[issues.linear] team_id"));
    }

    #[test]
    fn repo_scope_keeps_linked_numeric_issue_and_rejects_other_provider_prefix_collision() {
        let origin =
            crate::forge::model::repo_identity_from_remote_url("https://github.com/acme/repo")
                .unwrap();
        let linked = WorkRow {
            kind: WorkKind::Issue,
            provider: "kaneo".into(),
            number: "42".into(),
            issue_id: Some("kaneo:42".into()),
            account: Some("tasks".into()),
            ..Default::default()
        };
        let collision = WorkRow {
            kind: WorkKind::Issue,
            provider: "jira".into(),
            number: "THE-3036".into(),
            issue_id: Some("jira:THE-3036".into()),
            account: Some("jira".into()),
            ..Default::default()
        };
        let scope = vec![crate::issue::IssueRef::new("kaneo", "tasks", "kaneo:42").unwrap()];
        let feed = MyWorkFeed {
            rows: vec![linked, collision],
            source_repo: Some(origin.clone()),
            cache_version: 2,
            issue_scope: Some(scope),
            ..Default::default()
        };
        let scoped = feed.for_scope(Some(&origin), false);
        assert_eq!(scoped.rows.len(), 1);
        assert_eq!(scoped.rows[0].number, "42");
    }

    #[test]
    fn repo_scope_matches_linear_integration_urls_to_origin_identity() {
        let origin =
            crate::forge::model::repo_identity_from_remote_url("https://github.com/acme/repo")
                .unwrap();
        let row = WorkRow {
            kind: WorkKind::Issue,
            provider: "linear".into(),
            number: "THE-7".into(),
            issue_id: Some("linear:THE-7".into()),
            account: Some("work".into()),
            integration_urls: vec!["https://github.com/acme/repo/pull/7".into()],
            ..Default::default()
        };
        let feed = MyWorkFeed {
            rows: vec![row],
            source_repo: Some(origin.clone()),
            cache_version: 2,
            issue_scope: Some(Vec::new()),
            ..Default::default()
        };
        assert_eq!(feed.clone().for_scope(Some(&origin), false).rows.len(), 1);
        let other =
            crate::forge::model::repo_identity_from_remote_url("https://github.com/acme/other")
                .unwrap();
        assert!(feed.for_scope(Some(&other), false).rows.is_empty());
    }

    #[test]
    fn legacy_rows_without_extension_fields_deserialize() {
        // A minimal row (older cache shape) still loads via serde defaults.
        let json = r#"{"group":"assigned","kind":"issue","provider":"linear",
            "number":"ABC-1","title":"t","url":"u"}"#;
        let row: WorkRow = serde_json::from_str(json).unwrap();
        assert_eq!(row.group, WorkGroup::Assigned);
        assert_eq!(row.urgency, 0);
        assert!(row.issue_id.is_none());
        assert!(row.repo.is_empty());
    }
}
