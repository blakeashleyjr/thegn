//! Read-only issue and queue DTOs plus action eligibility decisions.

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QueueRow {
    pub id: String,
    pub title: String,
    pub state: String,
    pub detail: Option<String>,
    pub can_add: bool,
    pub can_retry: bool,
    pub can_land: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueAction {
    Add,
    Retry,
    Land,
    Disabled,
}

pub fn queue_action(row: &QueueRow, action: QueueAction) -> QueueAction {
    let enabled = match action {
        QueueAction::Add => row.can_add,
        QueueAction::Retry => row.can_retry,
        QueueAction::Land => row.can_land,
        QueueAction::Disabled => false,
    };
    if enabled {
        action
    } else {
        QueueAction::Disabled
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Issue {
    pub id: String,
    pub title: String,
    pub status: String,
    pub assignee: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct QueuesState {
    pub merge_queue: Vec<QueueRow>,
    pub pr_queue: Vec<QueueRow>,
    pub issues: Vec<Issue>,
    pub unavailable: Option<String>,
    /// `Some(false)` is an explicit daemon response that the PR queue is not configured.
    pub pr_queue_configured: Option<bool>,
}

impl QueuesState {
    pub fn hash_into(&self, h: &mut crate::ui::hash::InputHasher) {
        h.put(&self.unavailable);
        h.put(&self.pr_queue_configured);
        for r in self.merge_queue.iter().chain(&self.pr_queue) {
            h.put(&r.id)
                .put(&r.title)
                .put(&r.state)
                .put(&r.detail)
                .put(&r.can_add)
                .put(&r.can_retry)
                .put(&r.can_land);
        }
        for i in &self.issues {
            h.put(&i.id).put(&i.title).put(&i.status).put(&i.assignee);
        }
    }
}

/// State shown when a daemon has not advertised the proposed review topics.
pub fn availability(features: &[String], needed: &str) -> &'static str {
    if features.iter().any(|f| f == needed) {
        "available on this daemon"
    } else {
        "not available on this daemon"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_mutations_follow_row_permissions() {
        let row = QueueRow {
            can_retry: true,
            ..QueueRow::default()
        };
        assert_eq!(queue_action(&row, QueueAction::Retry), QueueAction::Retry);
        assert_eq!(queue_action(&row, QueueAction::Land), QueueAction::Disabled);
    }

    #[test]
    fn missing_capability_has_an_explicit_unavailable_state() {
        assert_eq!(
            availability(&[], "review.v1"),
            "not available on this daemon"
        );
        assert_eq!(
            availability(&["review.v1".into()], "review.v1"),
            "available on this daemon"
        );
    }
}
