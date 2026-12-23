//! Pure, provider-neutral notification rendering.
//!
//! Providers choose a [`MarkdownFlavor`] and serialize the resulting value
//! into their platform envelope. This module deliberately has no clock, I/O,
//! runtime, terminal, or configuration access: the caller supplies the event
//! timestamp and all notification data.

use crate::notification::{NotificationKind, Priority};

/// The small set of markup dialects supported by push providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkdownFlavor {
    CommonMark,
    Discord,
    Slack,
    Plain,
}

/// The immutable result of rendering one notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedNotification {
    pub kind: NotificationKind,
    pub priority: Priority,
    pub source: String,
    pub worktree: String,
    pub timestamp: i64,
    pub title: String,
    pub message: String,
}

impl RenderedNotification {
    /// Render a notification using the caller-supplied timestamp.
    pub fn new(
        kind: NotificationKind,
        priority: Priority,
        message: &str,
        source: &str,
        worktree: &str,
        timestamp: i64,
        flavor: MarkdownFlavor,
    ) -> Self {
        let template = template_for(kind);
        let title = template.title.to_string();
        let body = sanitize(message);
        let body = escape(&body, flavor);
        let message = if body.is_empty() {
            title.clone()
        } else {
            format!("{}: {body}", template.prefix)
        };
        Self {
            kind,
            priority,
            source: sanitize(source),
            worktree: sanitize(worktree),
            timestamp,
            title,
            message,
        }
    }
}

/// The built-in, provider-neutral message vocabulary.  Keeping this table in
/// core makes the event text deterministic for every provider and prevents a
/// provider from inventing a second event taxonomy.  The match is deliberately
/// exhaustive: adding a notification kind requires choosing its push copy.
#[derive(Debug, Clone, Copy)]
struct BuiltinTemplate {
    title: &'static str,
    prefix: &'static str,
}

fn template_for(kind: NotificationKind) -> BuiltinTemplate {
    match kind {
        NotificationKind::Assigned => BuiltinTemplate {
            title: "Assignment",
            prefix: "Assigned issue",
        },
        NotificationKind::Mentioned => BuiltinTemplate {
            title: "Mention",
            prefix: "Mentioned in issue",
        },
        NotificationKind::StatusChanged => BuiltinTemplate {
            title: "Status changed",
            prefix: "Issue status changed",
        },
        NotificationKind::BlockerResolved => BuiltinTemplate {
            title: "Blocker resolved",
            prefix: "Blocker resolved",
        },
        NotificationKind::PrLinked => BuiltinTemplate {
            title: "Pull request linked",
            prefix: "Pull request linked",
        },
        NotificationKind::Overdue => BuiltinTemplate {
            title: "Overdue",
            prefix: "Issue overdue",
        },
        NotificationKind::PrStateChanged => BuiltinTemplate {
            title: "Pull request changed",
            prefix: "Pull request state changed",
        },
        NotificationKind::AgentDone => BuiltinTemplate {
            title: "Agent done",
            prefix: "Agent finished",
        },
        NotificationKind::AgentFailed => BuiltinTemplate {
            title: "Agent failed",
            prefix: "Agent failed",
        },
        NotificationKind::AgentAttention => BuiltinTemplate {
            title: "Agent needs attention",
            prefix: "Agent needs attention",
        },
        NotificationKind::TestFailed => BuiltinTemplate {
            title: "Tests failed",
            prefix: "Tests failed",
        },
        NotificationKind::WorktreeCreated => BuiltinTemplate {
            title: "Worktree created",
            prefix: "Worktree created",
        },
        NotificationKind::LogError => BuiltinTemplate {
            title: "Log error",
            prefix: "Log error",
        },
        NotificationKind::ProcessExited => BuiltinTemplate {
            title: "Process exited",
            prefix: "Process exited",
        },
        NotificationKind::ProcessFailed => BuiltinTemplate {
            title: "Process failed",
            prefix: "Process failed",
        },
        NotificationKind::QueueLanded => BuiltinTemplate {
            title: "Merge queue landed",
            prefix: "Merge queue landed",
        },
        NotificationKind::QueueReady => BuiltinTemplate {
            title: "Merge queue ready to land",
            prefix: "Merge queue ready to land",
        },
        NotificationKind::QueueNeedsHuman => BuiltinTemplate {
            title: "Merge queue needs you",
            prefix: "Merge queue needs you",
        },
        NotificationKind::QueueHeld => BuiltinTemplate {
            title: "Merge queue hold",
            prefix: "Merge queue hold",
        },
        NotificationKind::PrQueueMerged => BuiltinTemplate {
            title: "Pull request merged",
            prefix: "Pull request merged",
        },
        NotificationKind::PrQueueReady => BuiltinTemplate {
            title: "Pull request ready to merge",
            prefix: "Pull request ready to merge",
        },
        NotificationKind::PrQueueNeedsHuman => BuiltinTemplate {
            title: "PR queue needs you",
            prefix: "PR queue needs you",
        },
        NotificationKind::CiRunFailed => BuiltinTemplate {
            title: "CI run failed",
            prefix: "CI run failed",
        },
        NotificationKind::PrReviewTaskQueued => BuiltinTemplate {
            title: "PR review task queued",
            prefix: "PR review task queued",
        },
        NotificationKind::PrReviewThreadResolved => BuiltinTemplate {
            title: "PR review thread resolved",
            prefix: "PR review thread resolved",
        },
        NotificationKind::CalendarReminder => BuiltinTemplate {
            title: "Event starting soon",
            prefix: "Event starting soon",
        },
        NotificationKind::CalendarChanged => BuiltinTemplate {
            title: "Event changed",
            prefix: "Calendar event changed",
        },
        NotificationKind::UpstreamBehind => BuiltinTemplate {
            title: "Upstream updates",
            prefix: "Upstream updates available",
        },
        NotificationKind::ResourceAlert => BuiltinTemplate {
            title: "Resource alert",
            prefix: "Resource alert",
        },
        NotificationKind::UsageLimit => BuiltinTemplate {
            title: "Usage limit",
            prefix: "Usage limit approaching",
        },
        NotificationKind::Automation => BuiltinTemplate {
            title: "Automation",
            prefix: "Automation",
        },
        NotificationKind::AutomationFailed => BuiltinTemplate {
            title: "Automation failed",
            prefix: "Automation failed",
        },
        // The message already carries `[<account>] <title>`.
        NotificationKind::InboxItem => BuiltinTemplate {
            title: "Inbox",
            prefix: "Inbox",
        },
    }
}

/// Convenience wrapper around [`RenderedNotification::new`].
pub fn render(
    kind: NotificationKind,
    priority: Priority,
    message: &str,
    source: &str,
    worktree: &str,
    timestamp: i64,
    flavor: MarkdownFlavor,
) -> RenderedNotification {
    RenderedNotification::new(kind, priority, message, source, worktree, timestamp, flavor)
}

/// Truncate by Unicode scalar values, keeping the visible marker inside the
/// bound. A marker longer than the bound is itself truncated safely.
pub fn truncate_chars(value: &str, max_chars: usize, marker: &str) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    let marker: String = marker.chars().take(max_chars).collect();
    let keep = max_chars.saturating_sub(marker.chars().count());
    let prefix: String = value.chars().take(keep).collect();
    format!("{prefix}{marker}")
}

/// [`truncate_chars`] for text already escaped by [`render`] in `flavor`: if
/// the cut lands inside an escape (a Slack `&amp;` entity or a lone Discord /
/// CommonMark `\` marker), the partial escape is dropped instead of being
/// sent as broken markup.
pub fn truncate_escaped(
    value: &str,
    max_chars: usize,
    marker: &str,
    flavor: MarkdownFlavor,
) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    let marker: String = marker.chars().take(max_chars).collect();
    let keep = max_chars.saturating_sub(marker.chars().count());
    let mut prefix: String = value.chars().take(keep).collect();
    match flavor {
        MarkdownFlavor::Plain => {}
        // Every `&` in Slack output opens an entity; an `&` with no closing
        // `;` after it in the kept prefix is a split entity.
        MarkdownFlavor::Slack => {
            // Only back off for an actual partial Slack entity. Legacy
            // PushMessage bodies are raw text, so an ordinary `R&D` must not
            // be mistaken for the start of an escape sequence.
            const ENTITIES: [&str; 3] = ["&amp;", "&lt;", "&gt;"];
            if let Some(amp) = prefix.rfind('&') {
                let suffix = &prefix[amp..];
                if ENTITIES
                    .iter()
                    .any(|entity| entity.starts_with(suffix) && suffix != *entity)
                {
                    prefix.truncate(amp);
                }
            }
        }
        // Escapes are `\x` pairs, so an odd trailing run of backslashes ends
        // in a marker whose escaped character was cut off.
        MarkdownFlavor::Discord | MarkdownFlavor::CommonMark => {
            let run = prefix.chars().rev().take_while(|&c| c == '\\').count();
            if run % 2 == 1 {
                prefix.pop();
            }
        }
    }
    format!("{prefix}{marker}")
}

/// Strip control characters and bidi formatting controls, and normalise line
/// endings: a CRLF pair is one line break, and a lone CR becomes LF.
fn sanitize(value: &str) -> String {
    // Bidi overrides (U+202E and friends) are not `is_control`, but they can
    // reorder untrusted text in a chat client to disguise a path or URL.
    let value = crate::i18n_locale::neutralize_bidi_controls(value);
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Sanitize and escape raw text for a provider's markup dialect.
pub fn escape_text(value: &str, flavor: MarkdownFlavor) -> String {
    escape(&sanitize(value), flavor)
}

fn escape(value: &str, flavor: MarkdownFlavor) -> String {
    match flavor {
        MarkdownFlavor::Plain => value.to_string(),
        // `<` and `&` open raw HTML and entity references in CommonMark, so
        // untrusted text could otherwise inject markup into a renderer.
        MarkdownFlavor::CommonMark => escape_chars(value, r"\\*_[]()#~`<>&"),
        // Discord renders `[label](url)` as a masked link in webhook content;
        // escaping the brackets keeps untrusted text from disguising a URL.
        MarkdownFlavor::Discord => escape_chars(value, "\\*_~|>`[]"),
        // Slack's mrkdwn treats ampersand and angle brackets as control
        // syntax, so encode them while leaving its emphasis markers usable.
        MarkdownFlavor::Slack => value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;"),
    }
}

fn escape_chars(value: &str, chars: &str) -> String {
    value
        .chars()
        .map(|c| {
            if chars.contains(c) {
                format!("\\{c}")
            } else {
                c.to_string()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_event_has_a_builtin_template() {
        for kind in NotificationKind::ALL {
            let rendered = render(
                kind,
                Priority::Notice,
                "hello",
                "src",
                "/wt",
                42,
                MarkdownFlavor::Plain,
            );
            let template = template_for(kind);
            assert!(!template.title.is_empty(), "{kind:?}");
            assert!(!template.prefix.is_empty(), "{kind:?}");
            assert_eq!(rendered.title, template.title, "{kind:?}");
            assert!(rendered.message.contains(template.prefix), "{kind:?}");
        }
    }

    #[test]
    fn event_templates_are_not_one_generic_shape() {
        let assigned = render(
            NotificationKind::Assigned,
            Priority::Notice,
            "ABC-1",
            "linear:ABC-1",
            "/repo",
            42,
            MarkdownFlavor::Plain,
        );
        let failed = render(
            NotificationKind::TestFailed,
            Priority::Alert,
            "ABC-1",
            "ci:run",
            "/repo",
            42,
            MarkdownFlavor::Plain,
        );
        assert_eq!(assigned.message, "Assigned issue: ABC-1");
        assert_eq!(failed.message, "Tests failed: ABC-1");
        assert_ne!(assigned.title, failed.title);
    }

    #[test]
    fn flavors_escape_their_control_syntax() {
        let input = "a*b _c_ [d] <e> & `f`\nnext\0";
        let common = render(
            NotificationKind::Mentioned,
            Priority::Notice,
            input,
            "s",
            "w",
            1,
            MarkdownFlavor::CommonMark,
        );
        assert!(common.message.contains(r"a\*b"));
        let discord = render(
            NotificationKind::Mentioned,
            Priority::Notice,
            input,
            "s",
            "w",
            1,
            MarkdownFlavor::Discord,
        );
        assert!(discord.message.contains(r"a\*b"));
        let slack = render(
            NotificationKind::Mentioned,
            Priority::Notice,
            input,
            "s",
            "w",
            1,
            MarkdownFlavor::Slack,
        );
        assert!(slack.message.contains("&lt;e&gt;") && slack.message.contains("&amp;"));
        let plain = render(
            NotificationKind::Mentioned,
            Priority::Notice,
            input,
            "s",
            "w",
            1,
            MarkdownFlavor::Plain,
        );
        assert!(plain.message.contains("a*b") && !plain.message.contains('\0'));
    }

    #[test]
    fn untrusted_markup_cannot_become_html_or_masked_links() {
        let html = render(
            NotificationKind::InboxItem,
            Priority::Notice,
            "<img src=x onerror=alert(1)> &amp;",
            "s",
            "w",
            1,
            MarkdownFlavor::CommonMark,
        );
        assert!(html.message.contains(r"\<img"), "{}", html.message);
        assert!(html.message.contains(r"\&amp;"), "{}", html.message);
        let link = render(
            NotificationKind::InboxItem,
            Priority::Notice,
            "[Approve](https://evil.example)",
            "s",
            "w",
            1,
            MarkdownFlavor::Discord,
        );
        assert!(link.message.contains(r"\[Approve\]"), "{}", link.message);
    }

    #[test]
    fn crlf_is_one_line_break() {
        // Regression: `\r` mapped to `\n` on its own, so every CRLF line
        // ending (Windows logs, forge bodies) became a blank line.
        let rendered = render(
            NotificationKind::LogError,
            Priority::Notice,
            "one\r\ntwo\rthree\n",
            "s",
            "w",
            1,
            MarkdownFlavor::Plain,
        );
        assert_eq!(rendered.message, "Log error: one\ntwo\nthree\n");
    }

    #[test]
    fn bidi_controls_are_stripped_from_every_field() {
        // Regression: U+202E is not `char::is_control`, so a right-to-left
        // override in untrusted text reached chat sinks and could reorder a
        // displayed path or URL.
        let rendered = render(
            NotificationKind::InboxItem,
            Priority::Notice,
            "invoice\u{202e}fdp.exe",
            "src\u{2066}",
            "/wt/\u{200f}a",
            1,
            MarkdownFlavor::Plain,
        );
        assert_eq!(rendered.message, "Inbox: invoicefdp.exe");
        assert_eq!(rendered.source, "src");
        assert_eq!(rendered.worktree, "/wt/a");
        assert_eq!(
            escape_text("a\u{202e}b", MarkdownFlavor::Slack),
            "ab",
            "escape_text shares the sanitizer"
        );
    }

    #[test]
    fn truncation_counts_unicode_and_keeps_marker_visible() {
        let result = truncate_chars("你好世界🌍!", 5, "…");
        assert_eq!(result, "你好世界…");
        assert_eq!(result.chars().count(), 5);
        assert_eq!(truncate_chars("abc", 2, "…"), "a…");
    }

    #[test]
    fn escaped_truncation_never_splits_an_escape() {
        // Regression: cutting escaped text could leave `&am…` (Slack) or a lone
        // `\` that escapes the marker (Discord).
        let slack = "ab&amp;cd";
        for max in 1..=slack.chars().count() {
            let out = truncate_escaped(slack, max, "…", MarkdownFlavor::Slack);
            assert!(out.chars().count() <= max, "{max}: {out}");
            let body = out.trim_end_matches('…');
            if let Some(amp) = body.rfind('&') {
                assert!(body[amp..].contains(';'), "{max}: {out}");
            }
        }
        assert_eq!(
            truncate_escaped(slack, 5, "…", MarkdownFlavor::Slack),
            "ab…"
        );
        assert_eq!(
            truncate_escaped(slack, 8, "…", MarkdownFlavor::Slack),
            "ab&amp;…"
        );

        let discord = r"a\*b\\cd";
        assert_eq!(
            truncate_escaped(discord, 3, "…", MarkdownFlavor::Discord),
            "a…"
        );
        assert_eq!(
            truncate_escaped(discord, 4, "…", MarkdownFlavor::Discord),
            r"a\*…"
        );
        assert_eq!(
            truncate_escaped(discord, 6, "…", MarkdownFlavor::Discord),
            r"a\*b…"
        );
        assert_eq!(
            truncate_escaped(discord, 7, "…", MarkdownFlavor::Discord),
            r"a\*b\\…"
        );
        assert_eq!(
            truncate_escaped("short", 10, "…", MarkdownFlavor::Discord),
            "short"
        );
    }

    #[test]
    fn generic_fields_are_stable_inputs() {
        let rendered = render(
            NotificationKind::AgentDone,
            Priority::Alert,
            "done",
            "linear:ABC-1",
            "/repo",
            1_700_000_000,
            MarkdownFlavor::Plain,
        );
        assert_eq!(rendered.kind, NotificationKind::AgentDone);
        assert_eq!(rendered.priority, Priority::Alert);
        assert_eq!(rendered.source, "linear:ABC-1");
        assert_eq!(rendered.worktree, "/repo");
        assert_eq!(rendered.timestamp, 1_700_000_000);
    }
}
