//! Replay of a recorded GUI session: the asciicast file the desktop recorder
//! wrote, shown read-only.
//!
//! Everything here is pure state and decisions. Reading the file is the
//! shell's (`shell::recorder`), writing an export is the shell's too; this
//! module parses text it is handed and says what to show at a position.
//!
//! # Time
//!
//! The position is a number of milliseconds into the recording. While the
//! replay is **paused** the position is a plain field and nothing is armed. While it
//! is **playing** the position is derived from one clock reading
//! (`anchor`): the instant playback (re)started and the position it started
//! at. The only deadline a playing replay owns is the instant its *next
//! recorded event* is due, so a replay with a long quiet stretch sleeps through
//! it, and one that has reached its end owns none.

use std::sync::Arc;
use std::time::Duration;

use thegn_gfx::pacing::Instant;

/// The most bytes of a recording that will be read.
pub const MAX_CAST_BYTES: usize = 16 * 1024 * 1024;
/// The most events a replayed recording may hold.
pub const MAX_EVENTS: usize = 200_000;
/// What replay and export say when no recording exists (the TUI's own words
/// for its empty pane history).
pub const NOTHING_RECORDED: &str = "Replay: nothing recorded yet";
/// How far an arrow key seeks.
pub const SEEK_STEP_MS: u64 = 5_000;
/// Playback speeds, slowest first. Index [`DEFAULT_SPEED`] is real time.
pub const SPEEDS: [f64; 4] = [0.5, 1.0, 2.0, 4.0];
/// The index into [`SPEEDS`] of real time.
pub const DEFAULT_SPEED: usize = 1;

/// What the recorder writes before every composed screen: clear, home.
const CLEAR_HOME: &str = "\u{1b}[2J\u{1b}[H";

/// One recorded event.
#[derive(Clone, Debug, PartialEq)]
pub enum EventKind {
    /// A composed screen (`"o"`).
    Output(String),
    /// The recorded window changed size (`"r"`).
    Resize {
        /// Columns.
        width: usize,
        /// Rows.
        height: usize,
    },
}

/// One event and when it happened.
#[derive(Clone, Debug, PartialEq)]
pub struct CastEvent {
    /// Milliseconds from the start of the recording; never decreasing.
    pub at_ms: u64,
    /// What happened.
    pub kind: EventKind,
}

/// A parsed recording.
#[derive(Clone, Debug, PartialEq)]
pub struct Cast {
    /// The file's name, for the title.
    pub name: String,
    /// Columns of the recorded window at the start.
    pub width: usize,
    /// Rows of the recorded window at the start.
    pub height: usize,
    /// Unix seconds the recording began (0 when the header has none).
    pub timestamp: u64,
    /// The events, oldest first.
    pub events: Vec<CastEvent>,
}

impl Cast {
    /// Parse asciicast v2 text. A recording cut off mid-line (the recorder
    /// died) loses only that last line; a bad line anywhere else is refused.
    pub fn parse(name: &str, text: &str) -> Result<Self, String> {
        if text.len() > MAX_CAST_BYTES {
            return Err(format!(
                "recording is larger than {} MiB",
                MAX_CAST_BYTES / (1024 * 1024)
            ));
        }
        let mut lines = text.lines();
        let header: serde_json::Value = lines
            .next()
            .ok_or_else(|| "recording is empty".to_string())
            .and_then(|l| {
                serde_json::from_str(l).map_err(|e| format!("recording header is not JSON: {e}"))
            })?;
        if header.get("version").and_then(serde_json::Value::as_u64) != Some(2) {
            return Err("recording is not an asciicast v2 file".into());
        }
        let dim = |key: &str| {
            header
                .get(key)
                .and_then(serde_json::Value::as_u64)
                .filter(|v| (1..=4096).contains(v))
                .map(|v| v as usize)
        };
        let (Some(width), Some(height)) = (dim("width"), dim("height")) else {
            return Err("recording header has no usable width and height".into());
        };
        let timestamp = header
            .get("timestamp")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let body: Vec<&str> = lines.filter(|l| !l.trim().is_empty()).collect();
        let mut events: Vec<CastEvent> = Vec::new();
        let mut last_ms = 0u64;
        for (i, line) in body.iter().enumerate() {
            let is_last = i + 1 == body.len();
            let value: serde_json::Value = match serde_json::from_str(line) {
                Ok(v) => v,
                Err(_) if is_last => break,
                Err(e) => return Err(format!("event {} is not JSON: {e}", i + 1)),
            };
            let Some(parts) = value.as_array().filter(|a| a.len() >= 3) else {
                if is_last {
                    break;
                }
                return Err(format!("event {} is not a [time, code, data] row", i + 1));
            };
            let Some(secs) = parts[0].as_f64().filter(|t| t.is_finite() && *t >= 0.0) else {
                return Err(format!("event {} has no usable time", i + 1));
            };
            let at_ms = ((secs * 1000.0).round() as u64).max(last_ms);
            last_ms = at_ms;
            let data = parts[2].as_str().unwrap_or("");
            let kind = match parts[1].as_str() {
                Some("o") => EventKind::Output(data.to_string()),
                Some("r") => match data
                    .split_once('x')
                    .and_then(|(w, h)| Some((w.parse::<usize>().ok()?, h.parse::<usize>().ok()?)))
                    .filter(|(w, h)| (1..=4096).contains(w) && (1..=4096).contains(h))
                {
                    Some((width, height)) => EventKind::Resize { width, height },
                    None => return Err(format!("event {} has an unusable size", i + 1)),
                },
                // Input and marker events carry nothing to show.
                _ => continue,
            };
            if events.len() >= MAX_EVENTS {
                return Err(format!(
                    "recording has more than {MAX_EVENTS} events: too long to replay"
                ));
            }
            events.push(CastEvent { at_ms, kind });
        }
        Ok(Self {
            name: name.to_string(),
            width,
            height,
            timestamp,
            events,
        })
    }

    /// The recording as asciicast v2 text (a header line, then one row per
    /// event), the same shape the recorder writes. Parsing the result gives
    /// back an equal recording.
    pub fn to_cast_text(&self) -> String {
        let mut out = serde_json::json!({
            "version": 2,
            "width": self.width,
            "height": self.height,
            "timestamp": self.timestamp,
            "env": { "TERM": "thegn-gui" }
        })
        .to_string();
        out.push('\n');
        for e in &self.events {
            let secs = e.at_ms as f64 / 1000.0;
            let row = match &e.kind {
                EventKind::Output(s) => serde_json::json!([secs, "o", s]),
                EventKind::Resize { width, height } => {
                    serde_json::json!([secs, "r", format!("{width}x{height}")])
                }
            };
            out.push_str(&row.to_string());
            out.push('\n');
        }
        out
    }

    /// Milliseconds from the start to the last event.
    pub fn duration_ms(&self) -> u64 {
        self.events.last().map_or(0, |e| e.at_ms)
    }

    /// How many events happened at or before `pos_ms`.
    fn seen(&self, pos_ms: u64) -> usize {
        self.events.partition_point(|e| e.at_ms <= pos_ms)
    }

    /// The screen on show at `pos_ms`: the newest recorded screen at or before
    /// it, as display lines (control characters are blanked, so a recording
    /// can never drive this client's own terminal state), or none before the
    /// first one.
    pub fn frame_at(&self, pos_ms: u64) -> Option<Vec<String>> {
        let n = self.seen(pos_ms);
        self.events[..n].iter().rev().find_map(|e| match &e.kind {
            EventKind::Output(s) => Some(display_lines(s)),
            EventKind::Resize { .. } => None,
        })
    }

    /// The recorded window size at `pos_ms`.
    pub fn size_at(&self, pos_ms: u64) -> (usize, usize) {
        let n = self.seen(pos_ms);
        self.events[..n]
            .iter()
            .rev()
            .find_map(|e| match e.kind {
                EventKind::Resize { width, height } => Some((width, height)),
                EventKind::Output(_) => None,
            })
            .unwrap_or((self.width, self.height))
    }
}

/// A recorded screen as lines of printable text.
fn display_lines(output: &str) -> Vec<String> {
    let screen = output.strip_prefix(CLEAR_HOME).unwrap_or(output);
    screen
        .split("\r\n")
        .map(|line| {
            line.chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect()
        })
        .collect()
}

/// `m:ss` for a position.
pub fn stamp(ms: u64) -> String {
    let secs = ms / 1000;
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// The open replay.
#[derive(Clone, Debug)]
pub struct ReplayState {
    /// The recording (shared, so cloning the overlay copies no frames).
    pub cast: Arc<Cast>,
    pos_ms: u64,
    speed: usize,
    /// While playing: when the position was `anchor.1`.
    anchor: Option<(Instant, u64)>,
    /// A line for the footer (the export's outcome).
    pub note: Option<String>,
}

impl ReplayState {
    /// A replay of `cast`, paused at its start.
    pub fn new(cast: Cast) -> Self {
        Self {
            cast: Arc::new(cast),
            pos_ms: 0,
            speed: DEFAULT_SPEED,
            anchor: None,
            note: None,
        }
    }

    /// Whether it is playing.
    pub fn playing(&self) -> bool {
        self.anchor.is_some()
    }

    /// The playback speed as a multiple of real time.
    pub fn speed(&self) -> f64 {
        SPEEDS[self.speed]
    }

    /// The position at `now` (the stored one while paused).
    pub fn position_ms(&self, now: Instant) -> u64 {
        match self.anchor {
            Some((at, from)) => {
                let elapsed = now.saturating_duration_since(at).as_secs_f64() * self.speed();
                (from + (elapsed * 1000.0).round() as u64).min(self.cast.duration_ms())
            }
            None => self.pos_ms,
        }
    }

    /// The position the view should show: the stored one. [`Self::fire`] keeps
    /// it current while playing.
    pub fn shown_ms(&self) -> u64 {
        self.pos_ms
    }

    /// Bring the stored position up to `now`; ends playback at the end.
    /// Returns whether what is on screen may have changed.
    pub fn fire(&mut self, now: Instant) -> bool {
        if self.anchor.is_none() {
            return false;
        }
        let before = self.cast.seen(self.pos_ms);
        self.pos_ms = self.position_ms(now);
        if self.pos_ms >= self.cast.duration_ms() {
            self.pos_ms = self.cast.duration_ms();
            self.anchor = None;
            return true;
        }
        self.cast.seen(self.pos_ms) != before
    }

    /// Start playing at `now`; from the end it plays from the start.
    pub fn play(&mut self, now: Instant) {
        if self.pos_ms >= self.cast.duration_ms() {
            self.pos_ms = 0;
        }
        if self.cast.events.is_empty() {
            return;
        }
        self.anchor = Some((now, self.pos_ms));
    }

    /// Stop playing where it is.
    pub fn pause(&mut self, now: Instant) {
        self.pos_ms = self.position_ms(now);
        self.anchor = None;
    }

    /// Play when paused, pause when playing.
    pub fn toggle(&mut self, now: Instant) {
        if self.playing() {
            self.pause(now);
        } else {
            self.play(now);
        }
    }

    /// Jump to `ms` (clamped to the recording), keeping play or pause.
    pub fn seek_to(&mut self, now: Instant, ms: u64) {
        let ms = ms.min(self.cast.duration_ms());
        self.pos_ms = ms;
        if self.anchor.is_some() {
            self.anchor = Some((now, ms));
        }
    }

    /// Jump by `delta_ms`, backwards when negative.
    pub fn seek_by(&mut self, now: Instant, delta_ms: i64) {
        let here = self.position_ms(now);
        let to = if delta_ms < 0 {
            here.saturating_sub(delta_ms.unsigned_abs())
        } else {
            here.saturating_add(delta_ms as u64)
        };
        self.seek_to(now, to);
    }

    /// Change the speed one step (`faster` or slower), keeping the position.
    pub fn step_speed(&mut self, now: Instant, faster: bool) {
        let here = self.position_ms(now);
        self.speed = if faster {
            (self.speed + 1).min(SPEEDS.len() - 1)
        } else {
            self.speed.saturating_sub(1)
        };
        if self.anchor.is_some() {
            self.anchor = Some((now, here));
            self.pos_ms = here;
        }
    }

    /// When the next recorded event is due, while playing; `None` while paused
    /// or once there is nothing left to show.
    pub fn deadline(&self) -> Option<Instant> {
        let (at, from) = self.anchor?;
        let after = from.max(self.pos_ms);
        let index = self.cast.events.partition_point(|e| e.at_ms <= after);
        let next = self.cast.events.get(index)?.at_ms;
        let wait = (next.saturating_sub(from)) as f64 / self.speed();
        Some(at + Duration::from_millis(wait.ceil() as u64))
    }

    /// The footer's status: `▶ 0:12 / 1:30  1×` (or `⏸`).
    pub fn status(&self) -> String {
        format!(
            "{} {} / {}  {}×",
            if self.playing() { "▶" } else { "⏸" },
            stamp(self.pos_ms),
            stamp(self.cast.duration_ms()),
            self.speed()
        )
    }

    /// A change to hash into the view's inputs.
    pub fn stamp(&self) -> (u64, bool, usize, Option<String>) {
        (self.pos_ms, self.playing(), self.speed, self.note.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cast_text() -> String {
        [
            r#"{"version":2,"width":8,"height":2,"timestamp":100}"#,
            r#"[0.5,"o","\u001b[2J\u001b[Hone\r\nrow"]"#,
            r#"[2.0,"r","10x3"]"#,
            r#"[3.0,"o","\u001b[2J\u001b[Htwo\u001b[31m\r\nrow"]"#,
        ]
        .join("\n")
    }

    fn cast() -> Cast {
        Cast::parse("gui_1.cast", &cast_text()).unwrap()
    }

    #[test]
    fn parsing_reads_the_header_and_the_rows() {
        let c = cast();
        assert_eq!((c.width, c.height, c.timestamp), (8, 2, 100));
        assert_eq!(c.events.len(), 3);
        assert_eq!(c.duration_ms(), 3000);
        assert_eq!(c.events[0].at_ms, 500);
        assert_eq!(
            c.events[1].kind,
            EventKind::Resize {
                width: 10,
                height: 3
            }
        );
    }

    #[test]
    fn a_frame_is_the_newest_screen_at_or_before_the_position() {
        let c = cast();
        assert_eq!(c.frame_at(0), None, "nothing is on screen before the first");
        assert_eq!(c.frame_at(500), Some(vec!["one".into(), "row".into()]));
        assert_eq!(c.frame_at(2999), Some(vec!["one".into(), "row".into()]));
        // The escape in the second screen is blanked, never interpreted.
        assert_eq!(
            c.frame_at(3000),
            Some(vec!["two [31m".into(), "row".into()])
        );
        assert_eq!(c.size_at(1000), (8, 2));
        assert_eq!(c.size_at(2000), (10, 3));
    }

    #[test]
    fn a_bad_recording_is_refused_with_a_reason_and_a_cut_tail_is_forgiven() {
        assert!(Cast::parse("x", "").unwrap_err().contains("empty"));
        assert!(
            Cast::parse("x", "{\"version\":1,\"width\":1,\"height\":1}")
                .unwrap_err()
                .contains("v2")
        );
        assert!(
            Cast::parse("x", "{\"version\":2,\"width\":0,\"height\":1}")
                .unwrap_err()
                .contains("width")
        );
        let header = r#"{"version":2,"width":4,"height":2}"#;
        assert!(
            Cast::parse("x", &format!("{header}\nnot json\n[1.0,\"o\",\"a\"]"))
                .unwrap_err()
                .contains("event 1")
        );
        let cut =
            Cast::parse("x", &format!("{header}\n[1.0,\"o\",\"a\"]\n[2.0,\"o\",\"b")).unwrap();
        assert_eq!(cut.events.len(), 1, "only the cut line is lost");
        let backwards = Cast::parse(
            "x",
            &format!("{header}\n[2.0,\"o\",\"a\"]\n[1.0,\"o\",\"b\"]"),
        )
        .unwrap();
        assert_eq!(backwards.events[1].at_ms, 2000, "time never runs backwards");
        let ignored = Cast::parse("x", &format!("{header}\n[1.0,\"i\",\"keys\"]")).unwrap();
        assert!(ignored.events.is_empty(), "input events show nothing");
    }

    #[test]
    fn the_text_form_round_trips() {
        let c = cast();
        let again = Cast::parse("gui_1.cast", &c.to_cast_text()).unwrap();
        assert_eq!(again, c);
    }

    #[test]
    fn paused_owns_no_deadline_and_playing_owns_only_the_next_event() {
        let t0 = Instant::now();
        let mut r = ReplayState::new(cast());
        assert!(!r.playing());
        assert_eq!(r.deadline(), None, "a paused replay arms nothing");
        r.play(t0);
        assert_eq!(r.deadline(), Some(t0 + Duration::from_millis(500)));
        assert!(!r.fire(t0 + Duration::from_millis(100)), "nothing new yet");
        assert!(r.fire(t0 + Duration::from_millis(600)), "the first screen");
        assert_eq!(
            r.deadline(),
            Some(t0 + Duration::from_millis(2000)),
            "the quiet stretch is slept through, not ticked"
        );
        r.pause(t0 + Duration::from_millis(700));
        assert_eq!(r.shown_ms(), 700);
        assert_eq!(r.deadline(), None);
    }

    #[test]
    fn playing_to_the_end_stops_and_play_again_restarts() {
        let t0 = Instant::now();
        let mut r = ReplayState::new(cast());
        r.play(t0);
        assert!(r.fire(t0 + Duration::from_secs(10)));
        assert!(!r.playing());
        assert_eq!(r.shown_ms(), 3000);
        assert_eq!(r.deadline(), None, "an ended replay owns no deadline");
        r.toggle(t0 + Duration::from_secs(11));
        assert!(r.playing());
        assert_eq!(r.shown_ms(), 0, "playing from the end starts over");
    }

    #[test]
    fn seek_clamps_and_keeps_play_or_pause() {
        let t0 = Instant::now();
        let mut r = ReplayState::new(cast());
        r.seek_by(t0, -5_000);
        assert_eq!(r.shown_ms(), 0);
        r.seek_by(t0, 1_000);
        assert_eq!((r.shown_ms(), r.playing()), (1000, false));
        r.seek_by(t0, 60_000);
        assert_eq!(r.shown_ms(), 3000);
        r.seek_to(t0, 1_000);
        r.play(t0);
        r.seek_by(t0 + Duration::from_millis(500), 1_000);
        assert!(r.playing());
        assert_eq!(r.position_ms(t0 + Duration::from_millis(500)), 2500);
    }

    #[test]
    fn speed_scales_the_deadline_and_keeps_the_position() {
        let t0 = Instant::now();
        let mut r = ReplayState::new(cast());
        r.step_speed(t0, true);
        assert_eq!(r.speed(), 2.0);
        r.play(t0);
        assert_eq!(r.deadline(), Some(t0 + Duration::from_millis(250)));
        r.step_speed(t0 + Duration::from_millis(100), false);
        assert_eq!(r.speed(), 1.0);
        assert_eq!(r.position_ms(t0 + Duration::from_millis(100)), 200);
        for _ in 0..9 {
            r.step_speed(t0, true);
        }
        assert_eq!(r.speed(), 4.0);
        for _ in 0..9 {
            r.step_speed(t0, false);
        }
        assert_eq!(r.speed(), 0.5);
    }

    #[test]
    fn an_empty_recording_has_nothing_to_play() {
        let t0 = Instant::now();
        let mut r =
            ReplayState::new(Cast::parse("x", r#"{"version":2,"width":4,"height":2}"#).unwrap());
        r.play(t0);
        assert!(!r.playing());
        assert_eq!(r.status(), "⏸ 0:00 / 0:00  1×");
    }

    #[test]
    fn stamps_are_minutes_and_seconds() {
        assert_eq!(stamp(0), "0:00");
        assert_eq!(stamp(61_999), "1:01");
    }
}
