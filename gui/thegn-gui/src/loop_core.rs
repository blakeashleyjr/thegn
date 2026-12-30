//! The windowing-free heart of the desktop loop.
//!
//! winit calls in; this decides. Keeping it free of winit and wgpu types is
//! what lets the "no damage ⇒ no rebuild, no present" contract be a plain
//! unit test instead of something only a display could show.
//!
//! The flow per wake:
//!
//! 1. an event marks damage ([`LoopCore::damage_panes`], [`LoopCore::input`],
//!    [`LoopCore::geometry`], …) and its urgency;
//! 2. before sleeping, [`LoopCore::schedule`] asks the [`FramePacer`]:
//!    idle (block), redraw now, or redraw at a deadline (coalescing output);
//! 3. on `RedrawRequested`, [`LoopCore::frame`] runs `render_plan::plan` and
//!    drives a [`Painter`]: `Skip` touches nothing; `Incremental` rebuilds
//!    only damaged panes (and the bars / sidebar zones when named); `Full`
//!    relayouts. Then one present.
//!
//! The damage channels and the plan are `thegn_ui_core::render_plan` — the
//! TUI's own, unchanged — so the GUI and the TUI cannot drift.

use std::time::Duration;

use thegn_gfx::pacing::Instant;
use thegn_gfx::{FramePacer, Pace, Urgency};
use thegn_ui_core::PaneId;
use thegn_ui_core::render_plan::{Damage, Overlays, RenderPlan, plan};

/// Why a frame could not be presented (what the surface said when asked for
/// the next texture). The shell maps its graphics API's error onto this; the
/// policy for each lives here so it is testable without a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentFailure {
    /// The acquire timed out (compositor busy, GPU stalled).
    Timeout,
    /// The surface no longer matches the window; reconfigure it.
    Outdated,
    /// The surface was lost; reconfigure it.
    Lost,
    /// The window is covered or minimised: nothing can be shown.
    Occluded,
    /// The device ran out of memory. Not recoverable by waiting.
    OutOfMemory,
    /// The GPU device is gone (driver reset, GPU removed, `device.destroy()`);
    /// the device, surface and every GPU resource must be recreated.
    DeviceLost,
    /// No texture, reason not reported (the renderer's `acquire` collapses
    /// every failure to `None`): treated as a transient timeout.
    Unavailable,
}

/// What a [`Painter::present_outcome`] call did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentOutcome {
    /// The frame is on screen.
    Presented,
    /// The frame is on screen, but the surface reported it suboptimal:
    /// reconfigure before the next present.
    Suboptimal,
    /// Nothing was shown; the damage must be retried.
    Failed(PresentFailure),
}

/// What to do about one [`PresentFailure`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureAction {
    /// Retry after a backoff; `reconfigure` first when the surface itself
    /// is the problem.
    Retry {
        /// Reconfigure the surface before the retry.
        reconfigure: bool,
    },
    /// The window shows nothing: probe slowly (events normally lift this
    /// sooner, but not every platform sends them).
    WaitVisible,
    /// Give up: the process cannot continue.
    Exit,
    /// Drop the device and recreate it (see [`LoopCore::take_rebuild`]).
    Rebuild,
}

/// The policy table for [`PresentFailure`].
pub fn failure_action(f: PresentFailure) -> FailureAction {
    match f {
        PresentFailure::Outdated | PresentFailure::Lost => {
            FailureAction::Retry { reconfigure: true }
        }
        PresentFailure::Timeout | PresentFailure::Unavailable => {
            FailureAction::Retry { reconfigure: false }
        }
        PresentFailure::Occluded => FailureAction::WaitVisible,
        PresentFailure::OutOfMemory => FailureAction::Exit,
        PresentFailure::DeviceLost => FailureAction::Rebuild,
    }
}

/// Consecutive failures after which retries stop until a window event
/// ([`LoopCore::resume`]) says something changed. At the schedule below that
/// is a little over ten seconds of trying, then silence, not a loop.
pub const MAX_RETRIES: u32 = 12;

/// The wait before retry number `failures` (1-based): 16 ms, 100 ms, then 1 s.
/// An occluded window starts at 100 ms (there is no point in a fast retry).
pub fn retry_delay(failures: u32, f: PresentFailure) -> Duration {
    let n = if f == PresentFailure::Occluded {
        failures.max(2)
    } else {
        failures
    };
    match n {
        0 | 1 => Duration::from_millis(16),
        2 => Duration::from_millis(100),
        _ => Duration::from_secs(1),
    }
}

/// How redraws are clocked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FrameClock {
    /// A CPU timer ([`Pace::At`]) wakes the loop at the pacer's deadline.
    /// The fallback on X11 and Windows, and the default.
    #[default]
    Timer,
    /// The windowing system paces `RedrawRequested` to the display (Wayland
    /// frame callbacks, `CADisplayLink`, `requestAnimationFrame`): a frame
    /// that is not due yet just asks for the next redraw instead of arming a
    /// timer. Guarded by [`VSYNC_SPIN_LIMIT`].
    Vsync,
}

/// Consecutive deferred redraws after which a [`FrameClock::Vsync`] loop
/// falls back to a timer for the next one: a platform that delivers
/// `RedrawRequested` immediately (nothing was presented, so no frame callback
/// is pending) must not turn the deferral into a spin.
pub const VSYNC_SPIN_LIMIT: u32 = 3;

/// The side effects a frame may have. Implemented by the GPU shell; mocked
/// in tests.
pub trait Painter {
    /// Relayout and rebuild every display list (the `Full` plan).
    fn rebuild_full(&mut self);
    /// Rebuild only these panes' dirty rows, plus the named zones (the
    /// `Incremental` plan). Chrome not named here is untouched.
    fn rebuild_incremental(&mut self, panes: &[PaneId], bars: bool, statusbar: bool, sidebar: bool);
    /// Upload, encode and present. `false` when there was no surface texture
    /// (the frame is then retried, with a backoff, never in a tight loop).
    fn present(&mut self) -> bool;
    /// [`Self::present`] with the reason for a failure. The default maps
    /// `false` to [`PresentFailure::Unavailable`]; a shell that can tell why
    /// overrides this.
    fn present_outcome(&mut self) -> PresentOutcome {
        if self.present() {
            PresentOutcome::Presented
        } else {
            PresentOutcome::Failed(PresentFailure::Unavailable)
        }
    }
    /// Reconfigure the surface (after [`PresentFailure::Outdated`] or
    /// [`PresentFailure::Lost`], or after a [`PresentOutcome::Suboptimal`]
    /// frame).
    fn reconfigure(&mut self) {}
}

/// Loop counters — the instrumented proof of the idle contract.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LoopCounters {
    /// Times the loop asked the window for a redraw.
    pub redraw_requests: u64,
    /// Redraw callbacks that found no damage (plan `Skip`).
    pub skipped: u64,
    /// Redraw callbacks that arrived before a frame was due and left the
    /// damage for the pacer's deadline.
    pub deferred: u64,
    /// Full rebuilds.
    pub full_rebuilds: u64,
    /// Incremental (pane/bars) rebuilds.
    pub incremental_rebuilds: u64,
    /// Frames presented.
    pub presents: u64,
    /// Presents that failed (no surface texture).
    pub present_failures: u64,
}

/// Failed-present bookkeeping: when the next attempt may happen, and whether
/// the scene already reflects the pending damage (so only the present is
/// repeated, not the rebuild).
#[derive(Debug, Default)]
struct Retry {
    failures: u32,
    next_at: Option<Instant>,
    /// The scene was rebuilt for the damage now pending.
    scene_current: bool,
    reconfigure: bool,
    stalled: bool,
}

impl Retry {
    fn reset(&mut self) {
        *self = Self::default();
    }
}

/// What the loop should do before it sleeps: [`LoopCore::wake_plan`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WakePlan {
    /// Ask the window for a redraw now.
    pub redraw: bool,
    /// Wake at this instant (the earliest pacer, retry or caller deadline);
    /// `None` blocks until an event arrives.
    pub until: Option<Instant>,
}

/// Damage, overlays and pacing for one window.
#[derive(Debug, Default)]
pub struct LoopCore {
    damage: Damage,
    /// Live overlays (the command palette).
    pub overlays: Overlays,
    /// Frame pacing.
    pub pacer: FramePacer,
    /// How redraws are clocked (default: a timer).
    pub clock: FrameClock,
    urgency_input: bool,
    redraw_pending: bool,
    counters: LoopCounters,
    panes_scratch: Vec<PaneId>,
    retry: Retry,
    deferral_streak: u32,
    fatal: Option<String>,
    rebuild: bool,
    notice: Option<String>,
}

impl LoopCore {
    /// A core with the given pacer.
    pub fn new(pacer: FramePacer) -> Self {
        Self {
            pacer,
            ..Self::default()
        }
    }

    /// Counters so far.
    pub fn counters(&self) -> LoopCounters {
        self.counters
    }

    /// A key press: output arriving within the echo window is the program
    /// answering it and is drawn at once, not at the next interval.
    pub fn key_pressed(&mut self, now: Instant) {
        self.pacer.note_input(now);
    }

    /// Something other than the loop's own timers happened to the window
    /// (shown, resized, focused, scale change): a stalled or backed-off
    /// present may succeed now.
    pub fn resume(&mut self) {
        self.retry.reset();
        self.deferral_streak = 0;
    }

    /// A fatal condition the shell must exit on (and report), once.
    pub fn take_fatal(&mut self) -> Option<String> {
        self.fatal.take()
    }

    /// Whether the shell must recreate the graphics device and resources.
    pub fn take_rebuild(&mut self) -> bool {
        std::mem::take(&mut self.rebuild)
    }

    /// Take a one-time notice for the user.
    pub fn take_notice(&mut self) -> Option<String> {
        self.notice.take()
    }

    /// Pane output arrived (paced and coalesced, not immediate).
    pub fn damage_panes(&mut self, panes: impl IntoIterator<Item = PaneId>) {
        self.damage.panes.extend(panes);
        self.retry.scene_current = false;
    }

    /// User input changed `panes` (immediate redraw).
    pub fn input(&mut self, panes: impl IntoIterator<Item = PaneId>) {
        self.damage.panes.extend(panes);
        self.urgency_input = true;
        self.retry.scene_current = false;
    }

    /// Geometry changed: resize, scale factor, becoming visible (immediate).
    pub fn geometry(&mut self) {
        self.damage.full = true;
        self.urgency_input = true;
        self.resume();
        self.retry.scene_current = false;
    }

    /// Chrome state changed (immediate).
    pub fn chrome(&mut self) {
        self.damage.chrome = true;
        self.urgency_input = true;
        self.retry.scene_current = false;
    }

    /// Merge damage recorded elsewhere (the app); `urgent` for input.
    pub fn merge(&mut self, d: Damage, urgent: bool) {
        if !d.is_empty() {
            self.retry.scene_current = false;
        }
        self.damage.full |= d.full;
        self.damage.chrome |= d.chrome;
        self.damage.switch |= d.switch;
        self.damage.bars |= d.bars;
        self.damage.statusbar |= d.statusbar;
        self.damage.sidebar |= d.sidebar;
        self.damage.panes.extend(d.panes);
        self.urgency_input |= urgent;
    }

    /// Whether any damage or overlay is pending.
    pub fn pending(&self) -> bool {
        !self.damage.is_empty()
    }

    /// The pending damage.
    pub fn damage(&self) -> &Damage {
        &self.damage
    }

    fn urgency(&self) -> Urgency {
        // Overlays only widen a frame that damage already asked for (they
        // turn it `Full`); on their own they never schedule one, or an open
        // palette would repaint every refresh.
        if self.damage.is_empty() {
            Urgency::None
        } else if self.urgency_input {
            Urgency::Input
        } else {
            Urgency::Output
        }
    }

    /// Slack granted to a vsync-clocked redraw: the callback lands a little
    /// either side of one interval after the last present, and a strict
    /// "one full interval" rule would drop alternate callbacks (half rate).
    fn slack(&self) -> Duration {
        match self.clock {
            FrameClock::Vsync => self.pacer.output_interval() / 4,
            FrameClock::Timer => Duration::ZERO,
        }
    }

    /// Before the loop sleeps: what to do. Returns [`Pace::Now`] only when
    /// a redraw is not already pending (so the caller requests one exactly
    /// once); [`Pace::At`] means "wake then and call `schedule` again".
    ///
    /// After a failed present this never returns `Now` before the retry
    /// backoff has elapsed, however many times it is asked.
    pub fn schedule(&mut self, now: Instant) -> Pace {
        if self.redraw_pending || self.rebuild {
            return Pace::Idle;
        }
        let pace = self.pacer.decide(self.urgency(), now);
        if pace == Pace::Idle || self.retry.stalled {
            return Pace::Idle;
        }
        if let Some(at) = self.retry.next_at
            && now < at
        {
            return Pace::At(at);
        }
        let pace = match (pace, self.clock) {
            // The display clock gates the redraw itself; ask for it now,
            // unless it has been answered too eagerly (see VSYNC_SPIN_LIMIT).
            (Pace::At(_), FrameClock::Vsync) if self.deferral_streak < VSYNC_SPIN_LIMIT => {
                Pace::Now
            }
            (p, _) => p,
        };
        if pace == Pace::Now {
            self.redraw_pending = true;
            self.counters.redraw_requests += 1;
        }
        pace
    }

    /// [`Self::schedule`], merged with the caller's own deadlines (an app
    /// debounce, a synchronized-update expiry, an animation's next step).
    /// Those are the only timers the loop ever arms, and only while they are
    /// pending: with no damage and no deadline the plan is "block".
    pub fn wake_plan(
        &mut self,
        now: Instant,
        deadlines: impl IntoIterator<Item = Option<Instant>>,
    ) -> WakePlan {
        let mut until = deadlines.into_iter().flatten().min();
        let redraw = match self.schedule(now) {
            Pace::Now => true,
            Pace::At(t) => {
                until = Some(until.map_or(t, |u| u.min(t)));
                false
            }
            Pace::Idle => false,
        };
        WakePlan { redraw, until }
    }

    /// The window delivered `RedrawRequested` (ours or the system's, e.g.
    /// an expose). Runs the plan and drives the painter.
    pub fn frame(&mut self, now: Instant, painter: &mut dyn Painter) -> RenderPlan {
        self.redraw_pending = false;
        if self.rebuild {
            return RenderPlan::Skip;
        }
        if self.pacer.hidden() {
            // Keep the damage; draw when visible again.
            return RenderPlan::Skip;
        }
        if self.damage.is_empty() {
            self.counters.skipped += 1;
            return RenderPlan::Skip;
        }
        // A redraw inside a failed present's backoff (an expose, a user
        // event) waits for the deadline the schedule already holds.
        if self.retry.next_at.is_some_and(|at| now < at) || self.retry.stalled {
            self.counters.deferred += 1;
            return RenderPlan::Skip;
        }
        // The pacer decides whether a frame is due; the display only clocks
        // when we are asked. Output is coalesced, input and echo never wait.
        if self.urgency() == Urgency::Output
            && let Pace::At(_) = self.pacer.decide(Urgency::Output, now + self.slack())
        {
            self.counters.deferred += 1;
            self.deferral_streak += 1;
            return RenderPlan::Skip;
        }
        self.deferral_streak = 0;
        let p = plan(&self.damage, &self.overlays);
        if !self.retry.scene_current {
            match &p {
                RenderPlan::Skip => {}
                RenderPlan::Full => {
                    painter.rebuild_full();
                    self.counters.full_rebuilds += 1;
                }
                RenderPlan::Incremental {
                    panes,
                    bars,
                    statusbar,
                    sidebar,
                } => {
                    self.panes_scratch.clear();
                    self.panes_scratch.extend_from_slice(panes);
                    painter.rebuild_incremental(&self.panes_scratch, *bars, *statusbar, *sidebar);
                    self.counters.incremental_rebuilds += 1;
                }
            }
        }
        if self.retry.reconfigure {
            self.retry.reconfigure = false;
            painter.reconfigure();
        }
        let outcome = painter.present_outcome();
        match outcome {
            PresentOutcome::Presented | PresentOutcome::Suboptimal => {
                self.counters.presents += 1;
                self.damage.clear();
                self.urgency_input = false;
                self.pacer.presented(now);
                self.retry.reset();
                // After the reset, which clears the flag.
                self.retry.reconfigure = outcome == PresentOutcome::Suboptimal;
            }
            PresentOutcome::Failed(f) => self.present_failed(f, now),
        }
        p
    }

    /// Book a failed present, keeping its damage for a retry or rebuild.
    fn present_failed(&mut self, f: PresentFailure, now: Instant) {
        self.counters.present_failures += 1;
        if failure_action(f) == FailureAction::Rebuild {
            self.rebuild = true;
            self.retry.scene_current = false;
            self.urgency_input = false;
            return;
        }
        self.retry.scene_current = true;
        self.retry.failures += 1;
        // A failed frame is no longer input-urgent: whatever is drawn next
        // is paced by the backoff, never by "now".
        self.urgency_input = false;
        match failure_action(f) {
            FailureAction::Rebuild => unreachable!("handled above"),
            FailureAction::Exit => {
                self.fatal = Some(format!(
                    "the GPU ran out of memory presenting a frame ({f:?}); exiting"
                ));
                self.retry.stalled = true;
            }
            FailureAction::Retry { reconfigure } => self.retry.reconfigure |= reconfigure,
            FailureAction::WaitVisible => {}
        }
        if self.retry.failures > MAX_RETRIES {
            if !self.retry.stalled {
                self.notice = Some(format!(
                    "the window stopped drawing: the GPU failed to present {} times ({f:?}); \
                     move, resize or refocus the window to retry",
                    self.retry.failures
                ));
                self.retry.stalled = true;
            }
            log::error!(
                "present failed {} times in a row ({f:?}); waiting for a window event",
                self.retry.failures
            );
        }
        self.retry.next_at = Some(now + retry_delay(self.retry.failures, f));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use thegn_gfx::Visibility;

    #[derive(Default)]
    struct Mock {
        full: u32,
        incremental: u32,
        panes: Vec<Vec<PaneId>>,
        presents: u32,
        attempts: Vec<Instant>,
        reconfigures: u32,
        /// While set, every present fails with this.
        fail: Option<PresentFailure>,
        /// While set, every present succeeds but reports suboptimal.
        suboptimal: bool,
    }
    impl Painter for Mock {
        fn rebuild_full(&mut self) {
            self.full += 1;
        }
        fn rebuild_incremental(&mut self, panes: &[PaneId], _: bool, _: bool, _: bool) {
            self.incremental += 1;
            self.panes.push(panes.to_vec());
        }
        fn present(&mut self) -> bool {
            self.presents += 1;
            true
        }
        fn present_outcome(&mut self) -> PresentOutcome {
            match self.fail {
                Some(f) => PresentOutcome::Failed(f),
                None => {
                    self.presents += 1;
                    if self.suboptimal {
                        PresentOutcome::Suboptimal
                    } else {
                        PresentOutcome::Presented
                    }
                }
            }
        }
        fn reconfigure(&mut self) {
            self.reconfigures += 1;
        }
    }

    fn core() -> LoopCore {
        let mut p = FramePacer::default();
        p.set_refresh_millihertz(Some(120_000));
        LoopCore::new(p)
    }

    #[test]
    fn no_damage_neither_schedules_rebuilds_nor_presents() {
        let mut c = core();
        let mut m = Mock::default();
        let now = Instant::now();
        // Many idle wakes (e.g. proxy wakes carrying nothing): no redraw.
        for _ in 0..1000 {
            assert_eq!(c.schedule(now), Pace::Idle);
        }
        // A spurious system redraw (expose) with no damage: Skip, nothing done.
        assert_eq!(c.frame(now, &mut m), RenderPlan::Skip);
        assert_eq!((m.full, m.panes.len(), m.presents), (0, 0, 0));
        assert_eq!(
            c.counters(),
            LoopCounters {
                skipped: 1,
                ..Default::default()
            }
        );
    }

    #[test]
    fn pane_output_rebuilds_only_that_pane() {
        let mut c = core();
        let mut m = Mock::default();
        let now = Instant::now();
        c.damage_panes([4]);
        assert_eq!(c.schedule(now), Pace::Now);
        assert!(matches!(
            c.frame(now, &mut m),
            RenderPlan::Incremental { .. }
        ));
        assert_eq!((m.full, m.panes.clone(), m.presents), (0, vec![vec![4]], 1));
        // Afterwards, idle again.
        assert_eq!(c.schedule(now), Pace::Idle);
    }

    #[test]
    fn many_output_wakes_in_one_interval_coalesce_to_one_frame() {
        let mut c = core();
        let mut m = Mock::default();
        let t0 = Instant::now();
        c.damage_panes([1]);
        assert_eq!(c.schedule(t0), Pace::Now);
        c.frame(t0, &mut m);
        let mut deadline = None;
        for k in 0..50u64 {
            c.damage_panes([1]);
            match c.schedule(t0 + Duration::from_micros(100 * k)) {
                Pace::At(t) => deadline = Some(t),
                other => panic!("output inside the interval must defer, got {other:?}"),
            }
        }
        let due = deadline.unwrap();
        assert_eq!(c.schedule(due), Pace::Now);
        c.frame(due, &mut m);
        assert_eq!(m.presents, 2, "51 output wakes ⇒ 2 frames");
    }

    #[test]
    fn input_redraws_immediately_and_resize_is_full() {
        let mut c = core();
        let mut m = Mock::default();
        let t0 = Instant::now();
        c.damage_panes([1]);
        c.schedule(t0);
        c.frame(t0, &mut m);
        c.input([1]);
        assert_eq!(c.schedule(t0 + Duration::from_micros(10)), Pace::Now);
        c.frame(t0, &mut m);
        c.geometry();
        c.schedule(t0);
        assert_eq!(c.frame(t0, &mut m), RenderPlan::Full);
        assert_eq!(m.full, 1);
    }

    #[test]
    fn hidden_window_presents_nothing_and_keeps_damage() {
        let mut c = core();
        let mut m = Mock::default();
        c.pacer.set_visibility(Visibility::Hidden);
        c.damage_panes([1]);
        assert_eq!(c.schedule(Instant::now()), Pace::Idle);
        assert_eq!(c.frame(Instant::now(), &mut m), RenderPlan::Skip);
        assert_eq!(m.presents, 0);
        assert!(!c.damage().is_empty());
        c.pacer.set_visibility(Visibility::Focused);
        assert_eq!(c.schedule(Instant::now()), Pace::Now);
    }

    #[test]
    fn an_open_overlay_alone_never_schedules_frames() {
        let mut c = core();
        let mut m = Mock::default();
        c.overlays.layers = true;
        assert_eq!(c.schedule(Instant::now()), Pace::Idle);
        assert_eq!(c.frame(Instant::now(), &mut m), RenderPlan::Skip);
        // With damage under an overlay, the frame is Full.
        c.damage_panes([3]);
        assert_eq!(c.schedule(Instant::now()), Pace::Now);
        assert_eq!(c.frame(Instant::now(), &mut m), RenderPlan::Full);
        assert_eq!(c.schedule(Instant::now()), Pace::Idle);
    }

    #[test]
    fn a_pending_redraw_is_requested_once() {
        let mut c = core();
        c.input([1]);
        assert_eq!(c.schedule(Instant::now()), Pace::Now);
        assert_eq!(c.schedule(Instant::now()), Pace::Idle);
        assert_eq!(c.counters().redraw_requests, 1);
    }

    /// Drive `c` on a virtual clock the way the shell does: a requested
    /// redraw runs the frame at once, a deadline advances the clock to it,
    /// idle ends the run. Returns when the loop went idle or `limit` passed.
    fn drive(c: &mut LoopCore, m: &mut Mock, mut now: Instant, limit: Duration) -> Instant {
        let end = now + limit;
        for _ in 0..10_000 {
            match c.schedule(now) {
                Pace::Now => {
                    m.attempts.push(now);
                    c.frame(now, m);
                }
                Pace::At(t) => {
                    assert!(t >= now, "a deadline in the past");
                    now = t;
                }
                Pace::Idle => return now,
            }
            if now >= end {
                return now;
            }
        }
        panic!("the loop did not settle in 10000 steps: a busy loop");
    }

    #[test]
    fn a_failing_surface_is_retried_on_a_backoff_never_in_a_tight_loop() {
        let mut c = core();
        let mut m = Mock {
            fail: Some(PresentFailure::Timeout),
            ..Mock::default()
        };
        let t0 = Instant::now();
        c.input([1]);
        let end = drive(&mut c, &mut m, t0, Duration::from_secs(60));
        // Retries are bounded: they stop after MAX_RETRIES and the loop idles.
        assert!(
            c.counters().present_failures <= u64::from(MAX_RETRIES) + 1,
            "{:?}",
            c.counters()
        );
        assert_eq!(
            c.schedule(end),
            Pace::Idle,
            "stalled: no retry until a window event"
        );
        assert!(c.pending(), "the damage is kept for the retry");
        // Each attempt waits at least the backoff before it.
        let gaps: Vec<_> = m.attempts.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(
            gaps.iter().all(|g| *g >= Duration::from_millis(16)),
            "{gaps:?}"
        );
        assert_eq!(gaps[0], Duration::from_millis(16));
        assert_eq!(gaps[1], Duration::from_millis(100));
        assert!(
            gaps[2..].iter().all(|g| *g == Duration::from_secs(1)),
            "{gaps:?}"
        );
        let notice = c.take_notice().expect("stall notice");
        assert!(notice.contains("stopped drawing"));
        assert_eq!(c.take_notice(), None, "reported once");
        // A window event lifts the stall and the frame goes out.
        m.fail = None;
        c.geometry();
        assert_eq!(c.schedule(end), Pace::Now);
        c.frame(end, &mut m);
        assert_eq!(c.counters().presents, 1);
        assert!(!c.pending());
    }

    #[test]
    fn device_loss_requests_a_rebuild_not_a_stall() {
        let mut c = core();
        let mut m = Mock {
            fail: Some(PresentFailure::DeviceLost),
            ..Mock::default()
        };
        let now = Instant::now();
        c.input([1]);
        drive(&mut c, &mut m, now, Duration::from_secs(60));
        assert!(c.take_rebuild());
        assert!(!c.take_rebuild());
        assert_eq!(c.take_notice(), None);

        c.resume();
        c.geometry();
        m.fail = None;
        let next = now + Duration::from_secs(60);
        assert_eq!(c.schedule(next), Pace::Now);
        c.frame(next, &mut m);
        assert_eq!(c.counters().presents, 1);
        assert!(m.full >= 1, "the scene must be rebuilt for the new device");
    }

    #[test]
    fn schedule_never_answers_now_inside_the_backoff_however_often_it_is_asked() {
        let mut c = core();
        let mut m = Mock {
            fail: Some(PresentFailure::Timeout),
            ..Mock::default()
        };
        let t0 = Instant::now();
        c.input([1]);
        assert_eq!(c.schedule(t0), Pace::Now);
        c.frame(t0, &mut m);
        for k in 0..1000u64 {
            let now = t0 + Duration::from_micros(k * 10);
            assert_eq!(
                c.schedule(now),
                Pace::At(t0 + Duration::from_millis(16)),
                "ask {k}"
            );
        }
        assert_eq!(c.counters().redraw_requests, 1);
        // An OS redraw (expose) inside the window neither presents nor rebuilds.
        let attempts = m.attempts.len();
        c.frame(t0 + Duration::from_millis(5), &mut m);
        assert_eq!(
            (m.presents, m.attempts.len(), c.counters().present_failures),
            (0, attempts, 1)
        );
    }

    #[test]
    fn a_retry_only_presents_what_is_already_built() {
        let mut c = core();
        let mut m = Mock {
            fail: Some(PresentFailure::Timeout),
            ..Mock::default()
        };
        let t0 = Instant::now();
        c.damage_panes([1]);
        assert_eq!(c.schedule(t0), Pace::Now);
        c.frame(t0, &mut m);
        assert_eq!(m.incremental, 1);
        m.fail = None;
        let t1 = t0 + Duration::from_millis(16);
        assert_eq!(c.schedule(t1), Pace::Now);
        c.frame(t1, &mut m);
        assert_eq!(
            (m.incremental, m.presents),
            (1, 1),
            "no second rebuild for the same damage"
        );
        // New damage between failure and retry does rebuild.
        m.fail = Some(PresentFailure::Timeout);
        c.damage_panes([2]);
        c.frame(t1 + Duration::from_millis(20), &mut m);
        m.fail = None;
        c.damage_panes([3]);
        let t2 = t1 + Duration::from_secs(1);
        assert_eq!(c.schedule(t2), Pace::Now);
        c.frame(t2, &mut m);
        assert_eq!(m.incremental, 3);
    }

    #[test]
    fn every_failure_variant_has_its_own_policy() {
        use PresentFailure::*;
        assert_eq!(
            failure_action(Outdated),
            FailureAction::Retry { reconfigure: true }
        );
        assert_eq!(
            failure_action(Lost),
            FailureAction::Retry { reconfigure: true }
        );
        assert_eq!(
            failure_action(Timeout),
            FailureAction::Retry { reconfigure: false }
        );
        assert_eq!(
            failure_action(Unavailable),
            FailureAction::Retry { reconfigure: false }
        );
        assert_eq!(failure_action(Occluded), FailureAction::WaitVisible);
        assert_eq!(failure_action(OutOfMemory), FailureAction::Exit);
        assert_eq!(failure_action(DeviceLost), FailureAction::Rebuild);
        assert_eq!(retry_delay(1, Timeout), Duration::from_millis(16));
        assert_eq!(
            retry_delay(1, Occluded),
            Duration::from_millis(100),
            "no fast probe while covered"
        );
        assert_eq!(retry_delay(9, Lost), Duration::from_secs(1));
    }

    #[test]
    fn a_lost_surface_is_reconfigured_once_before_the_retry() {
        let mut c = core();
        let mut m = Mock {
            fail: Some(PresentFailure::Lost),
            ..Mock::default()
        };
        let t0 = Instant::now();
        c.input([1]);
        c.schedule(t0);
        c.frame(t0, &mut m);
        assert_eq!(
            m.reconfigures, 0,
            "the reconfigure happens before the NEXT present"
        );
        let t1 = t0 + Duration::from_millis(16);
        m.fail = None;
        c.schedule(t1);
        c.frame(t1, &mut m);
        assert_eq!((m.reconfigures, c.counters().presents), (1, 1));
    }

    #[test]
    fn a_suboptimal_present_reconfigures_once_before_the_next() {
        let mut c = core();
        let mut m = Mock {
            suboptimal: true,
            ..Mock::default()
        };
        let t0 = Instant::now();
        c.input([1]);
        c.schedule(t0);
        c.frame(t0, &mut m);
        assert_eq!((m.reconfigures, c.counters().presents), (0, 1));
        assert!(!c.pending(), "the frame is on screen");
        m.suboptimal = false;
        let t1 = t0 + Duration::from_millis(16);
        c.input([1]);
        c.schedule(t1);
        c.frame(t1, &mut m);
        assert_eq!((m.reconfigures, c.counters().presents), (1, 2));
        let t2 = t1 + Duration::from_millis(16);
        c.input([1]);
        c.schedule(t2);
        c.frame(t2, &mut m);
        assert_eq!((m.reconfigures, c.counters().presents), (1, 3));
    }

    #[test]
    fn out_of_memory_is_fatal_and_stops_retrying() {
        let mut c = core();
        let mut m = Mock {
            fail: Some(PresentFailure::OutOfMemory),
            ..Mock::default()
        };
        let t0 = Instant::now();
        c.input([1]);
        c.schedule(t0);
        c.frame(t0, &mut m);
        assert!(c.take_fatal().unwrap().contains("out of memory"));
        assert_eq!(c.take_fatal(), None, "reported once");
        assert_eq!(c.schedule(t0 + Duration::from_secs(5)), Pace::Idle);
    }

    #[test]
    fn a_successful_present_resets_the_backoff() {
        let mut c = core();
        let mut m = Mock {
            fail: Some(PresentFailure::Timeout),
            ..Mock::default()
        };
        let t0 = Instant::now();
        c.input([1]);
        c.schedule(t0);
        c.frame(t0, &mut m);
        c.schedule(t0 + Duration::from_millis(16));
        c.frame(t0 + Duration::from_millis(16), &mut m);
        m.fail = None;
        let t = t0 + Duration::from_millis(116);
        c.schedule(t);
        c.frame(t, &mut m);
        assert_eq!(c.counters().presents, 1);
        m.fail = Some(PresentFailure::Timeout);
        c.input([1]);
        assert_eq!(c.schedule(t), Pace::Now);
        c.frame(t, &mut m);
        assert_eq!(
            c.schedule(t),
            Pace::At(t + Duration::from_millis(16)),
            "back to the first, short, delay"
        );
    }

    #[test]
    fn a_covered_window_probes_slowly_and_presents_nothing() {
        let mut c = core();
        let mut m = Mock {
            fail: Some(PresentFailure::Occluded),
            ..Mock::default()
        };
        let t0 = Instant::now();
        c.input([1]);
        drive(&mut c, &mut m, t0, Duration::from_secs(5));
        assert_eq!(m.presents, 0);
        let attempts = m.attempts.len();
        assert!(attempts <= 7, "{attempts} probes in 5 s");
        assert!(
            m.attempts
                .windows(2)
                .all(|w| w[1] - w[0] >= Duration::from_millis(100))
        );
    }

    #[test]
    fn a_held_key_at_repeat_rate_draws_each_echo_without_waiting_for_the_pacer() {
        let mut c = core();
        let mut m = Mock::default();
        let t0 = Instant::now();
        c.damage_panes([1]);
        c.schedule(t0);
        c.frame(t0, &mut m);
        let interval = c.pacer.output_interval();
        // 30 Hz auto-repeat; the echo lands 2 ms after each press, well inside
        // the interval (8 ms at 120 Hz) of the previous frame.
        let mut now = t0;
        for k in 1..=10u64 {
            now = t0 + Duration::from_millis(33 * k);
            c.key_pressed(now);
            c.input([1]);
            assert_eq!(
                c.schedule(now),
                Pace::Now,
                "the key press itself draws at once"
            );
            c.frame(now, &mut m);
            let echo = now + Duration::from_millis(2);
            assert!(echo - now < interval);
            c.damage_panes([1]);
            assert_eq!(
                c.schedule(echo),
                Pace::Now,
                "echo {k} must not wait for the pacer"
            );
            c.frame(echo, &mut m);
        }
        assert_eq!(c.counters().presents, 1 + 20);
        // The same output without a key press in the window is coalesced.
        let quiet = now + Duration::from_millis(500);
        c.damage_panes([1]);
        c.schedule(quiet);
        c.frame(quiet, &mut m);
        c.damage_panes([1]);
        assert!(matches!(
            c.schedule(quiet + Duration::from_millis(1)),
            Pace::At(_)
        ));
    }

    #[test]
    fn output_wakes_in_one_interval_are_one_frame_with_a_display_clock_too() {
        let mut p = FramePacer::default();
        p.set_refresh_millihertz(Some(120_000));
        let mut c = LoopCore::new(p);
        c.clock = FrameClock::Vsync;
        let mut m = Mock::default();
        let t0 = Instant::now();
        c.damage_panes([1]);
        assert_eq!(c.schedule(t0), Pace::Now);
        c.frame(t0, &mut m);
        // 40 output wakes inside the interval: the redraw is requested once,
        // and when the display delivers it too early the pacer defers it.
        for k in 0..40u64 {
            c.damage_panes([1]);
            let now = t0 + Duration::from_micros(50 * k);
            let p = c.schedule(now);
            assert!(matches!(p, Pace::Now | Pace::Idle), "{p:?}");
        }
        assert_eq!(c.counters().redraw_requests, 2);
        let early = t0 + Duration::from_millis(2);
        c.frame(early, &mut m);
        assert_eq!(
            (m.presents, c.counters().deferred),
            (1, 1),
            "too early: deferred, not drawn"
        );
        // Within the slack of one interval the frame goes out (no half-rate judder).
        let due = t0 + c.pacer.output_interval() * 3 / 4 + Duration::from_micros(1);
        assert!(matches!(c.schedule(due), Pace::Now));
        c.frame(due, &mut m);
        assert_eq!(m.presents, 2);
    }

    #[test]
    fn a_display_clock_that_answers_too_eagerly_falls_back_to_a_timer() {
        let mut p = FramePacer::default();
        p.set_refresh_millihertz(Some(60_000));
        let mut c = LoopCore::new(p);
        c.clock = FrameClock::Vsync;
        let mut m = Mock::default();
        let t0 = Instant::now();
        c.damage_panes([1]);
        c.schedule(t0);
        c.frame(t0, &mut m);
        let mut now = t0 + Duration::from_micros(100);
        c.damage_panes([1]);
        let mut timer = None;
        for _ in 0..10 {
            match c.schedule(now) {
                Pace::Now => {
                    c.frame(now, &mut m);
                    now += Duration::from_micros(100);
                }
                Pace::At(t) => {
                    timer = Some(t);
                    break;
                }
                Pace::Idle => panic!("damage pending"),
            }
        }
        let t = timer.expect("the spin guard must hand over to a timer");
        assert!(c.counters().deferred <= u64::from(VSYNC_SPIN_LIMIT));
        assert_eq!(c.schedule(t), Pace::Now);
        c.frame(t, &mut m);
        assert_eq!(m.presents, 2);
    }

    #[test]
    fn a_stale_60hz_rate_halves_144hz_vsync_until_the_rate_is_re_read() {
        let mut p = FramePacer::default();
        p.set_refresh_millihertz(Some(60_000));
        let mut c = LoopCore::new(p);
        c.clock = FrameClock::Vsync;
        let mut m = Mock::default();
        let tick = Duration::from_secs_f64(1.0 / 144.0);
        let t0 = Instant::now();
        c.damage_panes([1]);
        c.schedule(t0);
        c.frame(t0, &mut m);
        let mut now = t0;
        let run_callbacks = |c: &mut LoopCore, m: &mut Mock, now: &mut Instant, n: u32| {
            for _ in 0..n {
                *now += tick;
                c.damage_panes([1]);
                assert_eq!(c.schedule(*now), Pace::Now);
                c.frame(*now, m);
            }
        };
        let before = m.presents;
        run_callbacks(&mut c, &mut m, &mut now, 20);
        assert_eq!(
            m.presents - before,
            10,
            "60 Hz presents every other callback"
        );
        assert_eq!(c.counters().deferred, 10);
        c.pacer.set_refresh_millihertz(Some(144_000));
        let before = m.presents;
        run_callbacks(&mut c, &mut m, &mut now, 20);
        assert_eq!(m.presents - before, 20, "144 Hz presents every callback");
    }

    #[test]
    fn wake_plan_blocks_with_no_damage_and_no_deadline() {
        let mut c = core();
        let now = Instant::now();
        for _ in 0..100 {
            assert_eq!(
                c.wake_plan(now, [None, None]),
                WakePlan {
                    redraw: false,
                    until: None
                }
            );
        }
        assert_eq!(c.counters().redraw_requests, 0);
    }

    #[test]
    fn wake_plan_arms_only_the_earliest_pending_deadline() {
        let mut c = core();
        let now = Instant::now();
        let a = now + Duration::from_millis(40);
        let b = now + Duration::from_millis(15);
        let plan = c.wake_plan(now, [Some(a), None, Some(b)]);
        assert_eq!(
            plan,
            WakePlan {
                redraw: false,
                until: Some(b)
            }
        );
        // Output inside the interval adds the pacer's deadline to the set.
        let mut m = Mock::default();
        c.damage_panes([1]);
        c.schedule(now);
        c.frame(now, &mut m);
        c.damage_panes([1]);
        let plan = c.wake_plan(now, [Some(a)]);
        assert_eq!(plan.until, Some(now + c.pacer.output_interval()));
        assert!(!plan.redraw);
    }

    #[test]
    fn occluded_or_zero_sized_presents_nothing_and_keeps_the_damage() {
        let mut c = core();
        let mut m = Mock::default();
        c.pacer.set_visibility(Visibility::Hidden);
        for k in 0..50u64 {
            c.input([1]);
            let now = Instant::now() + Duration::from_millis(k);
            assert_eq!(
                c.wake_plan(now, [None]),
                WakePlan {
                    redraw: false,
                    until: None
                }
            );
            c.frame(now, &mut m);
        }
        assert_eq!(
            (m.presents, m.attempts.len(), c.counters().present_failures),
            (0, 0, 0)
        );
        assert!(c.pending());
    }
}
