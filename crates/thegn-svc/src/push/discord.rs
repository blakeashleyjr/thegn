//! Discord incoming-webhook provider and envelope shaping.

use std::time::Duration;

use thegn_core::config::PushKind;
use thegn_core::config_push::PushSinkConfig;
use thegn_core::notification::Priority;
use thegn_core::notification_render::{
    MarkdownFlavor, RenderedNotification, truncate_chars, truncate_escaped,
};
use thegn_core::seam::{Availability, BoxFuture, ProbeReport};

use super::{
    PushError, PushMessage, PushProvider, caps_for, classify_response, legacy_rendered,
    resolve_endpoint, transport_error,
};

const PUBLISH_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ATTEMPTS: u32 = 3;
const RETRY_BACKOFF: Duration = Duration::from_millis(400);
pub const DISCORD_MESSAGE_LIMIT: usize = 2_000;
/// Discord rejects an embed whose title exceeds 256 characters.
pub const DISCORD_EMBED_TITLE_LIMIT: usize = 256;

/// Build a valid Discord incoming-webhook JSON envelope. `content` is bounded
/// by visible Unicode scalar values, including the marker.
pub fn payload(notification: &RenderedNotification) -> serde_json::Value {
    serde_json::json!({
        "content": truncate_escaped(
        &notification.message,
        DISCORD_MESSAGE_LIMIT,
        "…",
        MarkdownFlavor::Discord,
    ),
        // Notification text can originate from issue/forge content. Incoming
        // webhooks parse @everyone/@here and user/role mentions by default;
        // outbound alerts must never turn untrusted text into a broadcast.
        "allowed_mentions": { "parse": [] },
        "embeds": [{
            "title": truncate_chars(&notification.title, DISCORD_EMBED_TITLE_LIMIT, "…"),
            "color": priority_color(notification.priority),
        }]
    })
}

fn bounded_content(message: &str) -> String {
    let truncated = truncate_chars(message, DISCORD_MESSAGE_LIMIT, "…");
    if message.chars().count() <= DISCORD_MESSAGE_LIMIT {
        return truncated;
    }
    let mut prefix = truncated
        .strip_suffix('…')
        .unwrap_or(&truncated)
        .to_string();
    let trailing_backslashes = prefix.chars().rev().take_while(|&c| c == '\\').count();
    if trailing_backslashes % 2 == 1 {
        prefix.pop();
    }
    format!("{prefix}…")
}

pub fn priority_color(priority: Priority) -> u32 {
    match priority {
        Priority::Info => 0x6B7280,
        Priority::Notice => 0x3498DB,
        Priority::Alert => 0xED4245,
    }
}

pub struct DiscordPublisher {
    url: String,
    client: reqwest::Client,
    /// Re-attempts this provider actually made (reported to the delivery view).
    retries: std::sync::atomic::AtomicU64,
}

impl DiscordPublisher {
    pub fn new(cfg: &PushSinkConfig) -> Result<Self, PushError> {
        Ok(Self {
            url: resolve_endpoint(&cfg.url)?,
            client: crate::provider::provider_http_client(),
            retries: std::sync::atomic::AtomicU64::new(0),
        })
    }

    pub fn from_url(url: &str) -> Result<Self, PushError> {
        if !super::valid_endpoint(url) {
            return Err(PushError::Other(
                "webhook endpoint is not a valid HTTP URL".into(),
            ));
        }
        Ok(Self {
            url: url.into(),
            client: crate::provider::provider_http_client(),
            retries: std::sync::atomic::AtomicU64::new(0),
        })
    }

    async fn post_once(&self, notification: &RenderedNotification) -> Result<(), PushError> {
        let response = self
            .client
            .post(&self.url)
            .timeout(PUBLISH_TIMEOUT)
            .json(&payload(notification))
            .send()
            .await
            .map_err(|error| transport_error(&error))?;
        if response.status().is_success() {
            Ok(())
        } else {
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok());
            Err(classify_response(response.status(), retry_after))
        }
    }

    async fn publish_inner(&self, notification: &RenderedNotification) -> Result<(), PushError> {
        let mut last = PushError::Other("no attempt made".into());
        for attempt in 0..MAX_ATTEMPTS {
            if attempt > 0 {
                self.retries
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            match self.post_once(notification).await {
                Ok(()) => return Ok(()),
                Err(error @ PushError::Transient(_)) => {
                    last = error;
                    if attempt + 1 < MAX_ATTEMPTS {
                        tokio::time::sleep(RETRY_BACKOFF * (attempt + 1)).await;
                    }
                }
                Err(error @ PushError::RateLimited(delay)) => {
                    last = error;
                    if attempt + 1 < MAX_ATTEMPTS {
                        tokio::time::sleep(delay).await;
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Err(last)
    }
}

impl PushProvider for DiscordPublisher {
    fn kind(&self) -> PushKind {
        PushKind::Discord
    }

    fn retries_made(&self) -> u64 {
        self.retries.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn publish<'a>(&'a self, msg: &'a PushMessage) -> BoxFuture<'a, Result<(), PushError>> {
        let notification = legacy_rendered(msg, MarkdownFlavor::Discord);
        Box::pin(async move { self.publish_inner(&notification).await })
    }

    fn publish_rendered<'a>(
        &'a self,
        notification: &'a RenderedNotification,
    ) -> BoxFuture<'a, Result<(), PushError>> {
        Box::pin(async move { self.publish_inner(notification).await })
    }

    fn caps(&self) -> super::PushCaps {
        caps_for(PushKind::Discord)
    }

    fn probe(&self) -> ProbeReport {
        ProbeReport::new("push", "discord", Availability::Ready)
            .with_caps(&self.caps())
            .note("secret: resolved")
            .note(format!(
                "markdown: {}",
                super::flavor_for(PushKind::Discord)
            ))
            .note("dry-run: POST shape ready")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::notification::NotificationKind;

    fn notification(message: &str) -> RenderedNotification {
        RenderedNotification {
            kind: NotificationKind::TestFailed,
            priority: Priority::Alert,
            source: "source".into(),
            worktree: "worktree".into(),
            timestamp: 7,
            title: "tests failed".into(),
            message: message.into(),
        }
    }

    #[test]
    fn payload_is_visible_unicode_bounded() {
        let value = payload(&notification(&"界".repeat(2_005)));
        let content = value["content"].as_str().unwrap();
        assert_eq!(content.chars().count(), DISCORD_MESSAGE_LIMIT);
        assert!(content.ends_with('…'));
        assert_eq!(value["allowed_mentions"]["parse"], serde_json::json!([]));
        assert_eq!(priority_color(Priority::Alert), 0xED4245);
    }

    #[test]
    fn payload_bounds_embed_title() {
        let mut long = notification("body");
        long.title = "界".repeat(DISCORD_EMBED_TITLE_LIMIT + 10);
        let value = payload(&long);
        let title = value["embeds"][0]["title"].as_str().unwrap();
        assert_eq!(title.chars().count(), DISCORD_EMBED_TITLE_LIMIT);
        assert!(title.ends_with('…'));
        assert_eq!(
            payload(&notification("x"))["embeds"][0]["title"],
            "tests failed"
        );
    }

    #[test]
    fn legacy_publish_empty_body_falls_back_to_title() {
        let msg = PushMessage {
            title: "thegn".into(),
            body: String::new(),
            priority: Priority::Notice,
            tags: Vec::new(),
        };
        let value = payload(&legacy_rendered(&msg, MarkdownFlavor::Discord));
        assert_eq!(value["content"], "thegn");
    }

    #[test]
    fn payload_truncation_keeps_discord_escape_pairs_intact() {
        use thegn_core::notification_render::render;

        let body = format!("{}[example]", "a".repeat(1_991));
        let rendered = render(
            NotificationKind::InboxItem,
            Priority::Notice,
            &body,
            "source",
            "worktree",
            7,
            MarkdownFlavor::Discord,
        );
        let value = payload(&rendered);
        let content = value["content"].as_str().unwrap();
        assert_eq!(content, format!("Inbox: {}…", "a".repeat(1_991)));
        assert!(content.chars().count() <= DISCORD_MESSAGE_LIMIT);
        assert!(!content.ends_with("\\…"));
    }

    #[test]
    fn direct_url_errors_are_redacted() {
        let error = match DiscordPublisher::from_url("not a URL") {
            Ok(_) => panic!("invalid URL accepted"),
            Err(error) => error,
        };
        assert!(!error.to_string().contains("not a URL"));
    }

    #[test]
    fn payload_truncation_does_not_escape_the_marker() {
        // Regression: a cut after the `\\` of `\\*` left a lone backslash
        // that escaped the `…` marker.
        let message = format!("{}\\*tail", "a".repeat(DISCORD_MESSAGE_LIMIT - 2));
        let value = payload(&notification(&message));
        let content = value["content"].as_str().unwrap();
        assert!(content.chars().count() <= DISCORD_MESSAGE_LIMIT);
        assert!(
            content.ends_with("a…"),
            "{}",
            &content[content.len() - 10..]
        );
    }
}
