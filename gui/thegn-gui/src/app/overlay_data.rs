//! Freshness and data access for read-only topic overlays.

use crate::net::Topic;
use crate::net::facts::{MetricsFacts, UsageFacts};
use thegn_proto::view::{PipelineView, SharesView};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TopicSnapshot<T> {
    pub data: Option<T>,
    pub stale: Option<bool>,
    pub stale_since_ms: Option<u64>,
}

/// What every surface says when the daemon's newest body of its topic could
/// not be decoded. It is neither "loading" nor "empty": the data exists.
pub const UNREADABLE_TEXT: &str = "This data could not be read (newer daemon?)";

pub fn refusal_for(topic: &str, notice: Option<&str>) -> Option<String> {
    let notice = notice?;
    let needle = format!("forbidden_topic:{topic}");
    notice
        .contains(needle.as_str())
        .then(|| refusal_message(topic))
}

fn refusal_message(topic: &str) -> String {
    if topic == "notifications" {
        return "This pairing cannot read notifications. Re-pair with --allow-topic notifications."
            .into();
    }
    if topic == "pipeline" || topic == "shares" {
        return format!("This pairing cannot read {topic}. Re-pair with --allow-topic {topic}.");
    }
    format!(
        "This pairing is not allowed to read the {topic} topic. Check the daemon's topic access policy."
    )
}

impl crate::app::App {
    pub(crate) fn topic_refusal(&self, topic: &str) -> Option<String> {
        let refused = match topic {
            "usage" => self.refused_topics.contains(&Topic::Usage),
            "metrics" => self.refused_topics.contains(&Topic::Metrics),
            "notifications" => self.refused_topics.contains(&Topic::Notifications),
            "pipeline" => self.refused_topics.contains(&Topic::Pipeline),
            "shares" => self.refused_topics.contains(&Topic::Shares),
            _ => false,
        };
        // A refusal and an unreadable body are different things; the
        // notification inbox words both as the reason it is unavailable, so it
        // alone folds the second into this.
        let unreadable = topic == "notifications" && self.topic_unreadable(topic);
        refused
            .then(|| refusal_message(topic))
            .or_else(|| unreadable.then(|| UNREADABLE_TEXT.to_string()))
    }

    /// Whether the daemon's newest body of the named topic could not be
    /// decoded (a daemon newer than this build). Distinct from a refusal.
    pub(crate) fn topic_unreadable(&self, topic: &str) -> bool {
        let topic = match topic {
            "usage" => Topic::Usage,
            "metrics" => Topic::Metrics,
            "notifications" => Topic::Notifications,
            "pipeline" => Topic::Pipeline,
            "shares" => Topic::Shares,
            _ => return false,
        };
        self.store.unreadable(&topic)
    }

    /// Whether the newest body of any of `worktree`'s panel topics could not
    /// be decoded.
    pub(crate) fn panel_unreadable(&self, worktree: &str) -> bool {
        use crate::net::PanelSection::{Ci, Git, Pr, Review, Whole};
        [Whole, Git, Pr, Ci, Review].into_iter().any(|section| {
            self.store.unreadable(&Topic::Panel {
                worktree: worktree.to_owned(),
                section,
            })
        })
    }

    /// The daemon's newest body of `topic` could not be decoded. The user is
    /// told once per topic (until a readable body arrives); the surface itself
    /// says so where it would otherwise load or show nothing, and what was
    /// held before stays, marked stale.
    pub(super) fn on_view_unreadable(&mut self, topic: &Topic) {
        if self.told_unreadable.insert(topic.clone()) {
            // A panel topic is named by its worktree's path: say "panel".
            let what = match topic {
                Topic::Panel { .. } => "panel".to_string(),
                other => other.to_string(),
            };
            self.notify(
                crate::surfaces::toast::Level::Warn,
                &format!("{what}: {UNREADABLE_TEXT}"),
            );
        }
        if let Topic::Panel { worktree, .. } = topic {
            // Show the last readable copy's staleness; nothing held reads as
            // unreadable rather than as a spinner (the panel view decides).
            let shown =
                self.panel_visible && self.panel_worktree().as_deref() == Some(worktree.as_str());
            if shown {
                self.damage.chrome = true;
            }
        }
        self.damage.chrome = true;
        self.damage.statusbar = true;
        self.input_chrome();
    }
    pub(crate) fn usage_snapshot(&self) -> TopicSnapshot<UsageFacts> {
        self.topic_snapshot(Topic::Usage, self.store.usage().cloned())
    }

    pub(crate) fn metrics_snapshot(&self) -> TopicSnapshot<MetricsFacts> {
        self.topic_snapshot(Topic::Metrics, self.store.metrics().cloned())
    }

    pub(crate) fn pipeline_snapshot(&self) -> TopicSnapshot<PipelineView> {
        self.topic_snapshot(Topic::Pipeline, self.store.pipeline().cloned())
    }

    pub(crate) fn shares_snapshot(&self) -> TopicSnapshot<SharesView> {
        self.topic_snapshot(Topic::Shares, self.store.shares().cloned())
    }

    fn topic_snapshot<T>(&self, topic: Topic, data: Option<T>) -> TopicSnapshot<T> {
        TopicSnapshot {
            stale: self.store.stale(&topic),
            stale_since_ms: self.store.stale_since_ms(&topic),
            data,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_matching_forbidden_topic_becomes_an_overlay_message() {
        assert!(refusal_for("usage", Some("refused (forbidden_topic:usage): denied")).is_some());
        assert!(refusal_for("metrics", Some("refused (forbidden_topic:usage): denied")).is_none());
        assert!(
            refusal_for(
                "notifications",
                Some("refused (forbidden_topic:notifications): denied")
            )
            .is_some_and(|message| message.contains("--allow-topic notifications"))
        );
        assert!(refusal_for("usage", Some("connection dropped")).is_none());
    }
}
