use super::*;

fn t0() -> Instant {
    Instant::now()
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

#[test]
fn notices_read_as_a_level_from_their_wording() {
    for (text, level) in [
        (
            "kill refused: observer pane (toggle interactive first, Ctrl+Shift+I)",
            Level::Warn,
        ),
        ("paste: the focused pane is an observer", Level::Warn),
        ("copy: failed to reach the clipboard", Level::Error),
        ("daemon: connection refused", Level::Warn),
        ("the daemon rejected this client's token", Level::Error),
        ("Connected to the daemon", Level::Success),
        ("font 15px", Level::Info),
        ("session x is not on this daemon", Level::Warn),
    ] {
        assert_eq!(classify(text), level, "{text}");
    }
    assert!(
        Level::Error > Level::Warn
            && Level::Warn > Level::Success
            && Level::Success > Level::Info
    );
}

#[test]
fn an_empty_stack_arms_nothing() {
    let t = Toasts::new();
    assert!(t.is_empty() && t.deadline().is_none() && !t.animating());
    assert_eq!(t.opacity(), 1.0);
}

#[test]
fn a_toast_expires_by_level_and_the_deadline_is_exactly_its_expiry() {
    let now = t0();
    let mut t = Toasts::new();
    t.set_reduced(true);
    t.push(now, Level::Info, "a");
    t.push(now, Level::Error, "b");
    assert_eq!(
        t.deadline(),
        Some(now + secs(4)),
        "the earliest expiry, no frame timer under reduced motion"
    );
    assert!(!t.tick(now + secs(3)));
    assert!(t.tick(now + secs(4)));
    assert_eq!(t.items().len(), 1);
    assert_eq!(t.deadline(), Some(now + secs(10)));
    assert!(t.tick(now + secs(10)));
    assert!(
        t.is_empty() && t.deadline().is_none(),
        "idle again: no deadline"
    );
}

#[test]
fn an_identical_message_refreshes_and_counts_instead_of_stacking() {
    let now = t0();
    let mut t = Toasts::new();
    let a = t.push(now, Level::Warn, "refused");
    let b = t.push(now + secs(3), Level::Warn, "refused");
    assert_eq!(a, b);
    assert_eq!((t.items().len(), t.items()[0].count), (1, 2));
    assert_eq!(
        t.items()[0].expires,
        now + secs(3) + secs(7),
        "its time restarts"
    );
    t.push(now, Level::Error, "refused");
    assert_eq!(t.items().len(), 2, "another level is another message");
}

#[test]
fn at_most_four_show_and_the_oldest_leave() {
    let now = t0();
    let mut t = Toasts::new();
    for i in 0..6 {
        t.push(now, Level::Info, &format!("m{i}"));
    }
    let texts: Vec<&str> = t.items().iter().map(|x| x.text.as_str()).collect();
    assert_eq!(texts, ["m2", "m3", "m4", "m5"]);
}

#[test]
fn dismissing_one_or_all() {
    let now = t0();
    let mut t = Toasts::new();
    let a = t.push(now, Level::Info, "a");
    t.push(now, Level::Info, "b");
    assert!(t.dismiss(a) && !t.dismiss(a));
    assert_eq!(t.items().len(), 1);
    assert!(t.dismiss_all() && !t.dismiss_all());
    assert!(t.deadline().is_none());
}

#[test]
fn a_toast_under_the_pointer_is_kept_until_the_pointer_leaves() {
    let now = t0();
    let mut t = Toasts::new();
    t.set_reduced(true);
    let id = t.push(now, Level::Info, "read me");
    assert!(t.set_hover(now, Some(id)) && !t.set_hover(now, Some(id)));
    assert!(!t.tick(now + secs(4)), "held, not dropped");
    assert!(!t.tick(now + secs(60)), "held as long as the pointer stays");
    assert_eq!(
        t.deadline(),
        None,
        "and a held toast arms no timer: the loop sleeps"
    );
    t.set_hover(now + secs(60), None);
    assert_eq!(
        t.deadline(),
        Some(now + secs(60) + HOVER_GRACE),
        "released: a grace period from the moment it leaves"
    );
    assert!(t.tick(now + secs(63)));
}

#[test]
fn the_entrance_fade_runs_frames_and_lands_exactly() {
    let now = t0();
    let mut t = Toasts::new();
    t.push(now, Level::Info, "hi");
    assert_eq!(t.opacity(), 0.0);
    assert!(t.animating());
    let d = t.deadline().expect("a frame is due");
    assert!(
        d <= now + FRAME + Duration::from_millis(1),
        "a frame, not the expiry"
    );
    assert!(t.advance(now + Duration::from_millis(60)));
    let mid = t.opacity();
    assert!(mid > 0.0 && mid < 1.0, "{mid}");
    assert!(
        t.advance(now + secs(1)),
        "the landing frame is drawn even when the wake is late"
    );
    assert_eq!(t.opacity(), 1.0);
    assert!(!t.advance(now + secs(1) + FRAME), "then nothing");
    assert_eq!(t.deadline(), Some(now + secs(4)), "only the expiry is left");
}

#[test]
fn reduced_motion_shows_a_toast_at_once_with_no_frame_timer() {
    let now = t0();
    let mut t = Toasts::new();
    t.set_reduced(true);
    t.push(now, Level::Info, "hi");
    assert_eq!(t.opacity(), 1.0);
    assert!(!t.animating());
    assert_eq!(t.deadline(), Some(now + secs(4)));
}
