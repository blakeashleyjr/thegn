use chrono::{DateTime, Local};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
    Fatal,
}

impl LogLevel {
    pub fn parse(s: &str) -> Self {
        let lower = s.to_lowercase();
        if lower.contains("fat") {
            LogLevel::Fatal
        } else if lower.contains("err") {
            LogLevel::Error
        } else if lower.contains("warn") {
            LogLevel::Warn
        } else if lower.contains("inf") {
            LogLevel::Info
        } else if lower.contains("deb") {
            LogLevel::Debug
        } else if lower.contains("trac") {
            LogLevel::Trace
        } else {
            LogLevel::Info // Default
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedLog {
    pub timestamp: String,
    pub level: LogLevel,
    pub message: String,
    pub original: String,
    /// The worktree this line was emitted for (`wt=<slug>` in the text sink or a
    /// `wt` JSON field), or `None` for host-global lines (startup, render, etc).
    /// The Logs panel filters on this: by default it shows this-worktree + global
    /// lines and hides ones tagged with a *different* worktree.
    pub worktree: Option<String>,
    /// Tracing target (`target` in JSON or the Brand text field).
    pub target: Option<String>,
}

pub fn parse_log(line: &str) -> ParsedLog {
    let original = line.to_string();

    // Fast path: Try parsing as JSON first
    if let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(line) {
        let level = extract_level(&mut map).unwrap_or(LogLevel::Info);
        let worktree = extract_worktree(&mut map);
        let target = map
            .remove("target")
            .and_then(|v| v.as_str().map(str::to_string));
        let message = extract_message(&mut map).unwrap_or_default();
        let timestamp = extract_timestamp(&mut map).unwrap_or_else(|| Local::now().to_rfc3339());

        return ParsedLog {
            timestamp,
            level,
            message,
            original,
            worktree,
            target,
        };
    }

    // Fallback: the `Brand` text sink shape — `{ts}  {level:<5} {target}  {msg}`
    // (log_trace::Brand). `parts[0]` IS the emission timestamp; preserve it so
    // historical/tailed lines keep their real time rather than being restamped
    // with parse-time `now`.
    let parts: Vec<&str> = line.split_whitespace().collect();

    let has_timestamp = parts.first().is_some_and(|part| is_text_timestamp(part));
    let is_brand = parts.len() >= 3 && has_timestamp && is_text_level(parts[1]);
    let target = is_brand.then(|| parts[2].to_string());
    let (timestamp, level, message) = if parts.len() >= 3 {
        // Use parts[0] as the timestamp when it parses as an ISO instant (the
        // Brand file format), else fall back to wall-clock now. parts[2..]
        // (target + message) becomes the message body. Only a Brand-shaped
        // line carries a level in parts[1]; anything else (a continuation line
        // of a multi-line event, stray output) is Info, so prose such as "the
        // error was retried" cannot inflate error counts.
        let ts = if has_timestamp {
            normalize_text_timestamp(parts[0]).unwrap_or_else(|| Local::now().to_rfc3339())
        } else {
            Local::now().to_rfc3339()
        };
        let lvl = if is_brand {
            LogLevel::parse(parts[1])
        } else {
            LogLevel::Info
        };
        // Only a Brand-shaped line has ts + level columns to drop; any other
        // text (a continuation line of a multi-line event, foreign output)
        // keeps every word of its body.
        let body = if is_brand {
            parts[2..].join(" ")
        } else {
            original.clone()
        };
        (ts, lvl, body)
    } else {
        (Local::now().to_rfc3339(), LogLevel::Info, original.clone())
    };

    // Lift the leading ` wt=<slug> ` attribution token run (which the formatter
    // writes right after the target; see `log_trace::Brand`) out of the
    // message, so it filters/displays as structure, not free text. Only lines
    // with the three-part formatter shape are trusted; `wt=` text further into
    // the message is quoted content and must neither re-attribute nor vanish.
    let (worktree, message) = if is_brand {
        match message.split_once(' ') {
            Some((head, rest)) => {
                let (worktree, rest) = strip_wt_token(rest);
                let message = if rest.is_empty() {
                    head.to_string()
                } else {
                    format!("{head} {rest}")
                };
                (worktree, message)
            }
            None => (None, message),
        }
    } else {
        (None, message)
    };

    ParsedLog {
        timestamp,
        level,
        message,
        original,
        worktree,
        target,
    }
}

/// Normalize a text-sink timestamp token into an RFC3339 string, or `None` if
/// it does not look like a timestamp. Accepts the `Brand` file format
/// (`%Y-%m-%dT%H:%M:%S`, no offset — assumed local) as well as a full RFC3339
/// instant (which some producers emit), so tailed/historical lines keep their
/// real emission time instead of being restamped with parse-time `now`.
fn normalize_text_timestamp(tok: &str) -> Option<String> {
    use chrono::NaiveDateTime;
    // Full RFC3339 (with offset / fractional seconds).
    if let Ok(dt) = DateTime::parse_from_rfc3339(tok) {
        return Some(dt.with_timezone(&Local).to_rfc3339());
    }
    // Brand's naive local `%Y-%m-%dT%H:%M:%S`.
    if let Ok(naive) = NaiveDateTime::parse_from_str(tok, "%Y-%m-%dT%H:%M:%S") {
        return naive
            .and_local_timezone(Local)
            .single()
            .map(|dt| dt.to_rfc3339());
    }
    None
}

/// Whether a token has one of the timestamp syntaxes emitted by text loggers.
/// This is deliberately independent of resolving a naive local timestamp:
/// during a daylight-saving rollback, that wall time can map to two instants.
fn is_text_timestamp(tok: &str) -> bool {
    use chrono::NaiveDateTime;

    DateTime::parse_from_rfc3339(tok).is_ok()
        || NaiveDateTime::parse_from_str(tok, "%Y-%m-%dT%H:%M:%S").is_ok()
}

/// Text headers carry only these level tokens. Keep substring parsing for
/// JSON's historical inputs, but do not treat prose like `error_count` as a
/// text severity.
fn is_text_level(tok: &str) -> bool {
    matches!(
        tok.to_ascii_lowercase().as_str(),
        "trace" | "debug" | "info" | "warn" | "warning" | "error" | "fatal"
    )
}

/// Pull the LEADING run of identity tokens (`wt=`, `proc=`, `run=`) off a
/// text-format message, returning the first non-empty `wt=` slug (if any) and
/// the remaining message. Tokens after the first non-identity token are message
/// body and are kept verbatim, so quoted `wt=` text cannot re-attribute a row.
fn strip_wt_token(message: &str) -> (Option<String>, String) {
    let mut wt: Option<String> = None;
    let mut tokens = message.split_whitespace().peekable();
    while let Some(tok) = tokens.peek() {
        if let Some(slug) = tok.strip_prefix("wt=") {
            if wt.is_none() && !slug.is_empty() {
                wt = Some(slug.to_string());
            }
        } else if !(tok.starts_with("proc=") || tok.starts_with("run=")) {
            break;
        }
        tokens.next();
    }
    (wt, tokens.collect::<Vec<&str>>().join(" "))
}

fn extract_worktree(map: &mut serde_json::Map<String, Value>) -> Option<String> {
    map.remove("wt")
        .and_then(|v| v.as_str().map(str::to_string))
        .filter(|s| !s.is_empty())
}

fn extract_level(map: &mut serde_json::Map<String, Value>) -> Option<LogLevel> {
    let keys = ["level", "lvl", "severity"];
    for k in keys {
        if let Some(v) = map.remove(k)
            && let Some(s) = v.as_str()
        {
            return Some(LogLevel::parse(s));
        }
    }
    None
}

fn extract_message(map: &mut serde_json::Map<String, Value>) -> Option<String> {
    let keys = ["msg", "message", "text"];
    for k in keys {
        if let Some(v) = map.remove(k)
            && let Some(s) = v.as_str()
        {
            return Some(s.to_string());
        }
    }
    None
}

fn extract_timestamp(map: &mut serde_json::Map<String, Value>) -> Option<String> {
    let keys = ["ts", "time", "timestamp"];
    for k in keys {
        if let Some(v) = map.remove(k)
            && let Some(s) = v.as_str()
            && let Ok(dt) = DateTime::parse_from_rfc3339(s)
        {
            return Some(dt.with_timezone(&Local).to_rfc3339());
        }
    }
    None
}

#[cfg(test)]
mod spec {
    use super::*;

    #[test]
    fn text_line_extracts_and_strips_wt_token() {
        // Matches the `Brand` text sink: `TS  LEVEL target  wt=<slug>  message`.
        let p = parse_log("2026-07-03T10:00:00  WARN  thegn::provision  wt=tg-solid-glen  boom");
        assert_eq!(p.level, LogLevel::Warn);
        assert_eq!(p.worktree.as_deref(), Some("tg-solid-glen"));
        assert_eq!(p.target.as_deref(), Some("thegn::provision"));
        // The wt token is lifted out of the visible message.
        assert!(
            !p.message.contains("wt="),
            "message still has token: {}",
            p.message
        );
        assert!(p.message.contains("boom"));
    }

    #[test]
    fn text_line_without_tag_is_global() {
        let p = parse_log("2026-07-03T10:00:00  INFO  thegn::startup  first frame");
        assert!(p.worktree.is_none());
        assert!(p.message.contains("first frame"));
    }

    #[test]
    fn json_line_extracts_wt_field() {
        let p = parse_log(r#"{"level":"error","wt":"app-feat","msg":"exploded"}"#);
        assert_eq!(p.level, LogLevel::Error);
        assert_eq!(p.worktree.as_deref(), Some("app-feat"));
        assert_eq!(p.message, "exploded");
    }

    #[test]
    fn text_line_carries_target() {
        let p = parse_log("2026-06-05T12:00:00  DEBUG thegn::db  connected");
        assert_eq!(p.target.as_deref(), Some("thegn::db"));
        assert_eq!(p.message, "thegn::db connected");
    }

    #[test]
    fn json_line_carries_target() {
        let p = parse_log(r#"{"level":"info","target":"thegn::db","msg":"connected"}"#);
        assert_eq!(p.target.as_deref(), Some("thegn::db"));
        assert_eq!(p.message, "connected");
    }

    #[test]
    fn non_brand_text_has_no_target() {
        let p = parse_log("nonts WARN thegn::db connected");
        assert_eq!(p.target, None);
    }

    #[test]
    fn text_line_preserves_brand_timestamp() {
        // The Brand file sink writes `%Y-%m-%dT%H:%M:%S`; parse_log must keep
        // that instant, not restamp it with parse-time `now` (regression: the
        // FileLogProvider tail re-feeds historical lines on startup).
        let p = parse_log("2026-07-03T10:00:00  INFO  thegn::startup  first frame");
        // Same wall-clock instant as the emitted line, normalized to RFC3339.
        assert!(
            p.timestamp.starts_with("2026-07-03T10:00:00"),
            "timestamp not preserved: {}",
            p.timestamp
        );
    }

    #[test]
    fn text_line_full_rfc3339_timestamp_is_preserved() {
        let p = parse_log("2026-07-03T10:00:00+00:00  WARN  thegn::db  slow");
        // Converted to local tz but the same instant (2026-07-03, hour 10 UTC).
        assert!(p.timestamp.starts_with("2026-07-03T"), "{}", p.timestamp);
        assert_eq!(p.level, LogLevel::Warn);
    }

    #[test]
    fn ambiguous_local_timestamp_keeps_brand_attribution() {
        use chrono::{NaiveDateTime, TimeZone};

        let naive =
            NaiveDateTime::parse_from_str("2026-10-25T02:30:00", "%Y-%m-%dT%H:%M:%S").unwrap();
        assert!(
            chrono_tz::Europe::Rome
                .from_local_datetime(&naive)
                .single()
                .is_none()
        );

        let parsed = parse_log(
            "2026-10-25T02:30:00  WARN  thegn::git  proc=host run=r1 wt=target-tab panic",
        );
        assert_eq!(parsed.target.as_deref(), Some("thegn::git"));
        assert_eq!(parsed.worktree.as_deref(), Some("target-tab"));
        // Text lines keep the target as the message head (text_line_carries_target).
        assert_eq!(parsed.message, "thegn::git panic");
    }

    #[test]
    fn text_line_non_timestamp_first_token_falls_back_to_now() {
        // A line whose first token isn't a timestamp still parses but gets a
        // fresh `now` stamp rather than garbage. It is not Brand-shaped, so its
        // second word is not trusted as a level (THE-3391): it reads as Info.
        let p = parse_log("nonts WARN some message here");
        assert_eq!(p.level, LogLevel::Info);
        // now() in local tz — current year, not the token.
        assert!(!p.timestamp.starts_with("nonts"), "{}", p.timestamp);
    }

    #[test]
    fn non_brand_continuation_line_is_not_guessed_as_error() {
        // THE-3391: a continuation line of a multi-line event used to become an
        // ERROR row because "error" substring-matched its second word.
        let p = parse_log("the error was retried");
        assert_eq!(p.level, LogLevel::Info);
        assert_eq!(
            parse_log("  fatal: not a git repository").level,
            LogLevel::Info
        );
        // Brand-shaped lines still carry their real level.
        let p = parse_log("2026-07-03T10:00:00  ERROR thegn::host  boom");
        assert_eq!(p.level, LogLevel::Error);
    }

    #[test]
    fn ambiguous_local_brand_timestamp_keeps_error_level_and_target() {
        use chrono::NaiveDateTime;

        let naive =
            NaiveDateTime::parse_from_str("2026-10-25T02:30:00", "%Y-%m-%dT%H:%M:%S").unwrap();
        assert!(
            naive
                .and_local_timezone(chrono_tz::Europe::Rome)
                .single()
                .is_none()
        );
        assert!(is_text_timestamp("2026-10-25T02:30:00"));

        let parsed = parse_log("2026-10-25T02:30:00  ERROR  thegn::host  failed");
        assert_eq!(parsed.level, LogLevel::Error);
        assert_eq!(parsed.target.as_deref(), Some("thegn::host"));
    }

    #[test]
    fn timestamped_prose_is_not_a_brand_level_header() {
        let parsed = parse_log("2026-07-03T10:00:00 error_count stayed flat");
        assert_eq!(parsed.level, LogLevel::Info);
        assert_eq!(parsed.target, None);
    }

    #[test]
    fn non_brand_text_line_keeps_its_whole_message() {
        // A continuation line of a multi-line event (a panic payload, say) is
        // not Brand-shaped; its first two words are content, not ts + level.
        let p = parse_log("called `Option::unwrap()` on a `None` value");
        assert_eq!(p.message, "called `Option::unwrap()` on a `None` value");
        assert_eq!(p.worktree, None);
        // And a later `wt=` there is quoted content, not attribution.
        let p = parse_log("  panic\tpayload  with wt=other-tab yesterday");
        assert_eq!(p.message, "  panic\tpayload  with wt=other-tab yesterday");
        assert_eq!(p.worktree, None);
    }

    #[test]
    fn empty_wt_slug_is_treated_as_global() {
        let (wt, msg) = strip_wt_token("wt= leftover");
        assert!(wt.is_none());
        assert_eq!(msg, "leftover");
    }

    #[test]
    fn quoted_wt_token_in_the_message_does_not_reattribute_the_row() {
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let line = format!(
            "2026-07-03T10:00:00  WARN  thegn::git  wt=aaa.{a}  copied wt=bbb.{b} from the other tab"
        );
        let parsed = parse_log(&line);
        assert_eq!(parsed.worktree, Some(format!("aaa.{a}")));
        assert!(parsed.message.contains("wt=bbb."), "{}", parsed.message);
    }

    #[test]
    fn message_wt_token_without_a_leading_tag_leaves_the_row_global() {
        let b = "b".repeat(64);
        let line =
            format!("2026-07-03T10:00:00  WARN  thegn::git  restored wt=bbb.{b} from backup");
        let parsed = parse_log(&line);
        assert_eq!(parsed.worktree, None);
        assert!(parsed.message.contains("wt=bbb."), "{}", parsed.message);
    }

    #[test]
    fn leading_identity_run_is_stripped_in_any_order_and_first_wt_wins() {
        let (wt, message) = strip_wt_token("proc=host run=r1 wt=first wt=second body wt=late");
        assert_eq!(wt, Some("first".to_string()));
        assert_eq!(message, "body wt=late");
    }

    #[test]
    fn quoted_run_and_proc_tokens_in_the_message_are_kept() {
        let parsed = parse_log(
            "2026-07-03T10:00:00  INFO  thegn::x  proc=host run=r1  wt=t  saw run=zzz in output",
        );
        assert_eq!(parsed.worktree, Some("t".to_string()));
        assert!(parsed.message.contains("run=zzz"), "{}", parsed.message);
    }
}
