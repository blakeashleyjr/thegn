//! What the two read-only overlays (usage, monitor) share: how fresh the data
//! is, the fixed status strip above their scrolling body, and the scroll
//! arithmetic.
//!
//! Their bodies are laid out from a pure list of rows with logical heights
//! (`usage::rows`, `monitor::rows`), so the painter and the key handler agree
//! on how tall the content is and the scroll can be clamped without a
//! text system.

/// Logical height of the status strip (fixed above the scrolling body).
pub const STRIP_H: f32 = 40.0;
/// Logical distance one arrow key or wheel notch scrolls.
pub const SCROLL_STEP: f32 = 40.0;

/// How current the data on screen is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Freshness {
    /// The topic is live.
    Live,
    /// The last saved body, not a current reading.
    Stale,
    /// The daemon refused the topic.
    Refused,
    /// The daemon does not report freshness.
    Unknown,
}

impl Freshness {
    /// The chip's word.
    pub fn word(self) -> &'static str {
        match self {
            Self::Live => "Live",
            Self::Stale => "Stale",
            Self::Refused => "Refused",
            Self::Unknown => "Unknown",
        }
    }
}

/// The freshness of a topic from what the store reports.
pub fn freshness(stale: Option<bool>, refused: bool) -> Freshness {
    match (refused, stale) {
        (true, _) => Freshness::Refused,
        (false, Some(true)) => Freshness::Stale,
        (false, Some(false)) => Freshness::Live,
        (false, None) => Freshness::Unknown,
    }
}

/// The status strip's sentence for a topic `subject` ("Pipeline data"): why it
/// was refused, how old it is, or that the daemon does not say.
pub fn status_line(
    subject: &str,
    stale: Option<bool>,
    stale_since_ms: Option<u64>,
    now_ms: u64,
    refusal: Option<&str>,
    truncated: bool,
) -> String {
    if let Some(reason) = refusal {
        return reason.to_owned();
    }
    let mut line = match stale {
        Some(true) => format!(
            "{subject} is stale · {}",
            crate::surfaces::stale::as_of(stale_since_ms, now_ms)
        ),
        Some(false) => format!("{subject} is current"),
        None => format!("{subject} freshness is not reported by this daemon"),
    };
    if truncated {
        line.push_str(" · the daemon omitted some rows");
    }
    line
}

/// `scroll` (logical px) kept inside `[0, content - viewport]`.
pub fn clamp_scroll(scroll: i64, content_h: f32, viewport_h: f32) -> u32 {
    let max = (content_h - viewport_h).max(0.0).ceil() as i64;
    scroll.clamp(0, max) as u32
}

/// Keep a selected row inside the same clamped viewport used by readout lists.
pub fn reveal_row(scroll: u32, row: usize, row_h: f32, content_h: f32, viewport_h: f32) -> u32 {
    if row_h <= 0.0 {
        return clamp_scroll(i64::from(scroll), content_h, viewport_h);
    }
    let top = scroll as f32;
    let y = row as f32 * row_h;
    let next = if y < top {
        y
    } else if y + row_h > top + viewport_h {
        y + row_h - viewport_h
    } else {
        top
    };
    clamp_scroll(next.round() as i64, content_h, viewport_h)
}

/// Keep the span `[y, y + h)` (logical px within the content) inside the
/// viewport: the generalisation of [`reveal_row`] to rows of unequal height.
pub fn reveal_span(scroll: u32, y: f32, h: f32, content_h: f32, viewport_h: f32) -> u32 {
    let top = scroll as f32;
    let next = if y < top {
        y
    } else if y + h > top + viewport_h {
        y + h - viewport_h
    } else {
        top
    };
    clamp_scroll(next.round() as i64, content_h, viewport_h)
}

/// The body viewport's logical height inside a box body of `body_h` physical
/// px at `scale`: what is left under the status strip.
pub fn viewport_logical(body_h: f32, scale: f32) -> f32 {
    if scale <= 0.0 {
        return 0.0;
    }
    (body_h / scale - STRIP_H).max(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freshness_prefers_the_refusal_then_the_reported_state() {
        assert_eq!(freshness(Some(false), true), Freshness::Refused);
        assert_eq!(freshness(Some(true), false), Freshness::Stale);
        assert_eq!(freshness(Some(false), false), Freshness::Live);
        assert_eq!(freshness(None, false), Freshness::Unknown);
    }

    #[test]
    fn scroll_stays_inside_the_content() {
        assert_eq!(clamp_scroll(-40, 500.0, 300.0), 0);
        assert_eq!(clamp_scroll(80, 500.0, 300.0), 80);
        assert_eq!(clamp_scroll(900, 500.0, 300.0), 200);
        assert_eq!(
            clamp_scroll(50, 200.0, 300.0),
            0,
            "short content does not scroll"
        );
    }

    #[test]
    fn a_selected_row_is_revealed_inside_the_shared_viewport() {
        assert_eq!(reveal_row(0, 7, 40.0, 400.0, 160.0), 160);
        assert_eq!(reveal_row(200, 2, 40.0, 400.0, 160.0), 80);
        assert_eq!(reveal_row(0, 1, 40.0, 120.0, 160.0), 0);
    }

    #[test]
    fn a_span_is_revealed_like_a_row_of_any_height() {
        assert_eq!(reveal_span(0, 300.0, 50.0, 600.0, 200.0), 150);
        assert_eq!(reveal_span(200, 120.0, 50.0, 600.0, 200.0), 120);
        assert_eq!(
            reveal_span(40, 60.0, 50.0, 600.0, 200.0),
            40,
            "already inside"
        );
        assert_eq!(
            reveal_span(0, 580.0, 50.0, 600.0, 200.0),
            400,
            "clamped to the end"
        );
    }

    #[test]
    fn the_status_sentence_names_the_subject_and_its_freshness() {
        assert_eq!(
            status_line("Pipeline data", Some(false), None, 9, None, false),
            "Pipeline data is current"
        );
        assert_eq!(
            status_line(
                "Pipeline data",
                Some(true),
                Some(1_000),
                421_000,
                None,
                true
            ),
            "Pipeline data is stale · as of 7m ago · the daemon omitted some rows"
        );
        assert!(status_line("Shares data", None, None, 0, None, false).contains("not reported"));
        assert_eq!(
            status_line("x", Some(false), None, 0, Some("refused"), true),
            "refused"
        );
    }

    #[test]
    fn the_viewport_is_what_the_strip_leaves() {
        assert_eq!(viewport_logical(400.0, 1.0), 360.0);
        assert_eq!(viewport_logical(800.0, 2.0), 360.0);
        assert_eq!(viewport_logical(10.0, 1.0), 0.0);
        assert_eq!(viewport_logical(10.0, 0.0), 0.0);
    }
}
