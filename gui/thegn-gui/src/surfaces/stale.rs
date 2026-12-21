//! How data that may be out of date is described to the user.
//!
//! A view body is **stale** when it is the daemon's persisted last-known body
//! or what the client held across a lost connection: it is still the best
//! thing to show, but nothing acted on it should be sent as if it were live.
//! The surfaces draw it dimmed with an "as of" age, mutating controls are
//! disabled with the reason below, and the accessibility tree says the same.
//!
//! The age is computed when something is painted; nothing ticks it. A stale
//! panel in an idle window therefore costs nothing (0% idle), and the next
//! repaint — for any reason — shows the current age.

/// Why a mutating control is off while its data is stale. One sentence, used
/// verbatim as the visible caption and as the accessibility description.
pub const MUTATION_REASON: &str = "waiting for a live update";

/// A coarse age: `42s`, `7m`, `3h`, `2d`.
pub fn age_label(ms: u64) -> String {
    let s = ms / 1000;
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        3600..=86_399 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86_400),
    }
}

/// `as of 7m ago`, or `as of an earlier update` when the daemon (or this
/// client) cannot say when the data was last known good. A timestamp in the
/// future (clock skew) reads as the least age rather than a negative one.
pub fn as_of(since_ms: Option<u64>, now_ms: u64) -> String {
    match since_ms {
        Some(since) => format!("as of {} ago", age_label(now_ms.saturating_sub(since))),
        None => "as of an earlier update".to_string(),
    }
}

/// The full stale caption for a surface: `Stale, as of 7m ago`.
pub fn caption(since_ms: Option<u64>, now_ms: u64) -> String {
    format!("Stale, {}", as_of(since_ms, now_ms))
}

/// What one stale piece of data says about itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stale {
    /// When it was last known good (wall clock, ms since the epoch), if known.
    pub since_ms: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_are_coarse_and_monotone() {
        for (ms, want) in [
            (0, "0s"),
            (59_999, "59s"),
            (60_000, "1m"),
            (3_599_000, "59m"),
            (3_600_000, "1h"),
            (86_399_000, "23h"),
            (86_400_000, "1d"),
            (u64::MAX, "213503982334d"),
        ] {
            assert_eq!(age_label(ms), want, "{ms} ms");
        }
    }

    #[test]
    fn the_caption_says_when_it_was_last_good_or_admits_it_does_not_know() {
        assert_eq!(as_of(Some(1_000), 421_000), "as of 7m ago");
        assert_eq!(as_of(None, 421_000), "as of an earlier update");
        assert_eq!(
            as_of(Some(9_000), 1_000),
            "as of 0s ago",
            "skew is not negative"
        );
        assert_eq!(caption(Some(0), 61_000), "Stale, as of 1m ago");
    }
}
