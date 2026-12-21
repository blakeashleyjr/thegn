//! Backend-agnostic input. A tile never sees crossterm or termwiz types: each
//! host maps its native events into these. thegn translates termwiz in
//! `apps/input.rs`; the standalone harness translates crossterm via
//! `from_crossterm` / `from_crossterm_event` (feature `standalone`).
//!
//! These types are the canonical definitions — embedded app crates re-export
//! them so each app library and the host agree on one input vocabulary.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl Modifiers {
    pub const NONE: Modifiers = Modifiers {
        ctrl: false,
        alt: false,
        shift: false,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Escape,
    Backspace,
    Delete,
    Tab,
    BackTab,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Function(u8),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEvent {
    Key {
        key: Key,
        modifiers: Modifiers,
    },
    Paste(String),
    Resize(u16, u16),
    /// Host heartbeat — no input, just an opportunity to pump.
    Tick,
}

impl InputEvent {
    pub fn key(key: Key) -> Self {
        Self::Key {
            key,
            modifiers: Modifiers::NONE,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputResult {
    /// The UI handled it (likely needs a redraw).
    Consumed,
    /// Not ours — the host may route it elsewhere.
    Ignored,
    /// The user asked to leave (standalone: quit; embedded: host decides).
    Exit,
}

/// One active native touch contact in logical frontend coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TouchPoint {
    pub id: u64,
    pub x: f32,
    pub y: f32,
}

/// A timestamped snapshot of all active contacts. An empty snapshot releases
/// every contact. Hosts should send snapshots while a contact is held so a
/// long press can be recognized without consulting a platform clock here.
#[derive(Debug, Clone, PartialEq)]
pub struct TouchFrame {
    pub at_ms: u64,
    pub contacts: Vec<TouchPoint>,
}

/// Frontend-neutral gestures recognized from [`TouchFrame`] snapshots.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TouchGesture {
    Tap {
        x: f32,
        y: f32,
    },
    LongPress {
        x: f32,
        y: f32,
    },
    /// Positive `delta_y` scrolls toward older terminal output.
    Scrollback {
        delta_y: f32,
    },
    /// `scale > 1` means the contacts moved apart; values are frame-to-frame.
    Pinch {
        scale: f32,
        center_x: f32,
        center_y: f32,
    },
}

/// Deterministic recognizer for the native touchscreen gestures shared by
/// frontends. It owns no platform types or clocks; callers supply timestamps.
#[derive(Debug, Clone)]
pub struct TouchReducer {
    previous: Vec<TouchPoint>,
    started_at_ms: u64,
    start_x: f32,
    start_y: f32,
    long_press_sent: bool,
    tap_suppressed: bool,
    two_mode: TwoMode,
    previous_center: (f32, f32),
    previous_distance: f32,
    initial_center_y: f32,
    initial_distance: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TwoMode {
    Idle,
    Undecided,
    Scrollback,
    Pinch,
}

impl Default for TouchReducer {
    fn default() -> Self {
        Self {
            previous: Vec::new(),
            started_at_ms: 0,
            start_x: 0.0,
            start_y: 0.0,
            long_press_sent: false,
            tap_suppressed: false,
            two_mode: TwoMode::Idle,
            previous_center: (0.0, 0.0),
            previous_distance: 0.0,
            initial_center_y: 0.0,
            initial_distance: 0.0,
        }
    }
}

impl TouchReducer {
    const TAP_SLOP: f32 = 8.0;
    const LONG_PRESS_MS: u64 = 500;
    const PINCH_EPSILON: f32 = 0.001;

    /// Consume one deterministic contact snapshot and return any gestures
    /// recognized at its timestamp. Contacts are ordered by id for stable
    /// selection when a host reports more than two.
    pub fn feed(&mut self, frame: TouchFrame) -> Vec<TouchGesture> {
        let mut contacts = frame.contacts;
        if contacts
            .iter()
            .any(|point| !point.x.is_finite() || !point.y.is_finite())
        {
            return Vec::new();
        }
        contacts.sort_by_key(|point| point.id);
        let mut gestures = Vec::new();

        match (self.previous.len(), contacts.len()) {
            (0, 1) => {
                let point = contacts[0];
                self.started_at_ms = frame.at_ms;
                self.start_x = point.x;
                self.start_y = point.y;
                self.long_press_sent = false;
                self.tap_suppressed = false;
            }
            (1, 1) if self.previous[0].id == contacts[0].id => {
                let point = contacts[0];
                let moved = distance(self.start_x, self.start_y, point.x, point.y);
                if moved > Self::TAP_SLOP {
                    self.tap_suppressed = true;
                }
                if !self.tap_suppressed
                    && !self.long_press_sent
                    && frame.at_ms.saturating_sub(self.started_at_ms) >= Self::LONG_PRESS_MS
                {
                    gestures.push(TouchGesture::LongPress {
                        x: self.start_x,
                        y: self.start_y,
                    });
                    self.long_press_sent = true;
                }
            }
            (1, 1) => {
                let point = contacts[0];
                self.started_at_ms = frame.at_ms;
                self.start_x = point.x;
                self.start_y = point.y;
                self.long_press_sent = false;
                self.tap_suppressed = true;
            }
            (1, 0) => {
                let point = self.previous[0];
                if !self.tap_suppressed
                    && !self.long_press_sent
                    && frame.at_ms.saturating_sub(self.started_at_ms) < Self::LONG_PRESS_MS
                    && distance(self.start_x, self.start_y, point.x, point.y) <= Self::TAP_SLOP
                {
                    gestures.push(TouchGesture::Tap {
                        x: self.start_x,
                        y: self.start_y,
                    });
                }
            }
            (_, 2)
                if self.previous.len() != 2
                    || self.two_mode == TwoMode::Idle
                    || !same_contact_ids(&self.previous, &contacts) =>
            {
                let (center, separation) = pair_geometry(&contacts);
                self.two_mode = TwoMode::Undecided;
                self.previous_center = center;
                self.initial_center_y = center.1;
                self.previous_distance = separation;
                self.initial_distance = separation;
                self.tap_suppressed = true;
            }
            (2, 2)
                if contacts
                    .iter()
                    .map(|p| p.id)
                    .eq(self.previous.iter().map(|p| p.id)) =>
            {
                let (center, separation) = pair_geometry(&contacts);
                if self.two_mode == TwoMode::Undecided {
                    if (separation - self.initial_distance).abs() > Self::TAP_SLOP {
                        self.two_mode = TwoMode::Pinch;
                    } else if (center.1 - self.initial_center_y).abs() > Self::TAP_SLOP {
                        self.two_mode = TwoMode::Scrollback;
                    }
                }
                match self.two_mode {
                    TwoMode::Scrollback => {
                        let delta_y = self.previous_center.1 - center.1;
                        if delta_y != 0.0 {
                            gestures.push(TouchGesture::Scrollback { delta_y });
                        }
                    }
                    TwoMode::Pinch
                        if self.previous_distance > Self::PINCH_EPSILON
                            && separation > Self::PINCH_EPSILON =>
                    {
                        let scale = separation / self.previous_distance;
                        if scale.is_finite() && scale > 0.0 && scale != 1.0 {
                            gestures.push(TouchGesture::Pinch {
                                scale,
                                center_x: center.0,
                                center_y: center.1,
                            });
                        }
                    }
                    _ => {}
                }
                self.previous_center = center;
                self.previous_distance = separation;
            }
            _ => {
                if contacts.len() >= 2 {
                    self.tap_suppressed = true;
                }
                if contacts.len() < 2 {
                    self.two_mode = TwoMode::Idle;
                }
                if contacts.len() == 1 && self.previous.len() != 1 {
                    let point = contacts[0];
                    self.started_at_ms = frame.at_ms;
                    self.start_x = point.x;
                    self.start_y = point.y;
                    self.long_press_sent = false;
                    self.tap_suppressed = true;
                }
            }
        }

        self.previous = contacts;
        gestures
    }
}

fn distance(x1: f32, y1: f32, x2: f32, y2: f32) -> f32 {
    ((x2 - x1).powi(2) + (y2 - y1).powi(2)).sqrt()
}

fn pair_geometry(points: &[TouchPoint]) -> ((f32, f32), f32) {
    let a = points[0];
    let b = points[1];
    (
        ((a.x + b.x) / 2.0, (a.y + b.y) / 2.0),
        distance(a.x, a.y, b.x, b.y),
    )
}

fn same_contact_ids(previous: &[TouchPoint], current: &[TouchPoint]) -> bool {
    previous
        .iter()
        .map(|point| point.id)
        .eq(current.iter().map(|point| point.id))
}

/// Map a crossterm key event; `None` for keys this vocabulary has no concept
/// of. Uses ratatui's bundled crossterm so the version always matches.
#[cfg(feature = "standalone")]
pub fn from_crossterm(ev: &ratatui::crossterm::event::KeyEvent) -> Option<InputEvent> {
    use ratatui::crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};
    // crossterm emits Press/Repeat/Release on terminals with the kitty
    // protocol; tiles only care about presses (and repeats).
    if ev.kind == KeyEventKind::Release {
        return None;
    }
    let modifiers = Modifiers {
        ctrl: ev.modifiers.contains(KeyModifiers::CONTROL),
        alt: ev.modifiers.contains(KeyModifiers::ALT),
        shift: ev.modifiers.contains(KeyModifiers::SHIFT),
    };
    let key = match ev.code {
        KeyCode::Char(c) => Key::Char(c),
        KeyCode::Enter => Key::Enter,
        KeyCode::Esc => Key::Escape,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Delete => Key::Delete,
        KeyCode::Tab => Key::Tab,
        KeyCode::BackTab => Key::BackTab,
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::F(n) => Key::Function(n),
        _ => return None,
    };
    Some(InputEvent::Key { key, modifiers })
}

/// Map a full crossterm event (key/paste/resize) into an [`InputEvent`].
/// `None` for events with no tile-level meaning (mouse, focus, raw key kinds).
#[cfg(feature = "standalone")]
pub fn from_crossterm_event(ev: ratatui::crossterm::event::Event) -> Option<InputEvent> {
    use ratatui::crossterm::event::Event;
    match ev {
        Event::Key(k) => from_crossterm(&k),
        Event::Paste(s) => Some(InputEvent::Paste(s)),
        Event::Resize(cols, rows) => Some(InputEvent::Resize(cols, rows)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(at_ms: u64, contacts: &[(u64, f32, f32)]) -> TouchFrame {
        TouchFrame {
            at_ms,
            contacts: contacts
                .iter()
                .map(|&(id, x, y)| TouchPoint { id, x, y })
                .collect(),
        }
    }

    #[test]
    fn touch_tap_and_long_press_are_exclusive_and_timestamped() {
        let mut reducer = TouchReducer::default();
        assert!(reducer.feed(frame(10, &[(4, 20.0, 30.0)])).is_empty());
        assert_eq!(
            reducer.feed(frame(120, &[])),
            [TouchGesture::Tap { x: 20.0, y: 30.0 }]
        );

        let mut reducer = TouchReducer::default();
        reducer.feed(frame(0, &[(1, 3.0, 5.0)]));
        assert!(reducer.feed(frame(499, &[(1, 3.0, 5.0)])).is_empty());
        assert_eq!(
            reducer.feed(frame(500, &[(1, 3.0, 5.0)])),
            [TouchGesture::LongPress { x: 3.0, y: 5.0 }]
        );
        assert!(reducer.feed(frame(700, &[])).is_empty());

        // A dropped held snapshot must not turn a long hold into a tap.
        let mut reducer = TouchReducer::default();
        reducer.feed(frame(0, &[(1, 3.0, 5.0)]));
        assert!(reducer.feed(frame(500, &[])).is_empty());
    }

    #[test]
    fn touch_motion_cancels_tap_and_two_finger_vertical_motion_scrolls_back() {
        let mut reducer = TouchReducer::default();
        reducer.feed(frame(0, &[(1, 0.0, 0.0)]));
        reducer.feed(frame(20, &[(1, 12.0, 0.0)]));
        assert!(reducer.feed(frame(30, &[])).is_empty());

        let mut reducer = TouchReducer::default();
        reducer.feed(frame(0, &[(1, 0.0, 20.0), (2, 20.0, 20.0)]));
        assert_eq!(
            reducer.feed(frame(16, &[(1, 0.0, 5.0), (2, 20.0, 5.0)])),
            [TouchGesture::Scrollback { delta_y: 15.0 }]
        );
        assert!(
            reducer
                .feed(frame(600, &[(1, 0.0, 5.0), (2, 20.0, 5.0)]))
                .is_empty()
        );
        assert!(reducer.feed(frame(610, &[])).is_empty());
    }

    #[test]
    fn touch_two_finger_separation_emits_frame_to_frame_pinch_scale() {
        let mut reducer = TouchReducer::default();
        reducer.feed(frame(0, &[(2, 10.0, 10.0), (1, 0.0, 10.0)]));
        assert_eq!(
            reducer.feed(frame(16, &[(1, -10.0, 10.0), (2, 20.0, 10.0)])),
            [TouchGesture::Pinch {
                scale: 3.0,
                center_x: 5.0,
                center_y: 10.0,
            }]
        );
    }

    #[test]
    fn touch_pinch_skips_near_zero_separation() {
        let mut reducer = TouchReducer::default();
        reducer.feed(frame(0, &[(1, 0.0, 10.0), (2, 10.0, 10.0)]));
        assert!(
            reducer
                .feed(frame(16, &[(1, 5.0, 10.0), (2, 5.0005, 10.0)]))
                .is_empty()
        );
    }

    #[test]
    fn touch_pinch_skips_zero_scale_after_distance_overflow() {
        let mut reducer = TouchReducer::default();
        reducer.feed(frame(0, &[(1, 0.0, 10.0), (2, 1.0e20, 10.0)]));
        assert!(
            reducer
                .feed(frame(16, &[(1, 0.0, 10.0), (2, 10.0, 10.0)]))
                .is_empty()
        );
    }

    #[test]
    fn touch_non_finite_frame_is_ignored_without_losing_long_press_state() {
        let mut reducer = TouchReducer::default();
        reducer.feed(frame(0, &[(1, 3.0, 5.0)]));
        assert!(reducer.feed(frame(500, &[(1, f32::NAN, 5.0)])).is_empty());
        assert_eq!(
            reducer.feed(frame(501, &[(1, 3.0, 5.0)])),
            [TouchGesture::LongPress { x: 3.0, y: 5.0 }]
        );
    }

    #[test]
    fn touch_replacing_a_finger_starts_a_fresh_two_finger_gesture() {
        let mut reducer = TouchReducer::default();
        reducer.feed(frame(0, &[(1, 0.0, 0.0), (2, 20.0, 0.0)]));
        assert!(
            reducer
                .feed(frame(16, &[(2, 20.0, 0.0), (3, 0.0, 0.0)]))
                .is_empty()
        );
        assert_eq!(
            reducer.feed(frame(32, &[(2, 20.0, 12.0), (3, 0.0, 12.0)])),
            [TouchGesture::Scrollback { delta_y: -12.0 }]
        );
        assert!(reducer.feed(frame(600, &[])).is_empty());
    }

    #[test]
    fn key_helper_defaults_to_no_mods() {
        assert_eq!(
            InputEvent::key(Key::Enter),
            InputEvent::Key {
                key: Key::Enter,
                modifiers: Modifiers::NONE,
            }
        );
    }
}
