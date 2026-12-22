//! The calendar overlay's keys, month subscription and redraw deadline.
//!
//! The overlay holds a subscription to one `calendar:<yyyy-mm>` topic while it
//! is open and moves it when the cursor crosses into another month. The only
//! timer is `calendar_due`, set while the overlay is open and available: the
//! next minute change of a clock, or sooner a zone's offset change (see
//! [`crate::surfaces::calendar::wait_ms`]). Closed, there is no deadline.

use std::time::Duration;

use thegn_term::input::Key;

use super::{App, Effect, NetCmd};
use crate::net::Topic;
use crate::surfaces::Overlay;
use crate::surfaces::calendar::{self, CalendarState, Zone};

impl App {
    fn calendar_topic(&self) -> Option<Topic> {
        match &self.surfaces.overlay {
            Some(Overlay::Calendar(s)) => Some(Topic::Calendar {
                year: s.year,
                month: s.month,
            }),
            _ => None,
        }
    }

    /// The display zone to use for "today": the shown month's body, else the
    /// last body of any month, else UTC.
    fn calendar_home(&self) -> Zone {
        let shown = match &self.surfaces.overlay {
            Some(Overlay::Calendar(s)) => self.store.calendar(s.year, s.month),
            _ => None,
        };
        shown
            .map(calendar::home_zone)
            .or(self.calendar_zone)
            .unwrap_or_default()
    }

    /// Today's date in the display zone.
    pub fn calendar_today(&self) -> (i32, u32, u32) {
        self.calendar_home().date_at(self.wall_now_ms() as i64)
    }

    /// How long until the calendar next needs a frame.
    pub(super) fn calendar_wait(&self) -> Duration {
        let view = match &self.surfaces.overlay {
            Some(Overlay::Calendar(s)) => self.store.calendar(s.year, s.month),
            _ => None,
        };
        Duration::from_millis(calendar::wait_ms(view, self.wall_now_ms()))
    }

    /// Arm the redraw deadline for an open, available calendar; clear it
    /// otherwise.
    pub(super) fn calendar_arm(&mut self) {
        let open = matches!(&self.surfaces.overlay, Some(Overlay::Calendar(s)) if s.available);
        self.calendar_due = open.then(|| self.now + self.calendar_wait());
    }

    /// Open the calendar on today in the last display zone seen.
    pub(super) fn calendar_open_state(&self) -> CalendarState {
        let zone = self.calendar_zone.unwrap_or_default();
        let now = self.wall_now_ms();
        CalendarState::open(
            now,
            zone.offset_at(now as i64),
            self.daemon_features.calendar_v1 && self.daemon_features.views_v1,
        )
    }

    /// The overlay moved from `old` to wherever its cursor is now: follow the
    /// subscription.
    pub(super) fn calendar_follow(&mut self, old: Topic, fx: &mut Vec<Effect>) {
        let Some(next) = self.calendar_topic() else {
            return;
        };
        if old == next {
            return;
        }
        if let Some(Overlay::Calendar(state)) = &mut self.surfaces.overlay {
            state.refusal = None;
            if state.available {
                fx.push(Effect::Net(NetCmd::Unsubscribe(old)));
                fx.push(Effect::Net(NetCmd::Subscribe(next)));
            }
        }
        self.calendar_arm();
    }

    /// Move the cursor with `go`, following the month it lands in.
    fn calendar_go(&mut self, go: impl FnOnce(&mut CalendarState), fx: &mut Vec<Effect>) {
        let Some(old) = self.calendar_topic() else {
            return;
        };
        if let Some(Overlay::Calendar(state)) = &mut self.surfaces.overlay {
            if !state.available {
                return;
            }
            go(state);
        }
        self.calendar_follow(old, fx);
        self.input_chrome();
    }

    /// A body of a calendar month arrived. Remember its display zone; and if the
    /// user has not moved yet, put the cursor on today in that zone (the client
    /// could only guess UTC when it opened).
    pub(super) fn calendar_body_arrived(&mut self, year: i32, month: u32, fx: &mut Vec<Effect>) {
        if let Some(view) = self.store.calendar(year, month) {
            self.calendar_zone = Some(calendar::home_zone(view));
        }
        let today = self.calendar_today();
        let Some(Overlay::Calendar(state)) = &self.surfaces.overlay else {
            return;
        };
        if state.navigated || (state.year, state.month) != (year, month) {
            return;
        }
        if (state.year, state.month, state.selected_day) != today {
            self.calendar_go(
                |state| {
                    state.select_date(today);
                    state.navigated = false;
                },
                fx,
            );
        }
    }

    /// A click on grid cell `slot`.
    pub(super) fn calendar_click(&mut self, slot: usize, fx: &mut Vec<Effect>) {
        let (year, month) = match &self.surfaces.overlay {
            Some(Overlay::Calendar(s)) => (s.year, s.month),
            _ => return,
        };
        let sunday = calendar::sunday_first(self.store.calendar(year, month));
        let date = calendar::slot_date(year, month, sunday, slot);
        self.calendar_go(|state| state.select_date(date), fx);
    }

    /// A key while the calendar is open. `true` when it was one.
    pub(super) fn calendar_key(&mut self, k: &super::KeyInput, fx: &mut Vec<Effect>) -> bool {
        if !matches!(self.surfaces.overlay, Some(Overlay::Calendar(_))) {
            return false;
        }
        use crate::surfaces::keys::OKey;
        let plain = k.mods == thegn_term::input::Mods::NONE;
        let text = k.text.as_deref().filter(|_| plain);
        let day = match k.key {
            Some(Key::Left) if plain => Some(-1),
            Some(Key::Right) if plain => Some(1),
            Some(Key::Up) if plain => Some(-7),
            Some(Key::Down) if plain => Some(7),
            _ => match text {
                Some("h") => Some(-1),
                Some("l") => Some(1),
                Some("k") => Some(-7),
                Some("j") => Some(7),
                _ => None,
            },
        };
        if let Some(delta) = day {
            self.calendar_go(|state| state.move_day(delta), fx);
        } else if (matches!(k.key, Some(Key::PageUp)) && plain) || text == Some("[") {
            self.calendar_go(|state| state.page_month(-1), fx);
        } else if (matches!(k.key, Some(Key::PageDown)) && plain) || text == Some("]") {
            self.calendar_go(|state| state.page_month(1), fx);
        } else if text == Some("t") {
            let today = self.calendar_today();
            self.calendar_go(|state| state.jump_today(today), fx);
        } else if matches!(crate::surfaces::keys::okey(k), Some(OKey::Close)) {
            self.close_overlay();
        }
        self.input_chrome();
        true
    }
}
