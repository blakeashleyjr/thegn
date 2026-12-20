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
    let cut = Cast::parse("x", &format!("{header}\n[1.0,\"o\",\"a\"]\n[2.0,\"o\",\"b")).unwrap();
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
