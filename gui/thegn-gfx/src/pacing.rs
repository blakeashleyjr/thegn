//! Frame pacing: when to present, how often, and with which present mode.
//!
//! Pure policy, no windowing types, so every rule is unit-tested. The shell
//! feeds it facts (display refresh rate, visibility, latency mode, what kind
//! of damage arrived) and asks one question: *redraw now, redraw at a
//! deadline, or stay asleep?*
//!
//! The rules:
//!
//! 1. **Idle is zero frames.** No damage ⇒ [`Pace::Idle`]: no redraw request,
//!    no deadline, the loop blocks.
//! 2. **The budget comes from the display.** The frame interval is
//!    `1 / refresh_rate` of the window's *current* monitor (8.3 ms at 120 Hz,
//!    6.9 ms at 144 Hz), re-read whenever the window moves or its scale
//!    factor changes. 60 Hz is only the fallback when the platform reports
//!    nothing.
//! 3. **Coalesce output.** Any number of pane-output wakes inside one refresh
//!    interval produce ONE frame: if the last present was less than an
//!    interval ago, the redraw is deferred to `last_present + interval`.
//! 4. **Input is immediate.** Key, mouse and resize damage request a redraw
//!    now — under vsync the present itself provides the pacing.
//! 5. **Down-clock when nobody is looking closely.** In
//!    [`LatencyMode::PowerSaver`], on battery, or while the window is
//!    unfocused, output-driven frames are capped at [`POWER_SAVER_HZ`].
//! 6. **Present nothing when hidden.** Occluded or minimised ⇒ damage is kept
//!    and nothing is drawn until the window is visible again.
//!
//! 7. **Input echo is immediate.** Output that arrives within
//!    [`ECHO_WINDOW`] of a key press ([`FramePacer::note_input`]) is the
//!    program echoing what was typed, so it is treated as [`Urgency::Input`]
//!    and is never held back to the next interval.
//!
//! **Present-mode policy** ([`choose_present_mode`]), also tabulated in
//! `gui/README.md`:
//!
//! | mode | order tried | tears? |
//! |---|---|---|
//! | `LowLatency` | Mailbox, FifoRelaxed, Fifo | FifoRelaxed tears on a late frame; chosen only when asked for |
//! | `Balanced` (default) | Fifo | never |
//! | `PowerSaver` | Fifo | never |
//!
//! We only render on damage, so a mailbox swapchain never spins. `Balanced`
//! deliberately avoids `FifoRelaxed` (adaptive vsync): it tears whenever a
//! frame is late. `desired_maximum_frame_latency` is 2 except in
//! `LowLatency` (1). With Fifo, latency 1 serialises the CPU and the GPU and
//! makes `get_current_texture` block the UI thread until the previous frame
//! is scanned out, delaying input and network handling by up to a refresh;
//! 2 keeps a frame in flight. Mailbox does not block, so `LowLatency` can
//! afford 1.
//!
//! Battery power is reported through [`FramePacer::set_on_battery`]. On Linux
//! `thegn-gui`'s `shell/power.rs` calls it (UPower, sysfs fallback).
//! TODO(battery): IOPowerSources on macOS, `navigator.getBattery` on web.

use std::time::Duration;

/// `std::time::Instant` on native; a `performance.now()` clock on wasm32
/// (std's panics there). Shells must use this type for [`Pace::At`].
pub use web_time::Instant;

/// The user's latency/power trade.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LatencyMode {
    /// Mailbox where available, frame latency 1.
    LowLatency,
    /// Plain vsync (never tears), frame latency 2. The default.
    #[default]
    Balanced,
    /// Plain vsync, frame latency 2, output frames capped at [`POWER_SAVER_HZ`].
    PowerSaver,
}

/// The present mode a [`LatencyMode`] gets from what the surface supports.
pub fn choose_present_mode(
    mode: LatencyMode,
    available: &[wgpu::PresentMode],
) -> wgpu::PresentMode {
    use wgpu::PresentMode::{Fifo, FifoRelaxed, Mailbox};
    let order: &[wgpu::PresentMode] = match mode {
        LatencyMode::LowLatency => &[Mailbox, FifoRelaxed, Fifo],
        LatencyMode::Balanced | LatencyMode::PowerSaver => &[Fifo],
    };
    order
        .iter()
        .copied()
        .find(|m| available.contains(m))
        .unwrap_or(Fifo)
}

/// `SurfaceConfiguration::desired_maximum_frame_latency` for a mode.
pub fn frame_latency(mode: LatencyMode) -> u32 {
    match mode {
        LatencyMode::LowLatency => 1,
        LatencyMode::Balanced | LatencyMode::PowerSaver => 2,
    }
}

/// Fallback refresh rate when the platform reports none.
pub const FALLBACK_HZ: f64 = 60.0;
/// The output-frame cap when down-clocked.
pub const POWER_SAVER_HZ: f64 = 30.0;
/// Output within this long of a key press is treated as its echo.
pub const ECHO_WINDOW: Duration = Duration::from_millis(50);

/// Window visibility as far as pacing cares.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Visibility {
    /// Visible and focused.
    #[default]
    Focused,
    /// Visible but not focused: output is down-clocked.
    Unfocused,
    /// Occluded or minimised: present nothing.
    Hidden,
}

/// What kind of damage is pending.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Urgency {
    /// Nothing changed.
    None,
    /// Streaming pane output, animation, scroll: paced to the refresh rate.
    Output,
    /// User input, resize, focus: redraw immediately.
    Input,
}

/// The pacing decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pace {
    /// Block; no frame wanted.
    Idle,
    /// Request a redraw now.
    Now,
    /// Sleep until this instant, then request a redraw.
    At(Instant),
}

/// Frame-pacing state for one window.
#[derive(Clone, Debug, Default)]
pub struct FramePacer {
    refresh_mhz: Option<u32>,
    mode: LatencyMode,
    visibility: Visibility,
    on_battery: bool,
    last_present: Option<Instant>,
    last_input: Option<Instant>,
}

impl FramePacer {
    /// A pacer in `mode` with an unknown refresh rate.
    pub fn new(mode: LatencyMode) -> Self {
        Self {
            mode,
            ..Self::default()
        }
    }

    /// Record the current monitor's refresh rate (winit's
    /// `MonitorHandle::refresh_rate_millihertz`); `None` means unknown.
    pub fn set_refresh_millihertz(&mut self, mhz: Option<u32>) {
        self.refresh_mhz = mhz.filter(|&m| m > 0);
    }

    /// Change the latency mode.
    pub fn set_mode(&mut self, mode: LatencyMode) {
        self.mode = mode;
    }

    /// The latency mode.
    pub fn mode(&self) -> LatencyMode {
        self.mode
    }

    /// Update visibility.
    pub fn set_visibility(&mut self, v: Visibility) {
        self.visibility = v;
    }

    /// Whether the machine runs on battery (see the module docs).
    pub fn set_on_battery(&mut self, on: bool) {
        self.on_battery = on;
    }

    /// The display's refresh rate in Hz.
    pub fn refresh_hz(&self) -> f64 {
        self.refresh_mhz
            .map_or(FALLBACK_HZ, |m| f64::from(m) / 1000.0)
    }

    /// One refresh interval — the frame budget.
    pub fn frame_budget(&self) -> Duration {
        Duration::from_secs_f64(1.0 / self.refresh_hz())
    }

    /// The minimum spacing between output-driven frames (the budget, or the
    /// down-clocked cap).
    pub fn output_interval(&self) -> Duration {
        let capped = self.mode == LatencyMode::PowerSaver
            || self.on_battery
            || self.visibility == Visibility::Unfocused;
        let hz = if capped {
            self.refresh_hz().min(POWER_SAVER_HZ)
        } else {
            self.refresh_hz()
        };
        Duration::from_secs_f64(1.0 / hz)
    }

    /// Record a key press at `now`: output arriving within [`ECHO_WINDOW`]
    /// is its echo and gets an immediate frame.
    pub fn note_input(&mut self, now: Instant) {
        self.last_input = Some(now);
    }

    /// True while output at `now` still counts as the echo of a key press.
    pub fn in_echo_window(&self, now: Instant) -> bool {
        self.last_input
            .is_some_and(|t| now >= t && now - t <= ECHO_WINDOW)
    }

    /// Whether drawing is pointless right now (occluded / minimised).
    pub fn hidden(&self) -> bool {
        self.visibility == Visibility::Hidden
    }

    /// Decide what to do about pending damage of `urgency` at `now`.
    pub fn decide(&self, urgency: Urgency, now: Instant) -> Pace {
        if urgency == Urgency::None || self.hidden() {
            return Pace::Idle;
        }
        if urgency == Urgency::Input || self.in_echo_window(now) {
            return Pace::Now;
        }
        match self.last_present {
            Some(t) if now < t + self.output_interval() => Pace::At(t + self.output_interval()),
            _ => Pace::Now,
        }
    }

    /// Record that a frame was presented at `now`.
    pub fn presented(&mut self, now: Instant) {
        self.last_present = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wgpu::PresentMode::*;

    #[test]
    fn budget_comes_from_the_display() {
        let mut p = FramePacer::new(LatencyMode::Balanced);
        assert_eq!(p.frame_budget(), Duration::from_secs_f64(1.0 / 60.0));
        p.set_refresh_millihertz(Some(120_000));
        assert!((p.frame_budget().as_secs_f64() - 0.008_333).abs() < 1e-5);
        p.set_refresh_millihertz(Some(144_000));
        assert!((p.frame_budget().as_secs_f64() - 0.006_944).abs() < 1e-5);
        p.set_refresh_millihertz(Some(0));
        assert_eq!(p.refresh_hz(), FALLBACK_HZ);
    }

    #[test]
    fn idle_is_zero_frames_and_hidden_presents_nothing() {
        let mut p = FramePacer::new(LatencyMode::LowLatency);
        let now = Instant::now();
        assert_eq!(p.decide(Urgency::None, now), Pace::Idle);
        p.set_visibility(Visibility::Hidden);
        assert_eq!(p.decide(Urgency::Input, now), Pace::Idle);
        assert_eq!(p.decide(Urgency::Output, now), Pace::Idle);
    }

    #[test]
    fn output_within_an_interval_coalesces_input_does_not() {
        let mut p = FramePacer::new(LatencyMode::Balanced);
        p.set_refresh_millihertz(Some(120_000));
        let t0 = Instant::now();
        assert_eq!(p.decide(Urgency::Output, t0), Pace::Now);
        p.presented(t0);
        let t1 = t0 + Duration::from_millis(2);
        let due = t0 + p.output_interval();
        // Many wakes inside the interval all map to the same single deadline.
        for k in 0..10 {
            assert_eq!(
                p.decide(Urgency::Output, t1 + Duration::from_micros(k * 100)),
                Pace::At(due)
            );
        }
        assert_eq!(p.decide(Urgency::Input, t1), Pace::Now);
        assert_eq!(p.decide(Urgency::Output, due), Pace::Now);
    }

    #[test]
    fn output_right_after_a_key_press_is_an_echo_and_is_immediate() {
        let mut p = FramePacer::new(LatencyMode::Balanced);
        p.set_refresh_millihertz(Some(60_000));
        let t0 = Instant::now();
        p.presented(t0);
        let t1 = t0 + Duration::from_millis(3);
        assert!(matches!(p.decide(Urgency::Output, t1), Pace::At(_)));
        p.note_input(t1);
        // Inside the window the echo is not coalesced to the next interval...
        assert_eq!(
            p.decide(Urgency::Output, t1 + Duration::from_millis(2)),
            Pace::Now
        );
        // ...and a long-past key press no longer counts.
        let late = t1 + ECHO_WINDOW + Duration::from_millis(1);
        p.presented(late);
        assert!(!p.in_echo_window(late));
        assert!(matches!(
            p.decide(Urgency::Output, late + Duration::from_millis(1)),
            Pace::At(_)
        ));
    }

    #[test]
    fn down_clocks_when_unfocused_power_saving_or_on_battery() {
        let mut p = FramePacer::new(LatencyMode::Balanced);
        p.set_refresh_millihertz(Some(144_000));
        let fast = p.output_interval();
        p.set_visibility(Visibility::Unfocused);
        assert_eq!(
            p.output_interval(),
            Duration::from_secs_f64(1.0 / POWER_SAVER_HZ)
        );
        p.set_visibility(Visibility::Focused);
        p.set_on_battery(true);
        assert!(p.output_interval() > fast);
        p.set_on_battery(false);
        p.set_mode(LatencyMode::PowerSaver);
        assert!(p.output_interval() > fast);
    }

    #[test]
    fn present_mode_policy() {
        let all = [Fifo, FifoRelaxed, Mailbox, Immediate];
        assert_eq!(choose_present_mode(LatencyMode::LowLatency, &all), Mailbox);
        // Balanced never tears: no FifoRelaxed, no Mailbox, no Immediate.
        assert_eq!(choose_present_mode(LatencyMode::Balanced, &all), Fifo);
        assert_eq!(
            choose_present_mode(LatencyMode::Balanced, &[Fifo, Mailbox, FifoRelaxed]),
            Fifo
        );
        assert_eq!(choose_present_mode(LatencyMode::PowerSaver, &all), Fifo);
        assert_eq!(choose_present_mode(LatencyMode::LowLatency, &[Fifo]), Fifo);
        assert_eq!(
            choose_present_mode(LatencyMode::LowLatency, &[Fifo, FifoRelaxed]),
            FifoRelaxed
        );
        // Immediate (tearing) is never chosen.
        assert_eq!(
            choose_present_mode(LatencyMode::LowLatency, &[Immediate, Fifo]),
            Fifo
        );
        assert_eq!(frame_latency(LatencyMode::LowLatency), 1);
        assert_eq!(
            frame_latency(LatencyMode::Balanced),
            2,
            "Fifo at latency 1 would block the UI thread in acquire"
        );
        assert_eq!(frame_latency(LatencyMode::PowerSaver), 2);
    }
}
