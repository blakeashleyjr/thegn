//! Pointer routing policy as pure functions: who gets a press, and what a
//! wheel notch means. `App` gathers the facts, these decide.

use thegn_term::input::{Key, Mods, TermModes, encode_key};

/// Facts about a press inside a pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PressCtx {
    /// The press moved keyboard focus to this pane (it was not already the
    /// focused pane, or focus was elsewhere).
    pub focus_click: bool,
    /// The pane is interactive (an observer never receives input).
    pub interactive: bool,
    /// The program asked for mouse reports (DECSET 9/1000/1002/1003).
    pub reporting: bool,
    /// Shift is held.
    pub shift: bool,
}

/// Where a pane press goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PressRoute {
    /// The click only focused the pane. The program never sees it, nor the
    /// drag and release that follow it.
    FocusOnly,
    /// Forward press, drag and release to the program as mouse reports.
    Report,
    /// Keep it local: the client's own selection owns this press, drag and
    /// release. Reached when the program is not reporting (or the pane is an
    /// observer), and — the terminal convention — when Shift is held, which
    /// bypasses reporting so text stays selectable under a mouse-aware program.
    LocalSelect,
}

/// Decide a press's route.
///
/// The click that focuses a pane is the program's too, unless the program
/// would have been sent it: when nothing is reporting the mouse the press is
/// the client's selection from the first click, so click-and-drag selects
/// without a separate click to focus first.
pub fn press_route(c: PressCtx) -> PressRoute {
    if c.focus_click && c.interactive && c.reporting && !c.shift {
        PressRoute::FocusOnly
    } else if c.interactive && c.reporting && !c.shift {
        PressRoute::Report
    } else {
        PressRoute::LocalSelect
    }
}

/// Facts about a wheel notch over a pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WheelCtx {
    /// The pane is interactive.
    pub interactive: bool,
    /// The program asked for mouse reports.
    pub reporting: bool,
    /// Shift is held.
    pub shift: bool,
    /// The alternate screen is showing (no scrollback of its own).
    pub alt_screen: bool,
    /// DECSET 1007 (xterm's alternate scroll; on by default).
    pub alternate_scroll: bool,
}

/// What a wheel notch does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WheelRoute {
    /// Report wheel buttons to the program.
    Report,
    /// Send arrow keys (alternate-scroll): the program is on the alternate
    /// screen, did not ask for the mouse, and wants the wheel as Up/Down.
    ArrowKeys,
    /// Scroll the local history.
    Scrollback,
}

/// Decide a wheel notch's route. Shift always scrolls locally, as in every
/// terminal; an observer never receives anything.
pub fn wheel_route(c: WheelCtx) -> WheelRoute {
    if !c.interactive || c.shift {
        WheelRoute::Scrollback
    } else if c.reporting {
        WheelRoute::Report
    } else if c.alt_screen && c.alternate_scroll {
        WheelRoute::ArrowKeys
    } else {
        WheelRoute::Scrollback
    }
}

/// The most arrow keys (or wheel reports) one event may send.
pub const MAX_WHEEL_STEPS: usize = 10;

/// `lines` of wheel as arrow keys: positive (wheel up) is Up.
pub fn wheel_arrows(lines: i32, modes: &TermModes) -> Vec<u8> {
    let key = if lines > 0 { Key::Up } else { Key::Down };
    let one = encode_key(key, Mods::NONE, modes).unwrap_or_default();
    one.repeat((lines.unsigned_abs() as usize).min(MAX_WHEEL_STEPS))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(focus_click: bool, interactive: bool, reporting: bool, shift: bool) -> PressRoute {
        press_route(PressCtx {
            focus_click,
            interactive,
            reporting,
            shift,
        })
    }

    #[test]
    fn the_click_that_focuses_never_reaches_the_program() {
        for interactive in [false, true] {
            for reporting in [false, true] {
                for shift in [false, true] {
                    assert_ne!(
                        press(true, interactive, reporting, shift),
                        PressRoute::Report
                    );
                }
            }
        }
        assert_eq!(press(true, true, true, false), PressRoute::FocusOnly);
    }

    #[test]
    fn the_click_that_focuses_selects_when_no_program_is_listening() {
        assert_eq!(press(true, true, false, false), PressRoute::LocalSelect);
        assert_eq!(press(true, false, false, false), PressRoute::LocalSelect);
        assert_eq!(
            press(true, true, true, true),
            PressRoute::LocalSelect,
            "Shift bypasses reporting"
        );
    }

    #[test]
    fn a_reporting_program_gets_presses_unless_shift_bypasses() {
        assert_eq!(press(false, true, true, false), PressRoute::Report);
        assert_eq!(
            press(false, true, true, true),
            PressRoute::LocalSelect,
            "Shift+click/drag selects locally"
        );
    }

    #[test]
    fn no_reporting_or_no_input_means_local_selection() {
        assert_eq!(press(false, true, false, false), PressRoute::LocalSelect);
        assert_eq!(
            press(false, false, true, false),
            PressRoute::LocalSelect,
            "an observer never gets reports"
        );
        assert_eq!(press(false, false, false, false), PressRoute::LocalSelect);
    }

    fn wheel(
        interactive: bool,
        reporting: bool,
        shift: bool,
        alt_screen: bool,
        alternate_scroll: bool,
    ) -> WheelRoute {
        wheel_route(WheelCtx {
            interactive,
            reporting,
            shift,
            alt_screen,
            alternate_scroll,
        })
    }

    #[test]
    fn wheel_policy() {
        // Mouse reporting wins.
        assert_eq!(wheel(true, true, false, true, true), WheelRoute::Report);
        assert_eq!(wheel(true, true, false, false, true), WheelRoute::Report);
        // Alternate scroll: alt screen, no mouse mode, mode on.
        assert_eq!(wheel(true, false, false, true, true), WheelRoute::ArrowKeys);
        // ... but not on the primary screen, nor when the program turned it off.
        assert_eq!(
            wheel(true, false, false, false, true),
            WheelRoute::Scrollback
        );
        assert_eq!(
            wheel(true, false, false, true, false),
            WheelRoute::Scrollback
        );
        // Shift bypasses everything; observers only ever scroll locally.
        assert_eq!(wheel(true, true, true, true, true), WheelRoute::Scrollback);
        assert_eq!(wheel(true, false, true, true, true), WheelRoute::Scrollback);
        assert_eq!(
            wheel(false, true, false, true, true),
            WheelRoute::Scrollback
        );
    }

    #[test]
    fn wheel_arrows_follow_application_cursor_mode_and_are_capped() {
        let normal = TermModes::default();
        let app = TermModes {
            app_cursor: true,
            ..TermModes::default()
        };
        assert_eq!(wheel_arrows(3, &normal), b"\x1b[A\x1b[A\x1b[A");
        assert_eq!(wheel_arrows(-2, &normal), b"\x1b[B\x1b[B");
        assert_eq!(wheel_arrows(1, &app), b"\x1bOA");
        assert_eq!(wheel_arrows(-1, &app), b"\x1bOB");
        assert_eq!(wheel_arrows(500, &normal).len(), 3 * MAX_WHEEL_STEPS);
        assert!(
            wheel_arrows(0, &normal).len() <= 3,
            "zero lines is never asked for"
        );
    }
}
