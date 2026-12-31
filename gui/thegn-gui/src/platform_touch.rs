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
    /// Pan delta since the previous recognized gesture. Two fingers anchor it
    /// at their current centroid; one finger anchors it where it went down, so
    /// the surface under the start keeps scrolling when the finger leaves it.
    Scroll { x: f32, y: f32, dx: f32, dy: f32 },
    /// A held contact, or one on a [`ContactRole::Drag`] target, started to
    /// move: a primary-button drag from `from`,
    /// now at `(x, y)`.
    DragStart { from: (f32, f32), x: f32, y: f32 },
    /// The drag moved.
    DragMove { x: f32, y: f32 },
    /// The drag ended: the finger lifted, was cancelled, or was joined by
    /// another one.
    DragEnd { x: f32, y: f32 },
    /// Change in distance between two contacts; positive means zoom in.
    Pinch { delta: f32 },
}

/// What a contact went down on, which decides what moving it does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ContactRole {
    /// Anything that scrolls, or that nothing moves: one finger scrolls it.
    #[default]
    Scroll,
    /// A resize edge, a splitter or a scrollbar: moving drags it at once,
    /// without a long press first.
    Drag,
    /// A key of the accessory row: it can be tapped or held, but moving it
    /// does nothing, and no pair it is part of scrolls or pinches.
    Press,
}

#[derive(Clone, Copy, Debug)]
struct Contact {
    role: ContactRole,
    start: (f32, f32),
    current: (f32, f32),
    /// Where the last one-finger scroll was reported.
    scrolled_to: (f32, f32),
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

/// Feed one platform event, giving a new contact the role of what is under it
/// in `app`. Only touch shells (and tests) call it.
#[cfg(any(target_arch = "wasm32", target_os = "ios", target_os = "android", test))]
pub(crate) fn feed_app(
    touch: &mut TouchRecognizer,
    app: &crate::app::App,
    event: TouchEvent,
) -> Option<Gesture> {
    let gesture = touch.feed(event);
    if let TouchEvent::Start { id, x, y, .. } = event {
        touch.set_role(id, app.touch_role(x, y));
    }
    gesture
}

/// Translate a recognized gesture through the frontend-neutral app input
/// boundary. The boolean tells browser shells whether a tap should activate
/// the hidden IME input. Only touch shells (and tests) call it.
#[cfg(any(target_arch = "wasm32", target_os = "ios", target_os = "android", test))]
pub(crate) fn gesture_events(gesture: Gesture) -> (Vec<crate::app::UiEvent>, bool) {
    use crate::actions::UiAction;
    use crate::app::{PointerButton, UiEvent};

    let events = match gesture {
        Gesture::Tap { x, y } => vec![
            UiEvent::PointerMoved { x, y },
            UiEvent::Button {
                button: PointerButton::Left,
                pressed: true,
            },
            UiEvent::Button {
                button: PointerButton::Left,
                pressed: false,
            },
        ],
        Gesture::ContextMenu { x, y } => vec![
            UiEvent::PointerMoved { x, y },
            UiEvent::Button {
                button: PointerButton::Right,
                pressed: true,
            },
            UiEvent::Button {
                button: PointerButton::Right,
                pressed: false,
            },
        ],
        Gesture::Scroll { x, y, dx, dy } => vec![UiEvent::WheelAt {
            x,
            y,
            dx: -dx,
            dy: -dy,
            pixels: true,
        }],
        Gesture::DragStart { from, x, y } => vec![
            UiEvent::TouchDragStart {
                x: from.0,
                y: from.1,
            },
            UiEvent::PointerMoved { x, y },
        ],
        Gesture::DragMove { x, y } => vec![UiEvent::PointerMoved { x, y }],
        Gesture::DragEnd { x, y } => vec![
            UiEvent::PointerMoved { x, y },
            UiEvent::Button {
                button: PointerButton::Left,
                pressed: false,
            },
        ],
        Gesture::Pinch { delta } => vec![UiEvent::Action(if delta > 0.0 {
            UiAction::ZoomIn
        } else {
            UiAction::ZoomOut
        })],
    };
    (events, matches!(gesture, Gesture::Tap { .. }))
}

/// Small, deterministic touch recogniser. Times are monotonic milliseconds.
#[derive(Clone, Debug)]
pub struct TouchRecognizer {
    /// Physical pixels per logical pixel; the thresholds are logical.
    scale: f32,
    contacts: BTreeMap<u64, Contact>,
    previous_pair: Option<((f32, f32), (f32, f32))>,
    long_press_sent: bool,
    multi_touch: bool,
    /// A `DragStart` was reported and its `DragEnd` was not.
    dragging: bool,
}

impl Default for TouchRecognizer {
    fn default() -> Self {
        Self::new(1.0)
    }
}

impl TouchRecognizer {
    /// A recogniser for a window with this scale factor.
    pub fn new(scale: f32) -> Self {
        let mut recognizer = Self {
            scale: 1.0,
            contacts: BTreeMap::new(),
            previous_pair: None,
            long_press_sent: false,
            multi_touch: false,
            dragging: false,
        };
        recognizer.set_scale(scale);
        recognizer
    }

    /// Follow the window's scale factor. A factor that is not a positive
    /// number is ignored.
    pub fn set_scale(&mut self, scale: f32) {
        if scale.is_finite() && scale > 0.0 {
            self.scale = scale;
        }
    }

    /// Forget every contact (focus loss, suspend). Returns the end of a drag
    /// that was in progress, so the app never keeps a button held.
    pub fn reset(&mut self) -> Option<Gesture> {
        let end = self.end_drag();
        *self = Self::new(self.scale);
        end
    }

    /// Say what the contact `id` went down on. Until then it is
    /// [`ContactRole::Scroll`].
    pub fn set_role(&mut self, id: u64, role: ContactRole) {
        if let Some(c) = self.contacts.get_mut(&id) {
            c.role = role;
        }
    }

    /// Consume one platform event and return any completed gesture.
    pub fn feed(&mut self, event: TouchEvent) -> Option<Gesture> {
        match event {
            TouchEvent::Start { id, x, y, at_ms } => {
                // A second finger ends a one-finger drag.
                let end = self.end_drag();
                if !self.contacts.is_empty() {
                    self.multi_touch = true;
                }
                self.contacts.insert(
                    id,
                    Contact {
                        role: ContactRole::default(),
                        start: (x, y),
                        current: (x, y),
                        scrolled_to: (x, y),
                        started_ms: at_ms,
                        moved_beyond_slop: false,
                    },
                );
                self.previous_pair = self.pair();
                end
            }
            TouchEvent::Move { id, x, y, .. } => {
                let slop = crate::ui::tokens::touch::TAP_SLOP * self.scale;
                let pinch_min = crate::ui::tokens::touch::PINCH_MIN_DELTA * self.scale;
                let move_min = crate::ui::tokens::touch::MOVE_MIN_DELTA * self.scale;
                let c = self.contacts.get_mut(&id)?;
                c.current = (x, y);
                c.moved_beyond_slop |= distance(c.start, c.current) > slop;
                if self.contacts.len() == 1 && !self.multi_touch {
                    return self.single_contact_move(id, move_min);
                }
                let pair = self.pair()?;
                let old = *self.previous_pair.get_or_insert(pair);
                let before = distance(old.0, old.1);
                let after = distance(pair.0, pair.1);
                let delta = after - before;
                let dx = ((pair.0.0 + pair.1.0) - (old.0.0 + old.1.0)) / 2.0;
                let dy = ((pair.0.1 + pair.1.1) - (old.0.1 + old.1.1)) / 2.0;
                let centroid_delta = dx.hypot(dy);
                if delta.abs() >= pinch_min && centroid_delta < move_min * 0.5 {
                    self.previous_pair = Some(pair);
                    Some(Gesture::Pinch { delta })
                } else if delta.abs() < pinch_min && dx.abs() + dy.abs() >= move_min {
                    self.previous_pair = Some(pair);
                    Some(Gesture::Scroll {
                        x: (pair.0.0 + pair.1.0) / 2.0,
                        y: (pair.0.1 + pair.1.1) / 2.0,
                        dx,
                        dy,
                    })
                } else {
                    None
                }
            }
            TouchEvent::End { id, x, y, at_ms } => {
                let slop = crate::ui::tokens::touch::TAP_SLOP * self.scale;
                let c = self.contacts.remove(&id)?;
                let moved = c.moved_beyond_slop || distance(c.start, (x, y)) > slop;
                self.previous_pair = self.pair();
                if self.contacts.is_empty() {
                    let was_multi = std::mem::take(&mut self.multi_touch);
                    self.long_press_sent = false;
                    if std::mem::take(&mut self.dragging) {
                        return Some(Gesture::DragEnd { x, y });
                    }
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
                // Only a lone contact drags, so a known id is the dragging one.
                let end = if self.contacts.contains_key(&id) {
                    self.end_drag()
                } else {
                    None
                };
                self.contacts.remove(&id);
                self.previous_pair = self.pair();
                if self.contacts.is_empty() {
                    self.multi_touch = false;
                    self.long_press_sent = false;
                }
                end
            }
        }
    }

    /// The only contact moved: past the slop it scrolls, or drags when it was
    /// held long enough first or is on something that only drags.
    fn single_contact_move(&mut self, id: u64, move_min: f32) -> Option<Gesture> {
        let c = self.contacts.get_mut(&id)?;
        if !c.moved_beyond_slop {
            return None;
        }
        let (x, y) = c.current;
        if c.role == ContactRole::Press {
            return None;
        }
        if self.long_press_sent || c.role == ContactRole::Drag {
            return Some(if std::mem::replace(&mut self.dragging, true) {
                Gesture::DragMove { x, y }
            } else {
                Gesture::DragStart {
                    from: c.start,
                    x,
                    y,
                }
            });
        }
        let (dx, dy) = (x - c.scrolled_to.0, y - c.scrolled_to.1);
        if dx.abs() + dy.abs() < move_min {
            return None;
        }
        c.scrolled_to = c.current;
        Some(Gesture::Scroll {
            x: c.start.0,
            y: c.start.1,
            dx,
            dy,
        })
    }

    /// End the drag in progress, if any, where its contact last was.
    fn end_drag(&mut self) -> Option<Gesture> {
        if !std::mem::take(&mut self.dragging) {
            return None;
        }
        let (x, y) = self.contacts.values().next()?.current;
        Some(Gesture::DragEnd { x, y })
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

    /// The two contacts of a two-finger gesture. A finger on the key row does
    /// not make one.
    fn pair(&self) -> Option<((f32, f32), (f32, f32))> {
        if self.contacts.len() != 2 || self.contacts.values().any(|c| c.role == ContactRole::Press)
        {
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

    fn start(id: u64, x: f32, y: f32, at_ms: u64) -> TouchEvent {
        TouchEvent::Start { id, x, y, at_ms }
    }

    fn moved(id: u64, x: f32, y: f32, at_ms: u64) -> TouchEvent {
        TouchEvent::Move { id, x, y, at_ms }
    }

    fn end(id: u64, x: f32, y: f32, at_ms: u64) -> TouchEvent {
        TouchEvent::End { id, x, y, at_ms }
    }

    #[test]
    fn finger_wobble_on_a_dense_screen_is_still_a_tap_or_a_long_press() {
        let mut g = TouchRecognizer::new(3.0);
        g.feed(start(1, 100.0, 100.0, 0));
        assert_eq!(g.feed(moved(1, 120.0, 100.0, 10)), None);
        assert_eq!(
            g.feed(end(1, 120.0, 100.0, 20)),
            Some(Gesture::Tap { x: 120.0, y: 100.0 })
        );
        g.feed(start(1, 100.0, 100.0, 100));
        assert_eq!(g.feed(moved(1, 100.0, 120.0, 110)), None);
        assert_eq!(
            g.tick(100 + touch::LONG_PRESS_MS),
            Some(Gesture::ContextMenu { x: 100.0, y: 120.0 })
        );
        // The same wobble at scale 1 is a movement.
        g.reset();
        g.set_scale(1.0);
        g.feed(start(1, 100.0, 100.0, 1000));
        assert!(matches!(
            g.feed(moved(1, 120.0, 100.0, 1010)),
            Some(Gesture::Scroll { .. })
        ));
    }

    #[test]
    fn a_one_finger_drag_scrolls_by_the_distance_the_finger_moved() {
        let mut g = TouchRecognizer::new(3.0);
        g.feed(start(1, 50.0, 400.0, 0));
        let mut total = 0.0;
        for step in 1..=20u64 {
            match g.feed(moved(1, 50.0, 400.0 - 10.0 * step as f32, step)) {
                Some(Gesture::Scroll { x, y, dx, dy }) => {
                    assert_eq!((x, y, dx), (50.0, 400.0, 0.0));
                    total += dy;
                }
                other => assert_eq!(other, None),
            }
        }
        assert_eq!(total, -200.0);
        assert_eq!(g.tick(touch::LONG_PRESS_MS + 100), None);
        assert_eq!(g.feed(end(1, 50.0, 200.0, 700)), None);
    }

    #[test]
    fn a_long_press_then_move_drags_from_the_press_and_always_ends() {
        fn hold_and_drag(g: &mut TouchRecognizer) {
            g.feed(start(1, 10.0, 10.0, 0));
            assert!(g.tick(touch::LONG_PRESS_MS).is_some());
            assert_eq!(g.feed(moved(1, 15.0, 10.0, 510)), None, "within the slop");
            assert_eq!(
                g.feed(moved(1, 60.0, 10.0, 520)),
                Some(Gesture::DragStart {
                    from: (10.0, 10.0),
                    x: 60.0,
                    y: 10.0
                })
            );
            assert_eq!(
                g.feed(moved(1, 61.0, 10.0, 530)),
                Some(Gesture::DragMove { x: 61.0, y: 10.0 })
            );
        }
        let ended = Some(Gesture::DragEnd { x: 61.0, y: 10.0 });

        let mut g = TouchRecognizer::default();
        hold_and_drag(&mut g);
        assert_eq!(g.feed(end(1, 61.0, 10.0, 540)), ended);

        hold_and_drag(&mut g);
        assert_eq!(g.feed(TouchEvent::Cancel { id: 1 }), ended);

        hold_and_drag(&mut g);
        assert_eq!(g.reset(), ended);
        assert_eq!(g.reset(), None);

        hold_and_drag(&mut g);
        assert_eq!(g.feed(start(2, 90.0, 10.0, 540)), ended);
        assert_eq!(g.feed(end(2, 90.0, 10.0, 550)), None);
        assert_eq!(g.feed(end(1, 61.0, 10.0, 560)), None);
    }

    #[test]
    fn a_finger_left_over_from_a_pair_neither_scrolls_nor_drags() {
        let mut g = TouchRecognizer::default();
        g.feed(start(1, 0.0, 0.0, 0));
        g.feed(start(2, 20.0, 0.0, 0));
        g.feed(end(2, 20.0, 0.0, 10));
        assert_eq!(g.feed(moved(1, 0.0, 100.0, 20)), None);
        assert_eq!(g.feed(end(1, 0.0, 100.0, 30)), None);
    }

    #[test]
    fn an_invalid_scale_factor_keeps_the_last_valid_one() {
        let mut g = TouchRecognizer::new(3.0);
        for bad in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            g.set_scale(bad);
        }
        g.feed(start(1, 0.0, 0.0, 0));
        assert!(matches!(
            g.feed(end(1, 20.0, 0.0, 10)),
            Some(Gesture::Tap { .. })
        ));
    }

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
        assert_eq!(
            g.feed(TouchEvent::Move {
                id: 2,
                x: 30.0,
                y: -6.0,
                at_ms: 2
            }),
            None
        );
        assert!(matches!(
            g.feed(TouchEvent::Move { id: 1, x: -10.0, y: 18.0, at_ms: 3 }),
            Some(Gesture::Pinch { delta }) if delta > 0.0
        ));
    }

    #[test]
    fn sequential_parallel_pan_accumulates_without_spurious_pinches() {
        let mut recognizer = TouchRecognizer::default();
        recognizer.feed(TouchEvent::Start {
            id: 1,
            x: 0.0,
            y: 0.0,
            at_ms: 0,
        });
        recognizer.feed(TouchEvent::Start {
            id: 2,
            x: 0.0,
            y: 20.0,
            at_ms: 0,
        });

        assert_eq!(
            recognizer.feed(TouchEvent::Move {
                id: 1,
                x: 0.0,
                y: 10.0,
                at_ms: 1
            }),
            None
        );
        assert_eq!(
            recognizer.feed(TouchEvent::Move {
                id: 2,
                x: 0.0,
                y: 30.0,
                at_ms: 2
            }),
            Some(Gesture::Scroll {
                x: 0.0,
                y: 20.0,
                dx: 0.0,
                dy: 10.0
            })
        );
    }

    #[test]
    fn subthreshold_parallel_motion_is_preserved_until_scroll_threshold() {
        let mut recognizer = TouchRecognizer::default();
        recognizer.feed(TouchEvent::Start {
            id: 1,
            x: 0.0,
            y: 0.0,
            at_ms: 0,
        });
        recognizer.feed(TouchEvent::Start {
            id: 2,
            x: 20.0,
            y: 0.0,
            at_ms: 0,
        });
        for step in 1..=3 {
            let delta = step as f32 * 2.0;
            assert_eq!(
                recognizer.feed(TouchEvent::Move {
                    id: 1,
                    x: delta,
                    y: 0.0,
                    at_ms: step
                }),
                None
            );
            let gesture = recognizer.feed(TouchEvent::Move {
                id: 2,
                x: 20.0 + delta,
                y: 0.0,
                at_ms: step,
            });
            if step == 2 {
                assert!(matches!(gesture, Some(Gesture::Scroll { dx, dy: 0.0, .. }) if dx >= 4.0));
            } else {
                assert_eq!(gesture, None);
            }
        }
    }

    #[test]
    fn inward_and_outward_pinches_accumulate_distance_without_scroll() {
        for (second_x, expected_sign) in [(15.0, -1.0), (25.0, 1.0)] {
            let mut recognizer = TouchRecognizer::default();
            recognizer.feed(TouchEvent::Start {
                id: 1,
                x: 0.0,
                y: 0.0,
                at_ms: 0,
            });
            recognizer.feed(TouchEvent::Start {
                id: 2,
                x: 20.0,
                y: 0.0,
                at_ms: 0,
            });
            let first_x = if expected_sign < 0.0 { 5.0 } else { -5.0 };
            assert_eq!(
                recognizer.feed(TouchEvent::Move {
                    id: 1,
                    x: first_x,
                    y: 0.0,
                    at_ms: 1
                }),
                None
            );
            assert!(
                matches!(recognizer.feed(TouchEvent::Move { id: 2, x: second_x, y: 0.0, at_ms: 2 }),
                Some(Gesture::Pinch { delta }) if delta.signum() == expected_sign)
            );
        }
    }

    #[test]
    fn slow_pinch_keeps_subthreshold_distance_changes() {
        let mut recognizer = TouchRecognizer::default();
        recognizer.feed(TouchEvent::Start {
            id: 1,
            x: 0.0,
            y: 0.0,
            at_ms: 0,
        });
        recognizer.feed(TouchEvent::Start {
            id: 2,
            x: 20.0,
            y: 0.0,
            at_ms: 0,
        });
        assert_eq!(
            recognizer.feed(TouchEvent::Move {
                id: 1,
                x: 2.0,
                y: 0.0,
                at_ms: 1
            }),
            None
        );
        assert!(matches!(
            recognizer.feed(TouchEvent::Move { id: 2, x: 18.0, y: 0.0, at_ms: 2 }),
            Some(Gesture::Pinch { delta }) if delta == -4.0
        ));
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
