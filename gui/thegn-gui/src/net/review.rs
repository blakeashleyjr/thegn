//! GUI-owned review topic data. `live::views` is the only wire DTO adapter.

use crate::surfaces::{
    checks::Check,
    pr::PullRequest,
    queues::{Issue, QueueRow},
};

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ReviewSnapshot {
    pub base: String,
    pub head_oid: String,
    pub mergeability: Option<String>,
    pub labels: Vec<String>,
    pub body: Option<String>,
    pub reviews: Vec<ReviewSubmission>,
    pub comments: Vec<ReviewComment>,
    pub threads: Vec<ReviewThread>,
    pub conversation_fetched_at: i64,
    pub truncated: bool,
    pub pull_request: Option<PullRequest>,
    pub checks: Vec<Check>,
    pub merge_queue: Vec<QueueRow>,
    pub pr_queue: Vec<QueueRow>,
    pub issues: Vec<Issue>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ReviewComment {
    pub id: String,
    pub author: String,
    pub body: String,
    pub created_at: String,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ReviewSubmission {
    pub author: String,
    pub state: String,
    pub body: String,
    pub submitted_at: String,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ReviewThread {
    pub id: String,
    pub path: String,
    pub line: Option<u64>,
    pub resolved: bool,
    pub comments: Vec<ReviewComment>,
}

/// Feature name advertised by daemons that publish `panel:<id>:review`.
pub const FEATURE: &str = thegn_proto::features::FEATURE_REVIEW_V1;
