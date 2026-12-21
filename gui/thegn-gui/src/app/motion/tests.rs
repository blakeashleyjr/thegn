use super::*;

fn t0() -> Instant {
    Instant::now()
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

#[test]
fn at_rest_there_is_no_deadline_and_everything_is_in_place() {
    let m = Motion::new(false, t0());
    assert_eq!(m.deadline(), None);
    assert_eq!(
        (
            m.palette_opacity(),
            m.palette_offset(2.0),
            m.sidebar_offset(272.0),
            m.panel_offset(304.0)
        ),
        (1.0, 0.0, 0.0, 0.0)
    );
}

#[test]
fn the_palette_fades_in_rises_and_then_arms_no_deadline() {
    let start = t0();
    let mut m = Motion::new(false, t0());
    m.palette_opened(start);
    assert_eq!(m.palette_opacity(), 0.0);
    assert!(m.palette_offset(1.0) > 0.0, "starts below its place");
    assert!(
        m.deadline().is_some_and(|d| d <= start + ms(8)),
        "a frame is due at once"
    );
    // Mid-flight: partly visible, still a deadline.
    assert!(m.advance(start + ms(40)));
    let mid = m.palette_opacity();
    assert!(mid > 0.0 && mid < 1.0, "{mid}");
    assert!(m.deadline().is_some());
    // The deadline never passes the landing: the landing frame is requested.
    let landing = start + ms(u64::from(PALETTE_OPEN.ms));
    let mut now = start + ms(40);
    while let Some(d) = m.deadline() {
        assert!(d <= landing + ms(1), "a deadline beyond the landing");
        now = d;
        assert!(m.advance(now), "every armed frame is drawn");
    }
    assert_eq!(
        m.palette_opacity(),
        1.0,
        "the last frame is the exact target"
    );
    assert_eq!(m.palette_offset(1.0), 0.0);
    assert!(now >= landing - ms(1));
    // Nothing left armed: an idle UI sleeps.
    assert_eq!(m.deadline(), None);
    assert!(!m.advance(now + ms(500)), "no frame for a settled UI");
}

#[test]
fn landing_ends_every_tween_without_touching_the_preference() {
    let start = t0();
    let mut m = Motion::new(false, t0());
    m.palette_opened(start);
    m.sidebar_shown(start);
    m.panel_shown(start);
    assert_eq!(m.palette_opacity(), 0.0);
    m.land();
    assert_eq!(
        (
            m.palette_opacity(),
            m.sidebar_offset(272.0),
            m.panel_offset(304.0)
        ),
        (1.0, 0.0, 0.0)
    );
    assert!(!m.reduced(), "landing is not reduced motion");
    assert_eq!(m.deadline(), None);
}

#[test]
fn the_landing_frame_is_drawn_even_when_the_wake_is_late() {
    let start = t0();
    let mut m = Motion::new(false, t0());
    m.panel_shown(start);
    assert!(m.panel_offset(300.0) > 299.0);
    // The loop wakes long after the animation should have ended.
    assert!(
        m.advance(start + ms(5_000)),
        "the pending last frame still draws"
    );
    assert_eq!(m.panel_offset(300.0), 0.0);
    assert_eq!(m.deadline(), None);
    assert!(!m.advance(start + ms(5_008)));
}

#[test]
fn the_sidebar_and_panel_slide_from_their_own_edges() {
    let start = t0();
    let mut m = Motion::new(false, t0());
    m.sidebar_shown(start);
    m.panel_shown(start);
    assert!(m.sidebar_offset(272.0) < -270.0 && m.panel_offset(304.0) > 300.0);
    m.advance(start + ms(40));
    assert!(m.sidebar_offset(272.0) < 0.0 && m.sidebar_offset(272.0) > -272.0);
    assert!(m.panel_offset(304.0) > 0.0 && m.panel_offset(304.0) < 304.0);
    m.advance(start + ms(10_000));
    assert_eq!((m.sidebar_offset(272.0), m.panel_offset(304.0)), (0.0, 0.0));
}

/// Reduced motion: born finished, so no deadline is ever armed and the end
/// state shows at once.
#[test]
fn reduced_motion_arms_nothing_and_snaps_to_the_end() {
    let start = t0();
    let mut m = Motion::new(true, t0());
    m.palette_opened(start);
    m.sidebar_shown(start);
    m.panel_shown(start);
    assert_eq!(m.deadline(), None);
    assert_eq!(
        (
            m.palette_opacity(),
            m.sidebar_offset(272.0),
            m.panel_offset(304.0)
        ),
        (1.0, 0.0, 0.0)
    );
    assert!(!m.advance(start + ms(1)));
    // Switching to reduced mid-flight lands what is moving.
    let mut m = Motion::new(false, t0());
    m.palette_opened(start);
    assert!(m.deadline().is_some());
    m.set_reduced(true);
    assert_eq!(m.deadline(), None);
    assert_eq!(m.palette_opacity(), 1.0);
}

#[test]
fn reopening_mid_flight_restarts_cleanly() {
    let start = t0();
    let mut m = Motion::new(false, t0());
    m.palette_opened(start);
    m.advance(start + ms(60));
    m.palette_opened(start + ms(60));
    assert_eq!(m.palette_opacity(), 0.0);
    m.advance(start + ms(10_000));
    assert_eq!(m.palette_opacity(), 1.0);
    assert_eq!(m.deadline(), None);
}
