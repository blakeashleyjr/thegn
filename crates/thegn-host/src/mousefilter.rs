//! Mouse-residue filter: when an SGR mouse report (`ESC [ < b;x;y M`) is split
//! across terminal reads, termwiz fails to reassemble it and instead emits the
//! fragment as plain key events (`Alt+[`, `<`, `3`, `2`, `;`, … `M`). Forwarded
//! to a pane those spray `[<32;56;15M` into the shell — exactly what a drag
//! flood produces. This filter watches the key stream and swallows such
//! fragments.
//!
//! The same `Alt+[` residue can introduce a split xterm `CSI n[;m]~` key.
//! Those bodies are buffered only up to a fixed bound, then decoded or replayed
//! as ordinary keys when malformed or unknown.

use std::collections::VecDeque;

use termwiz::input::{InputEvent, KeyCode, KeyEvent, Modifiers};

const CSI_KEY_BUFFER_LIMIT: usize = 8;
const INTRODUCER_DEADLINE: std::time::Duration = std::time::Duration::from_millis(40);
const MOUSE_SAFETY_CAP: std::time::Duration = std::time::Duration::from_secs(5);
/// An SGR mouse body is `b;x;y`, with two field separators.
const SGR_MAX_SEPARATORS: u8 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
enum State {
    /// Passing keys through.
    #[default]
    Idle,
    /// Saw `Alt+[` (or `ESC` then `[`): the CSI introducer of a fragment.
    SawCsi,
    /// Inside `< digits ; digits ; digits` — swallowing until `M`/`m`, a
    /// disallowed byte, or the long safety cap.
    InMouse {
        separators: u8,
        field_has_digit: bool,
    },
    /// Buffering the body of a possible xterm `CSI n[;m]~` key.
    InKeyCsi(Vec<KeyEvent>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Swallow,
    Emit(KeyEvent),
    Replay(Vec<KeyEvent>),
}

/// Stateful filter; feed every key event destined for dispatch and handle the
/// resulting [`Verdict`] by passing, swallowing, emitting, or replaying keys.
#[derive(Debug, Default)]
pub struct MouseResidueFilter {
    state: State,
    /// Replayed input must bypass the parser once; otherwise replaying the
    /// ambiguous Alt+[ prefix would start the same CSI probe again.
    replay_count: usize,
}

impl MouseResidueFilter {
    /// Reassemble xterm modified tilde keys and discard split SGR mouse
    /// reports while preserving standalone or malformed Alt+[ input.
    pub fn feed(&mut self, key: &KeyCode, mods: Modifiers) -> Verdict {
        if self.replay_count > 0 {
            self.replay_count -= 1;
            return Verdict::Pass;
        }
        let state = std::mem::replace(&mut self.state, State::Idle);
        match state {
            State::Idle => {
                if *key == KeyCode::Char('[') && mods == Modifiers::ALT {
                    self.state = State::SawCsi;
                    Verdict::Swallow
                } else {
                    Verdict::Pass
                }
            }
            State::SawCsi => match key {
                KeyCode::Char('<') if mods.is_empty() => {
                    self.state = State::InMouse {
                        separators: 0,
                        field_has_digit: false,
                    };
                    Verdict::Swallow
                }
                KeyCode::Char(c) if mods.is_empty() && c.is_ascii_digit() => {
                    self.state = State::InKeyCsi(vec![key_event(key, mods)]);
                    Verdict::Swallow
                }
                _ => self.replay(vec![
                    key_event(&KeyCode::Char('['), Modifiers::ALT),
                    key_event(key, mods),
                ]),
            },
            State::InMouse {
                separators,
                field_has_digit,
            } => match key {
                KeyCode::Char(c) if mods.is_empty() && c.is_ascii_digit() => {
                    self.state = State::InMouse {
                        separators,
                        field_has_digit: true,
                    };
                    Verdict::Swallow
                }
                KeyCode::Char(';')
                    if mods.is_empty() && separators < SGR_MAX_SEPARATORS && field_has_digit =>
                {
                    self.state = State::InMouse {
                        separators: separators + 1,
                        field_has_digit: false,
                    };
                    Verdict::Swallow
                }
                KeyCode::Char('M' | 'm')
                    if mods.is_empty() && separators == 2 && field_has_digit =>
                {
                    self.state = State::Idle;
                    Verdict::Swallow
                }
                _ => {
                    self.state = State::Idle;
                    Verdict::Pass
                }
            },
            State::InKeyCsi(buffer) => self.feed_key_csi(buffer, key, mods),
        }
    }

    /// Whether the filter is waiting to distinguish a standalone introducer
    /// from the start of a split sequence.
    #[cfg(test)]
    pub fn has_pending_introducer(&self) -> bool {
        matches!(&self.state, State::SawCsi)
    }

    /// The deadline duration for the current ambiguous or recognized prefix.
    pub fn pending_deadline_duration(&self) -> Option<std::time::Duration> {
        match &self.state {
            State::SawCsi => Some(INTRODUCER_DEADLINE),
            State::InMouse { .. } => Some(MOUSE_SAFETY_CAP),
            State::Idle | State::InKeyCsi(_) => None,
        }
    }

    /// Whether the event loop should keep a residue deadline armed.
    pub fn has_pending_deadline(&self) -> bool {
        self.pending_deadline_duration().is_some()
    }

    /// Flush a standalone Alt+[ after the event loop's bounded wait expires.
    /// The replay bypasses this filter exactly once before normal dispatch.
    #[cfg(test)]
    pub fn flush_pending_introducer(&mut self) -> Option<Verdict> {
        if !self.has_pending_introducer() {
            return None;
        }
        self.state = State::Idle;
        Some(self.replay(vec![key_event(&KeyCode::Char('['), Modifiers::ALT)]))
    }

    /// Expire an incomplete residue before a ready event is dispatched.
    /// An introducer is replayed; an incomplete mouse body is discarded.
    /// The ready event is queued after any replay, preserving input order.
    pub fn flush_before_ready_event(
        &mut self,
        ready: Option<InputEvent>,
        pending: &mut VecDeque<InputEvent>,
    ) -> bool {
        match std::mem::replace(&mut self.state, State::Idle) {
            State::SawCsi => {
                if matches!(ready.as_ref(), Some(InputEvent::Key(KeyEvent {
                    key: KeyCode::Char('<'),
                    modifiers,
                })) if modifiers.is_empty())
                {
                    self.state = State::InMouse {
                        separators: 0,
                        field_has_digit: false,
                    };
                    return true;
                }
                let replay = self.replay(vec![key_event(&KeyCode::Char('['), Modifiers::ALT)]);
                if let Some(event) = ready {
                    pending.push_front(event);
                }
                if let Verdict::Replay(keys) = replay {
                    for key in keys.into_iter().rev() {
                        pending.push_front(InputEvent::Key(key));
                    }
                }
                true
            }
            State::InMouse { .. } => {
                if let Some(event) = ready {
                    pending.push_front(event);
                }
                true
            }
            state => {
                self.state = state;
                false
            }
        }
    }

    /// Clear incomplete raw residue when an already-decoded event proves the
    /// byte stream moved on to another terminal event.
    pub fn break_on_non_key_event(&mut self) {
        if matches!(&self.state, State::SawCsi | State::InMouse { .. }) {
            self.state = State::Idle;
        }
    }

    fn replay(&mut self, keys: Vec<KeyEvent>) -> Verdict {
        self.replay_count = keys.len();
        Verdict::Replay(keys)
    }

    fn feed_key_csi(
        &mut self,
        mut buffer: Vec<KeyEvent>,
        key: &KeyCode,
        mods: Modifiers,
    ) -> Verdict {
        if mods.is_empty() && matches!(key, KeyCode::Char(c) if c.is_ascii_digit() || *c == ';') {
            if buffer.len() < CSI_KEY_BUFFER_LIMIT {
                buffer.push(key_event(key, mods));
                self.state = State::InKeyCsi(buffer);
                return Verdict::Swallow;
            }
            let mut replay = buffer;
            replay.push(key_event(key, mods));
            return self.replay(replay);
        }
        if mods.is_empty() && *key == KeyCode::Char('~') {
            let event = parse_tilde_key(&buffer);
            if let Some(event) = event {
                return Verdict::Emit(event);
            }
        }
        let mut replay = buffer;
        replay.push(key_event(key, mods));
        self.replay(replay)
    }

    /// Compatibility wrapper for the existing mouse-filter call sites/tests.
    #[cfg(test)]
    pub fn swallow(&mut self, key: &KeyCode, mods: Modifiers) -> bool {
        matches!(self.feed(key, mods), Verdict::Swallow | Verdict::Emit(_))
    }
}

/// Keep the current absolute deadline when the state is unchanged; arm a new
/// one when a prefix changes phase (40 ms introducer to five-second body).
pub(crate) fn reschedule_deadline(
    filter: &MouseResidueFilter,
    previous_duration: Option<std::time::Duration>,
    previous_deadline: Option<std::time::Instant>,
    now: std::time::Instant,
) -> (Option<std::time::Duration>, Option<std::time::Instant>) {
    let duration = filter.pending_deadline_duration();
    let deadline = if duration == previous_duration {
        previous_deadline
    } else {
        duration.map(|duration| now + duration)
    };
    (duration, deadline)
}

/// Apply an expired host deadline before dispatching its ready event.
pub(crate) fn expire_before_ready_event(
    filter: &mut MouseResidueFilter,
    deadline: Option<std::time::Instant>,
    now: std::time::Instant,
    ready: Option<InputEvent>,
    pending: &mut VecDeque<InputEvent>,
) -> bool {
    if deadline.is_none_or(|deadline| now < deadline) {
        return false;
    }
    filter.flush_before_ready_event(ready, pending)
}

fn key_event(key: &KeyCode, modifiers: Modifiers) -> KeyEvent {
    KeyEvent {
        key: *key,
        modifiers,
    }
}

fn parse_tilde_key(buffer: &[KeyEvent]) -> Option<KeyEvent> {
    let text: String = buffer
        .iter()
        .map(|event| match event.key {
            KeyCode::Char(c) if event.modifiers.is_empty() => Some(c),
            _ => None,
        })
        .collect::<Option<String>>()?;
    let mut parts = text.split(';');
    let number = parts.next()?.parse::<u8>().ok()?;
    let modifier_param = parts.next().map(str::parse::<u8>).transpose().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let code = match number {
        1 | 7 => KeyCode::Home,
        2 => KeyCode::Insert,
        3 => KeyCode::Delete,
        4 | 8 => KeyCode::End,
        5 => KeyCode::PageUp,
        6 => KeyCode::PageDown,
        _ => return None,
    };
    let modifier = modifier_param.unwrap_or(1);
    if !(1..=16).contains(&modifier) {
        return None;
    }
    let bits = modifier - 1;
    let mut modifiers = Modifiers::NONE;
    if bits & 1 != 0 {
        modifiers |= Modifiers::SHIFT;
    }
    if bits & 2 != 0 {
        modifiers |= Modifiers::ALT;
    }
    if bits & 4 != 0 {
        modifiers |= Modifiers::CTRL;
    }
    if bits & 8 != 0 {
        modifiers |= Modifiers::SUPER;
    }
    Some(KeyEvent {
        key: code,
        modifiers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_sequence(body: &str) -> Verdict {
        let mut filter = MouseResidueFilter::default();
        assert_eq!(
            filter.feed(&KeyCode::Char('['), Modifiers::ALT),
            Verdict::Swallow
        );
        let mut verdict = Verdict::Pass;
        for c in body.chars() {
            verdict = filter.feed(&KeyCode::Char(c), Modifiers::NONE);
        }
        verdict
    }

    fn feed(f: &mut MouseResidueFilter, s: &str, alt_first: bool) -> Vec<bool> {
        s.chars()
            .enumerate()
            .map(|(i, c)| {
                let mods = if i == 0 && alt_first {
                    Modifiers::ALT
                } else {
                    Modifiers::NONE
                };
                f.swallow(&KeyCode::Char(c), mods)
            })
            .collect()
    }

    #[test]
    fn swallows_a_split_drag_fragment() {
        let mut f = MouseResidueFilter::default();
        // termwiz delivers: Alt+[ then `<32;56;15M` as plain chars.
        let out = feed(&mut f, "[<32;56;15M", true);
        assert!(
            out.iter().all(|&s| s),
            "every fragment key swallowed: {out:?}"
        );
        // Back to passing afterwards.
        assert!(!f.swallow(&KeyCode::Char('x'), Modifiers::NONE));
    }

    #[test]
    fn ordinary_typing_passes_through() {
        let mut f = MouseResidueFilter::default();
        for c in "ls -la <<< done;Mm".chars() {
            assert!(!f.swallow(&KeyCode::Char(c), Modifiers::NONE), "{c}");
        }
        assert!(!f.swallow(&KeyCode::Enter, Modifiers::NONE));
    }

    #[test]
    fn introducer_without_mouse_body_resumes() {
        let mut f = MouseResidueFilter::default();
        assert!(f.swallow(&KeyCode::Char('['), Modifiers::ALT));
        // Next key isn't '<': not a mouse report; it passes.
        assert!(!f.swallow(&KeyCode::Char('a'), Modifiers::NONE));
        assert!(!f.swallow(&KeyCode::Char('b'), Modifiers::NONE));
    }

    #[test]
    fn standalone_alt_bracket_flushes_and_replay_bypasses_filter() {
        let mut f = MouseResidueFilter::default();
        assert_eq!(
            f.feed(&KeyCode::Char('['), Modifiers::ALT),
            Verdict::Swallow
        );
        assert!(f.has_pending_introducer());
        let replay = f.flush_pending_introducer();
        assert_eq!(
            replay,
            Some(Verdict::Replay(vec![key_event(
                &KeyCode::Char('['),
                Modifiers::ALT
            )]))
        );
        // The event loop requeues this key. Its one-shot bypass lets it reach
        // app-tab dispatch without opening another CSI probe.
        assert_eq!(f.feed(&KeyCode::Char('['), Modifiers::ALT), Verdict::Pass);
        assert!(!f.has_pending_introducer());
    }

    #[test]
    fn expired_introducer_precedes_ready_event_and_replay_does_not_loop() {
        let mut filter = MouseResidueFilter::default();
        let mut pending = VecDeque::new();
        assert_eq!(
            filter.feed(&KeyCode::Char('['), Modifiers::ALT),
            Verdict::Swallow
        );
        assert!(filter.flush_before_ready_event(Some(InputEvent::Wake), &mut pending));
        assert_eq!(
            pending.pop_front(),
            Some(InputEvent::Key(key_event(
                &KeyCode::Char('['),
                Modifiers::ALT,
            )))
        );
        assert_eq!(pending.pop_front(), Some(InputEvent::Wake));
        assert_eq!(
            filter.feed(&KeyCode::Char('['), Modifiers::ALT),
            Verdict::Pass
        );
        assert!(!filter.has_pending_introducer());
        assert!(!filter.flush_before_ready_event(None, &mut pending));
    }

    #[test]
    fn mouse_swallow_stops_at_the_sgr_separator_limit() {
        // A truncated fragment must not eat later typed digits forever.
        let mut f = MouseResidueFilter::default();
        assert!(feed(&mut f, "[<32;5", true).iter().all(|&s| s));
        assert!(feed(&mut f, "6;15", false).iter().all(|&s| s));
        // A third separator cannot belong to `b;x;y`: it passes, and so does
        // everything typed after it.
        assert!(!f.swallow(&KeyCode::Char(';'), Modifiers::NONE));
        for c in "4242M".chars() {
            assert!(!f.swallow(&KeyCode::Char(c), Modifiers::NONE), "{c}");
        }

        // Long zero-padded fields remain valid split reports.
        let mut f = MouseResidueFilter::default();
        assert!(feed(&mut f, "[<0;000001;2M", true).iter().all(|&s| s));
    }

    #[test]
    fn expired_mouse_body_does_not_swallow_a_ready_key() {
        let mut filter = MouseResidueFilter::default();
        let mut pending = VecDeque::new();
        assert_eq!(
            filter.feed(&KeyCode::Char('['), Modifiers::ALT),
            Verdict::Swallow
        );
        assert_eq!(
            filter.feed(&KeyCode::Char('<'), Modifiers::NONE),
            Verdict::Swallow
        );
        assert_eq!(
            filter.feed(&KeyCode::Char('3'), Modifiers::NONE),
            Verdict::Swallow
        );
        assert!(filter.has_pending_deadline());
        assert!(filter.flush_before_ready_event(
            Some(InputEvent::Key(key_event(
                &KeyCode::Char('x'),
                Modifiers::NONE
            ))),
            &mut pending,
        ));
        assert_eq!(
            pending.pop_front(),
            Some(InputEvent::Key(key_event(
                &KeyCode::Char('x'),
                Modifiers::NONE
            )))
        );
        assert_eq!(
            filter.feed(&KeyCode::Char('x'), Modifiers::NONE),
            Verdict::Pass
        );
        assert!(!filter.has_pending_deadline());
    }

    #[test]
    fn partial_sgr_mouse_report_survives_a_100ms_gap() {
        let mut filter = MouseResidueFilter::default();
        for (key, modifiers) in [
            (KeyCode::Char('['), Modifiers::ALT),
            (KeyCode::Char('<'), Modifiers::NONE),
            (KeyCode::Char('6'), Modifiers::NONE),
            (KeyCode::Char('5'), Modifiers::NONE),
            (KeyCode::Char(';'), Modifiers::NONE),
            (KeyCode::Char('4'), Modifiers::NONE),
            (KeyCode::Char('0'), Modifiers::NONE),
            (KeyCode::Char(';'), Modifiers::NONE),
        ] {
            assert_eq!(filter.feed(&key, modifiers), Verdict::Swallow);
        }
        assert_eq!(filter.pending_deadline_duration(), Some(MOUSE_SAFETY_CAP));

        std::thread::sleep(std::time::Duration::from_millis(100));

        for c in "12M".chars() {
            assert_eq!(
                filter.feed(&KeyCode::Char(c), Modifiers::NONE),
                Verdict::Swallow
            );
        }
        assert_eq!(filter.pending_deadline_duration(), None);
        assert_eq!(
            filter.feed(&KeyCode::Char('x'), Modifiers::NONE),
            Verdict::Pass
        );
    }

    #[test]
    fn host_deadline_transitions_to_mouse_cap_and_keeps_queued_marker() {
        let start = std::time::Instant::now();
        let mut filter = MouseResidueFilter::default();
        let mut pending = VecDeque::new();
        assert_eq!(
            filter.feed(&KeyCode::Char('['), Modifiers::ALT),
            Verdict::Swallow
        );
        let (mut duration, mut deadline) = reschedule_deadline(&filter, None, None, start);
        assert_eq!(duration, Some(INTRODUCER_DEADLINE));
        assert_eq!(deadline, Some(start + INTRODUCER_DEADLINE));

        // The marker was ready before 40 ms, but event-loop work delayed its
        // dispatch until after the introducer deadline.
        let delayed = start + INTRODUCER_DEADLINE + std::time::Duration::from_millis(1);
        assert!(expire_before_ready_event(
            &mut filter,
            deadline,
            delayed,
            Some(InputEvent::Key(key_event(
                &KeyCode::Char('<'),
                Modifiers::NONE
            ))),
            &mut pending,
        ));
        assert!(pending.is_empty());
        let next_deadline = reschedule_deadline(&filter, duration, deadline, delayed);
        duration = next_deadline.0;
        deadline = next_deadline.1;
        assert_eq!(duration, Some(MOUSE_SAFETY_CAP));
        assert_eq!(deadline, Some(delayed + MOUSE_SAFETY_CAP));

        for c in "65;40;".chars() {
            assert_eq!(
                filter.feed(&KeyCode::Char(c), Modifiers::NONE),
                Verdict::Swallow
            );
        }
        let at_100ms = start + std::time::Duration::from_millis(100);
        assert!(!expire_before_ready_event(
            &mut filter,
            deadline,
            at_100ms,
            None,
            &mut pending
        ));
        for c in "12M".chars() {
            assert_eq!(
                filter.feed(&KeyCode::Char(c), Modifiers::NONE),
                Verdict::Swallow
            );
        }
        assert_eq!(filter.pending_deadline_duration(), None);
    }

    #[test]
    fn host_safety_cap_discards_body_then_allows_ordinary_input() {
        let start = std::time::Instant::now();
        let mut filter = MouseResidueFilter::default();
        let mut pending = VecDeque::new();
        for (key, modifiers) in [
            (KeyCode::Char('['), Modifiers::ALT),
            (KeyCode::Char('<'), Modifiers::NONE),
            (KeyCode::Char('6'), Modifiers::NONE),
        ] {
            assert_eq!(filter.feed(&key, modifiers), Verdict::Swallow);
        }
        let (duration, deadline) = reschedule_deadline(&filter, None, None, start);
        assert_eq!(duration, Some(MOUSE_SAFETY_CAP));
        assert!(expire_before_ready_event(
            &mut filter,
            deadline,
            deadline.unwrap(),
            Some(InputEvent::Key(key_event(
                &KeyCode::Char('x'),
                Modifiers::NONE
            ))),
            &mut pending,
        ));
        assert_eq!(
            pending.pop_front(),
            Some(InputEvent::Key(key_event(
                &KeyCode::Char('x'),
                Modifiers::NONE
            )))
        );
        assert_eq!(
            filter.feed(&KeyCode::Char('x'), Modifiers::NONE),
            Verdict::Pass
        );
        assert_eq!(filter.pending_deadline_duration(), None);
    }

    #[test]
    fn malformed_mouse_fields_and_decoded_events_end_residue() {
        for malformed in ["[<;", "[<65;;"] {
            let mut filter = MouseResidueFilter::default();
            for c in malformed.chars() {
                let mods = if c == '[' {
                    Modifiers::ALT
                } else {
                    Modifiers::NONE
                };
                filter.feed(&KeyCode::Char(c), mods);
            }
            assert_eq!(
                filter.feed(&KeyCode::Char('7'), Modifiers::NONE),
                Verdict::Pass
            );
            assert_eq!(
                filter.feed(&KeyCode::Char('M'), Modifiers::NONE),
                Verdict::Pass
            );
        }

        let mut filter = MouseResidueFilter::default();
        for c in "[<65;40;".chars() {
            let mods = if c == '[' {
                Modifiers::ALT
            } else {
                Modifiers::NONE
            };
            filter.feed(&KeyCode::Char(c), mods);
        }
        filter.break_on_non_key_event();
        assert_eq!(
            filter.feed(&KeyCode::Char('1'), Modifiers::NONE),
            Verdict::Pass
        );
        assert_eq!(
            filter.feed(&KeyCode::Char('M'), Modifiers::NONE),
            Verdict::Pass
        );
    }

    #[test]
    fn release_fragment_lowercase_m_terminates() {
        let mut f = MouseResidueFilter::default();
        let out = feed(&mut f, "[<0;12;5m", true);
        assert!(out.iter().all(|&s| s), "{out:?}");
    }

    #[test]
    fn xterm_modified_tilde_keys_are_reassembled() {
        for (sequence, key, modifiers) in [
            ("5;5~", KeyCode::PageUp, Modifiers::CTRL),
            ("3;2~", KeyCode::Delete, Modifiers::SHIFT),
            ("6;3~", KeyCode::PageDown, Modifiers::ALT),
            ("2;6~", KeyCode::Insert, Modifiers::CTRL | Modifiers::SHIFT),
            ("5~", KeyCode::PageUp, Modifiers::NONE),
        ] {
            assert_eq!(
                key_sequence(sequence),
                Verdict::Emit(KeyEvent { key, modifiers }),
                "CSI {sequence}"
            );
        }
    }

    #[test]
    fn malformed_and_unknown_tilde_keys_replay_buffered_text() {
        assert_eq!(
            key_sequence("5;x"),
            Verdict::Replay(vec![
                key_event(&KeyCode::Char('5'), Modifiers::NONE),
                key_event(&KeyCode::Char(';'), Modifiers::NONE),
                key_event(&KeyCode::Char('x'), Modifiers::NONE),
            ])
        );
        assert_eq!(
            key_sequence("9;5~"),
            Verdict::Replay(
                "9;5~"
                    .chars()
                    .map(|c| key_event(&KeyCode::Char(c), Modifiers::NONE))
                    .collect()
            )
        );
    }

    #[test]
    fn replayed_keys_pass_through_without_reentering_csi_state() {
        let mut filter = MouseResidueFilter::default();
        assert_eq!(
            filter.feed(&KeyCode::Char('['), Modifiers::ALT),
            Verdict::Swallow
        );
        assert_eq!(
            filter.feed(&KeyCode::Char('5'), Modifiers::NONE),
            Verdict::Swallow
        );
        assert_eq!(
            filter.feed(&KeyCode::Char(';'), Modifiers::NONE),
            Verdict::Swallow
        );
        let replay = match filter.feed(&KeyCode::Char('x'), Modifiers::NONE) {
            Verdict::Replay(keys) => keys,
            verdict => panic!("expected replay, got {verdict:?}"),
        };

        for key in replay {
            assert_eq!(filter.feed(&key.key, key.modifiers), Verdict::Pass);
        }
    }

    #[test]
    fn overlong_key_sequence_replays_at_the_fixed_buffer_bound() {
        let mut filter = MouseResidueFilter::default();
        assert_eq!(
            filter.feed(&KeyCode::Char('['), Modifiers::ALT),
            Verdict::Swallow
        );
        for c in "12345678".chars() {
            assert_eq!(
                filter.feed(&KeyCode::Char(c), Modifiers::NONE),
                Verdict::Swallow
            );
        }
        assert_eq!(
            filter.feed(&KeyCode::Char('9'), Modifiers::NONE),
            Verdict::Replay(
                "123456789"
                    .chars()
                    .map(|c| key_event(&KeyCode::Char(c), Modifiers::NONE))
                    .collect()
            )
        );
        assert_eq!(
            filter.feed(&KeyCode::Char('x'), Modifiers::NONE),
            Verdict::Pass
        );
    }
}
