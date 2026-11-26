//! Platform-neutral touch gesture recognition for the browser shell.
//!
//! The recogniser only classifies pointer contacts. The shell remains the
//! owner of app actions, hit testing, and terminal input.

use std::collections::BTreeMap;

/// A classified gesture. Coordinates and deltas are physical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Gesture {
    /// A short, stationary, one-finger contact.
    Tap { x: f32, y: f32 },
    /// A stationary one-finger contact held long enough for a context menu.
    ContextMenu { x: f32, y: f32 },
    /// Two-finger pan delta since the previous sample.
    Scroll { dx: f32, dy: f32 },
    /// Change in distance between two contacts; positive means zoom in.
    Pinch { delta: f32 },
}

#[derive(Clone, Copy, Debug)]
struct Contact {
    start: (f32, f32),
    current: (f32, f32),
    started_ms: u64,
    moved_beyond_slop: bool,
}

/// Pointer event supplied by a platform shell.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TouchEvent {
    /// A contact began.
    Start { id: u64, x: f32, y: f32, at_ms: u64 },
    /// A contact moved.
    Move { id: u64, x: f32, y: f32, at_ms: u64 },
    /// A contact ended.
    End { id: u64, x: f32, y: f32, at_ms: u64 },
    /// A contact was cancelled by the platform.
    Cancel { id: u64 },
}

/// Small, deterministic touch recogniser. Times are monotonic milliseconds.
#[derive(Clone, Debug, Default)]
pub struct TouchRecognizer {
    contacts: BTreeMap<u64, Contact>,
    previous_pair: Option<((f32, f32), (f32, f32))>,
    long_press_sent: bool,
    multi_touch: bool,
}

impl TouchRecognizer {
    /// Consume one platform event and return any completed gesture.
    pub fn feed(&mut self, event: TouchEvent) -> Option<Gesture> {
        match event {
            TouchEvent::Start { id, x, y, at_ms } => {
                if !self.contacts.is_empty() {
                    self.multi_touch = true;
                }
                self.contacts.insert(
                    id,
                    Contact {
                        start: (x, y),
                        current: (x, y),
                        started_ms: at_ms,
                        moved_beyond_slop: false,
                    },
                );
                self.previous_pair = self.pair();
                None
            }
            TouchEvent::Move { id, x, y, .. } => {
                let c = self.contacts.get_mut(&id)?;
                c.current = (x, y);
                c.moved_beyond_slop |=
                    distance(c.start, c.current) > crate::ui::tokens::touch::TAP_SLOP;
                let pair = self.pair()?;
                let old = self.previous_pair.replace(pair)?;
                let before = distance(old.0, old.1);
                let after = distance(pair.0, pair.1);
                let delta = after - before;
                if delta.abs() >= crate::ui::tokens::touch::PINCH_MIN_DELTA {
                    Some(Gesture::Pinch { delta })
                } else {
                    let dx = ((pair.0.0 + pair.1.0) - (old.0.0 + old.1.0)) / 2.0;
                    let dy = ((pair.0.1 + pair.1.1) - (old.0.1 + old.1.1)) / 2.0;
                    if dx.abs() + dy.abs() >= crate::ui::tokens::touch::MOVE_MIN_DELTA {
                        Some(Gesture::Scroll { dx, dy })
                    } else {
                        None
                    }
                }
            }
            TouchEvent::End { id, x, y, at_ms } => {
                let c = self.contacts.remove(&id)?;
                let moved = c.moved_beyond_slop
                    || distance(c.start, (x, y)) > crate::ui::tokens::touch::TAP_SLOP;
                self.previous_pair = self.pair();
                if self.contacts.is_empty() {
                    let was_multi = std::mem::take(&mut self.multi_touch);
                    self.long_press_sent = false;
                    if was_multi || moved {
                        return None;
                    }
                    let held = at_ms.saturating_sub(c.started_ms);
                    if held < crate::ui::tokens::touch::LONG_PRESS_MS {
                        Some(Gesture::Tap { x, y })
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            TouchEvent::Cancel { id } => {
                self.contacts.remove(&id);
                self.previous_pair = self.pair();
                if self.contacts.is_empty() {
                    self.multi_touch = false;
                    self.long_press_sent = false;
                }
                None
            }
        }
    }

    /// Emit a long-press without waiting for a finger-up event.
    pub fn tick(&mut self, now_ms: u64) -> Option<Gesture> {
        if self.contacts.len() != 1 || self.multi_touch || self.long_press_sent {
            return None;
        }
        let c = *self.contacts.values().next()?;
        if c.moved_beyond_slop
            || now_ms.saturating_sub(c.started_ms) < crate::ui::tokens::touch::LONG_PRESS_MS
        {
            return None;
        }
        self.long_press_sent = true;
        Some(Gesture::ContextMenu {
            x: c.current.0,
            y: c.current.1,
        })
    }

    /// The pending long-press deadline, present only while one eligible
    /// contact remains down.
    pub fn next_deadline_ms(&self) -> Option<u64> {
        if self.contacts.len() != 1 || self.multi_touch || self.long_press_sent {
            return None;
        }
        let contact = self.contacts.values().next()?;
        (!contact.moved_beyond_slop).then_some(
            contact
                .started_ms
                .saturating_add(crate::ui::tokens::touch::LONG_PRESS_MS),
        )
    }

    fn pair(&self) -> Option<((f32, f32), (f32, f32))> {
        if self.contacts.len() != 2 {
            return None;
        }
        let mut it = self.contacts.values();
        Some((it.next()?.current, it.next()?.current))
    }
}

fn distance(a: (f32, f32), b: (f32, f32)) -> f32 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tokens::touch;

    #[test]
    fn tap_and_long_press_are_distinguished_and_long_press_fires_once() {
        let mut g = TouchRecognizer::default();
        g.feed(TouchEvent::Start {
            id: 1,
            x: 10.0,
            y: 12.0,
            at_ms: 0,
        });
        assert_eq!(
            g.feed(TouchEvent::End {
                id: 1,
                x: 10.0,
                y: 12.0,
                at_ms: touch::LONG_PRESS_MS - 1
            }),
            Some(Gesture::Tap { x: 10.0, y: 12.0 })
        );
        g.feed(TouchEvent::Start {
            id: 1,
            x: 10.0,
            y: 12.0,
            at_ms: 20,
        });
        assert_eq!(
            g.tick(20 + touch::LONG_PRESS_MS),
            Some(Gesture::ContextMenu { x: 10.0, y: 12.0 })
        );
        assert_eq!(g.tick(20 + touch::LONG_PRESS_MS + 1), None);
        assert_eq!(g.next_deadline_ms(), None);
        assert_eq!(
            g.feed(TouchEvent::End {
                id: 1,
                x: 10.0,
                y: 12.0,
                at_ms: 20 + touch::LONG_PRESS_MS
            }),
            None
        );
    }

    #[test]
    fn two_finger_motion_reports_scroll_and_pinch() {
        let mut g = TouchRecognizer::default();
        g.feed(TouchEvent::Start {
            id: 1,
            x: 0.0,
            y: 0.0,
            at_ms: 0,
        });
        g.feed(TouchEvent::Start {
            id: 2,
            x: 20.0,
            y: 0.0,
            at_ms: 0,
        });
        assert!(
            matches!(g.feed(TouchEvent::Move { id: 1, x: 0.0, y: 12.0, at_ms: 1 }), Some(Gesture::Scroll { dy, .. }) if dy > 0.0)
        );
        assert!(
            matches!(g.feed(TouchEvent::Move { id: 2, x: 45.0, y: 12.0, at_ms: 2 }), Some(Gesture::Pinch { delta }) if delta > 0.0)
        );
    }

    #[test]
    fn moving_or_cancelled_contacts_never_turn_into_taps() {
        let mut g = TouchRecognizer::default();
        g.feed(TouchEvent::Start {
            id: 4,
            x: 0.0,
            y: 0.0,
            at_ms: 0,
        });
        assert_eq!(
            g.feed(TouchEvent::End {
                id: 4,
                x: touch::TAP_SLOP + 1.0,
                y: 0.0,
                at_ms: 1
            }),
            None
        );
        g.feed(TouchEvent::Start {
            id: 5,
            x: 0.0,
            y: 0.0,
            at_ms: 2,
        });
        assert_eq!(g.feed(TouchEvent::Cancel { id: 5 }), None);
    }

    #[test]
    fn returning_within_slop_does_not_restore_tap_or_long_press_eligibility() {
        let mut recognizer = TouchRecognizer::default();
        recognizer.feed(TouchEvent::Start {
            id: 1,
            x: 0.0,
            y: 0.0,
            at_ms: 0,
        });
        recognizer.feed(TouchEvent::Move {
            id: 1,
            x: touch::TAP_SLOP + 1.0,
            y: 0.0,
            at_ms: 10,
        });
        recognizer.feed(TouchEvent::Move {
            id: 1,
            x: 0.0,
            y: 0.0,
            at_ms: 20,
        });

        assert_eq!(recognizer.next_deadline_ms(), None);
        assert_eq!(recognizer.tick(touch::LONG_PRESS_MS), None);
        assert_eq!(
            recognizer.feed(TouchEvent::End {
                id: 1,
                x: 0.0,
                y: 0.0,
                at_ms: 30,
            }),
            None
        );
    }

    #[test]
    fn three_contacts_do_not_emit_two_finger_gestures() {
        let mut recognizer = TouchRecognizer::default();
        for (id, x) in [(1, 0.0), (2, 20.0), (3, 40.0)] {
            recognizer.feed(TouchEvent::Start {
                id,
                x,
                y: 0.0,
                at_ms: 0,
            });
        }

        assert_eq!(
            recognizer.feed(TouchEvent::Move {
                id: 1,
                x: 0.0,
                y: 20.0,
                at_ms: 1,
            }),
            None
        );
        assert_eq!(
            recognizer.feed(TouchEvent::Move {
                id: 2,
                x: 30.0,
                y: 20.0,
                at_ms: 2,
            }),
            None
        );
    }

    #[test]
    fn long_press_is_a_pending_deadline_and_release_does_not_open_the_menu() {
        let mut recognizer = TouchRecognizer::default();
        recognizer.feed(TouchEvent::Start {
            id: 9,
            x: 4.0,
            y: 6.0,
            at_ms: 100,
        });
        assert_eq!(
            recognizer.next_deadline_ms(),
            Some(100 + touch::LONG_PRESS_MS)
        );
        assert_eq!(
            recognizer.feed(TouchEvent::End {
                id: 9,
                x: 4.0,
                y: 6.0,
                at_ms: 100 + touch::LONG_PRESS_MS,
            }),
            None
        );
        assert_eq!(recognizer.next_deadline_ms(), None);
    }
}
