//! Property tests of frame pacing, through the loop core the shells use.
//!
//! A virtual clock replays random event timelines (output, key presses,
//! resizes, chrome changes, empty wakes) against `LoopCore` + `FramePacer`,
//! running the deadlines the pacer asks for exactly when they fall due.
//! The contract:
//!
//! - **no damage ⇒ no frame**: a redraw is requested, a deadline set or a
//!   frame presented only while damage is pending, and a timeline of empty
//!   wakes costs nothing;
//! - **no starvation**: damage waits at most one output interval before it
//!   is presented (input and echo: no wait at all);
//! - **coalescing**: output frames are at least one interval apart unless input
//!   or its echo is involved;
//! - a hidden window presents nothing and keeps its damage.
//!
//! A failure prints the shrunk timeline; the seed lands in
//! `proptest-regressions/prop_pacing.txt` (commit it).

mod common;

use std::time::Duration;

use proptest::prelude::*;
use thegn_gfx::pacing::Instant;
use thegn_gfx::{FramePacer, LatencyMode, Pace, Visibility};
use thegn_gui::loop_core::{LoopCore, Painter};
use thegn_ui_core::PaneId;

#[derive(Clone, Copy, Debug)]
enum Kind {
    /// Pane output.
    Output,
    /// A key press: input damage and the echo window.
    Key,
    /// Resize.
    Geometry,
    /// Chrome (hover, selection, tabs).
    Chrome,
    /// A wake that carried nothing (a spurious proxy wake, an expose).
    Nothing,
}

fn kind() -> impl Strategy<Value = Kind> {
    prop_oneof![
        6 => Just(Kind::Output),
        2 => Just(Kind::Key),
        1 => Just(Kind::Geometry),
        2 => Just(Kind::Chrome),
        3 => Just(Kind::Nothing),
    ]
}

/// Gaps in microseconds: bursts well inside an interval, ordinary spacing and
/// long silences.
fn gap() -> impl Strategy<Value = u64> {
    prop_oneof![5 => 0u64..2_000, 3 => 2_000u64..30_000, 1 => 30_000u64..400_000]
}

#[derive(Clone, Debug)]
struct Timeline {
    hz: u32,
    mode: LatencyMode,
    visibility: Visibility,
    events: Vec<(u64, Kind)>,
}

fn timeline() -> impl Strategy<Value = Timeline> {
    (
        prop::sample::select(vec![30u32, 60, 75, 120, 144, 240]),
        prop::sample::select(vec![
            LatencyMode::Balanced,
            LatencyMode::LowLatency,
            LatencyMode::PowerSaver,
        ]),
        prop::sample::select(vec![
            Visibility::Focused,
            Visibility::Focused,
            Visibility::Unfocused,
        ]),
        prop::collection::vec((gap(), kind()), 0..80),
    )
        .prop_map(|(hz, mode, visibility, events)| Timeline {
            hz,
            mode,
            visibility,
            events,
        })
}

#[derive(Default)]
struct Mock {
    presents: Vec<Instant>,
}

impl Painter for Mock {
    fn rebuild_full(&mut self) {}
    fn rebuild_incremental(&mut self, _: &[PaneId], _: bool, _: bool, _: bool) {}
    fn present(&mut self) -> bool {
        true
    }
}

/// One presented frame: when its oldest damage arrived, when its oldest
/// input-urgent damage arrived (if any), and when it was presented.
type Wait = (Instant, Option<Instant>, Instant);

struct Outcome {
    waits: Vec<Wait>,
    presents: Vec<Instant>,
    redraw_requests: u64,
    damage_events: usize,
    interval: Duration,
}

fn run(t: &Timeline) -> Result<Outcome, String> {
    let mut pacer = FramePacer::new(t.mode);
    pacer.set_refresh_millihertz(Some(t.hz * 1000));
    pacer.set_visibility(t.visibility);
    let interval = pacer.output_interval();
    let mut core = LoopCore::new(pacer);
    let mut painter = Mock::default();
    let base = Instant::now();
    let mut now = base;
    let mut deadline: Option<Instant> = None;
    let mut first_damage: Option<(Instant, Option<Instant>)> = None;
    let mut waits = Vec::new();
    let mut damage_events = 0;

    // Ask the pacer what to do at `now`, and do it.
    let pump = |core: &mut LoopCore,
                painter: &mut Mock,
                deadline: &mut Option<Instant>,
                first_damage: &mut Option<(Instant, Option<Instant>)>,
                waits: &mut Vec<Wait>,
                now: Instant|
     -> Result<(), String> {
        match core.schedule(now) {
            Pace::Idle => Ok(()),
            Pace::Now => {
                if !core.pending() {
                    return Err(format!(
                        "a redraw was requested at +{:?} with no damage pending",
                        now - base
                    ));
                }
                *deadline = None;
                core.frame(now, painter);
                painter.presents.push(now);
                if let Some((arrived, urgent)) = first_damage.take() {
                    waits.push((arrived, urgent, now));
                }
                Ok(())
            }
            Pace::At(d) => {
                if !core.pending() {
                    return Err(format!(
                        "a deadline was set at +{:?} with no damage pending",
                        now - base
                    ));
                }
                if d < now {
                    return Err(format!(
                        "a deadline in the past: +{:?} < +{:?}",
                        d - base,
                        now - base
                    ));
                }
                *deadline = Some(d);
                Ok(())
            }
        }
    };

    for (gap_us, kind) in &t.events {
        let target = now + Duration::from_micros(*gap_us);
        // Deadlines that fall due before the next event run first, in order.
        while let Some(d) = deadline {
            if d > target {
                break;
            }
            now = d;
            deadline = None;
            pump(
                &mut core,
                &mut painter,
                &mut deadline,
                &mut first_damage,
                &mut waits,
                now,
            )?;
        }
        now = target;
        let was_empty = !core.pending();
        let mut urgent = false;
        match kind {
            Kind::Output => core.damage_panes([1]),
            Kind::Key => {
                core.pacer.note_input(now);
                core.input([1]);
                urgent = true;
            }
            Kind::Geometry => {
                core.geometry();
                urgent = true;
            }
            Kind::Chrome => {
                core.chrome();
                urgent = true;
            }
            Kind::Nothing => {}
        }
        if !matches!(kind, Kind::Nothing) {
            damage_events += 1;
            let slot = first_damage.get_or_insert((now, None));
            if urgent && slot.1.is_none() {
                slot.1 = Some(now);
            }
        } else if was_empty && core.pending() {
            return Err("an empty wake created damage".into());
        }
        pump(
            &mut core,
            &mut painter,
            &mut deadline,
            &mut first_damage,
            &mut waits,
            now,
        )?;
    }
    // Let the last deadline run.
    while let Some(d) = deadline {
        now = d;
        deadline = None;
        pump(
            &mut core,
            &mut painter,
            &mut deadline,
            &mut first_damage,
            &mut waits,
            now,
        )?;
    }
    Ok(Outcome {
        waits,
        presents: painter.presents.clone(),
        redraw_requests: core.counters().redraw_requests,
        damage_events,
        interval,
    })
}

proptest! {
    #![proptest_config(common::cfg(512))]

    /// Damage is presented within one output interval of arriving (input and
    /// its echo immediately), and a visible window never ends with damage
    /// stranded.
    #[test]
    fn no_frame_without_damage_and_no_starvation(t in timeline()) {
        let o = match run(&t) { Ok(o) => o, Err(e) => return Err(TestCaseError::fail(e)) };
        for (arrived, urgent, presented) in &o.waits {
            let wait = *presented - *arrived;
            prop_assert!(wait <= o.interval, "damage waited {wait:?}, more than one interval ({:?})", o.interval);
            if let Some(u) = urgent {
                prop_assert_eq!(*presented, *u, "input damage was not presented at once");
            }
        }
        prop_assert!(o.presents.len() <= o.damage_events, "{} frames for {} damage events", o.presents.len(), o.damage_events);
        prop_assert_eq!(o.redraw_requests as usize, o.presents.len(), "every redraw request produced exactly one frame");
    }

    /// Coalescing: two frames driven by output alone are one interval apart.
    #[test]
    fn output_only_frames_are_spaced_by_the_interval(
        hz in prop::sample::select(vec![60u32, 120, 144]),
        gaps in prop::collection::vec(0u64..1_500, 2..120),
    ) {
        let t = Timeline { hz, mode: LatencyMode::Balanced, visibility: Visibility::Focused, events: gaps.into_iter().map(|g| (g, Kind::Output)).collect() };
        let o = match run(&t) { Ok(o) => o, Err(e) => return Err(TestCaseError::fail(e)) };
        for w in o.presents.windows(2) {
            let d = w[1] - w[0];
            prop_assert!(d + Duration::from_micros(1) >= o.interval, "output frames {d:?} apart, interval {:?}", o.interval);
        }
        // Far fewer frames than events: a burst is one frame.
        let span: u64 = t.events.iter().map(|(g, _)| g).sum();
        let max_frames = span / (o.interval.as_micros() as u64) + 2;
        prop_assert!(o.presents.len() as u64 <= max_frames, "{} frames in {span} us at {hz} Hz", o.presents.len());
    }

    /// A timeline of empty wakes costs nothing: no request, no deadline, no frame.
    #[test]
    fn empty_wakes_cost_nothing(gaps in prop::collection::vec(0u64..100_000, 0..200), hz in prop::sample::select(vec![60u32, 144])) {
        let t = Timeline { hz, mode: LatencyMode::Balanced, visibility: Visibility::Focused, events: gaps.into_iter().map(|g| (g, Kind::Nothing)).collect() };
        let o = match run(&t) { Ok(o) => o, Err(e) => return Err(TestCaseError::fail(e)) };
        prop_assert!(o.presents.is_empty() && o.redraw_requests == 0 && o.waits.is_empty());
    }

    /// A hidden window presents nothing, keeps its damage, and draws once it is shown.
    #[test]
    fn a_hidden_window_keeps_its_damage(kinds in prop::collection::vec(kind(), 1..30)) {
        let mut pacer = FramePacer::new(LatencyMode::Balanced);
        pacer.set_refresh_millihertz(Some(120_000));
        pacer.set_visibility(Visibility::Hidden);
        let mut core = LoopCore::new(pacer);
        let mut painter = Mock::default();
        let mut now = Instant::now();
        let mut any_damage = false;
        for k in kinds {
            now += Duration::from_millis(3);
            match k {
                Kind::Output => { core.damage_panes([1]); any_damage = true; }
                Kind::Key => { core.pacer.note_input(now); core.input([1]); any_damage = true; }
                Kind::Geometry => { core.geometry(); any_damage = true; }
                Kind::Chrome => { core.chrome(); any_damage = true; }
                Kind::Nothing => {}
            }
            prop_assert_eq!(core.schedule(now), Pace::Idle, "a hidden window asked for a redraw");
            core.frame(now, &mut painter);
        }
        prop_assert_eq!(core.counters().presents, 0);
        prop_assert_eq!(core.pending(), any_damage, "damage was dropped while hidden");
        core.pacer.set_visibility(Visibility::Focused);
        if any_damage {
            let p = core.schedule(now);
            prop_assert!(matches!(p, Pace::Now | Pace::At(_)), "no frame scheduled after becoming visible: {p:?}");
        }
    }
}
