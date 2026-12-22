use super::*;
use std::time::Duration;

fn t0() -> Instant {
    Instant::now()
}

#[test]
fn entries_are_newest_first_and_an_immediate_repeat_only_counts() {
    let now = t0();
    let mut i = Inbox::new();
    i.push(now, Level::Info, "a");
    i.push(now, Level::Warn, "b");
    i.push(now, Level::Warn, "b");
    assert_eq!(i.len(), 2);
    assert_eq!(i.get(0).map(|e| (e.text.as_str(), e.count)), Some(("b", 2)));
    assert_eq!(i.get(1).map(|e| e.text.as_str()), Some("a"));
    assert!(i.get(2).is_none());
    let texts: Vec<&str> = i.newest_first().map(|e| e.text.as_str()).collect();
    assert_eq!(texts, ["b", "a"]);
    // A repeat of an older one is a new entry.
    i.push(now, Level::Info, "a");
    assert_eq!(i.len(), 3);
}

#[test]
fn unread_counts_marks_and_the_badge_tone_is_the_worst_unread() {
    let now = t0();
    let mut i = Inbox::new();
    i.push(now, Level::Info, "a");
    i.push(now, Level::Error, "b");
    i.push(now, Level::Warn, "c");
    assert_eq!((i.unread(), i.worst_unread()), (3, Some(Level::Error)));
    assert!(i.set_read(1, true), "position 1 is `b`, the middle one");
    assert!(!i.set_read(1, true), "already read");
    assert_eq!((i.unread(), i.worst_unread()), (2, Some(Level::Warn)));
    assert!(i.mark_all_read() && !i.mark_all_read());
    assert_eq!((i.unread(), i.worst_unread()), (0, None));
    // A repeat of the newest message is unread again.
    i.push(now, Level::Warn, "c");
    assert_eq!(i.unread(), 1);
}

#[test]
fn removing_and_clearing() {
    let now = t0();
    let mut i = Inbox::new();
    for t in ["a", "b", "c"] {
        i.push(now, Level::Info, t);
    }
    assert!(i.remove(1));
    let texts: Vec<&str> = i.newest_first().map(|e| e.text.as_str()).collect();
    assert_eq!(texts, ["c", "a"]);
    assert!(!i.remove(5));
    assert!(i.clear() && !i.clear() && i.is_empty());
}

#[test]
fn the_inbox_keeps_the_newest_two_hundred() {
    let now = t0();
    let mut i = Inbox::new();
    for n in 0..250 {
        i.push(now, Level::Info, &format!("m{n}"));
    }
    assert_eq!(i.len(), CAP);
    assert_eq!(i.get(0).map(|e| e.text.as_str()), Some("m249"));
    assert_eq!(i.get(CAP - 1).map(|e| e.text.as_str()), Some("m50"));
}

#[test]
fn the_daemons_notifications_replace_only_their_own_entries() {
    let now = t0();
    let mut i = Inbox::new();
    i.push(now, Level::Info, "mine");
    let remote = |id: &str, kind: &str, read| RemoteNotification {
        id: id.into(),
        kind: kind.into(),
        title: format!("remote {id}"),
        body: String::new(),
        worktree: None,
        url: None,
        created_at: 0,
        at: now,
        read,
    };
    i.apply_remote(
        &[remote("n1", "alert", false), remote("n2", "mystery", true)],
        1,
    );
    assert_eq!(i.len(), 3);
    assert_eq!(i.unread(), 2, "n2 arrived read");
    let n1 = i
        .newest_first()
        .find(|e| e.remote.as_deref() == Some("n1"))
        .expect("n1");
    assert_eq!(
        n1.level,
        Level::Error,
        "the daemon's `alert` is an error here"
    );
    // A second list replaces the first; the client's own entry stays.
    i.apply_remote(&[remote("n3", "warn", false)], 1);
    let texts: Vec<&str> = i.newest_first().map(|e| e.text.as_str()).collect();
    assert_eq!(texts, ["remote n3", "mine"]);
}

#[test]
fn remote_snapshots_deduplicate_ids_and_use_the_topic_unread_total() {
    let now = t0();
    let mut inbox = Inbox::new();
    inbox.push(now, Level::Info, "local");
    let n = RemoteNotification {
        id: "7".into(),
        kind: "warn".into(),
        title: "Review".into(),
        body: "ready".into(),
        worktree: Some("/repo/wt".into()),
        url: Some("https://example.com/review".into()),
        created_at: 42,
        at: now,
        read: false,
    };
    // The first list is the baseline: what was already there is not news.
    let arrived = inbox.apply_remote(&[n.clone(), n.clone()], 4);
    assert!(arrived.is_empty(), "{arrived:?}");
    assert_eq!(inbox.len(), 2, "one local and one deduplicated daemon row");
    assert_eq!(inbox.unread(), 5, "topic unread plus local unread");
    assert!(
        inbox.apply_remote(&[], 3).is_empty(),
        "same view is not new"
    );
    assert_eq!(inbox.unread(), 4);
}

#[test]
fn a_daemon_notification_is_news_once_whatever_connection_delivers_it() {
    let now = t0();
    let mut inbox = Inbox::new();
    let n = |id: &str| RemoteNotification {
        id: id.into(),
        kind: "warn".into(),
        title: format!("t{id}"),
        body: String::new(),
        worktree: None,
        url: None,
        created_at: 1,
        at: now,
        read: false,
    };
    assert!(
        inbox.apply_remote(&[n("1"), n("2")], 2).is_empty(),
        "the baseline"
    );
    assert_eq!(
        inbox.apply_remote(&[n("1"), n("2"), n("3")], 3),
        ["3"],
        "a new one"
    );
    // A reconnect delivers the same list again, any number of times.
    for _ in 0..3 {
        assert!(inbox.apply_remote(&[n("1"), n("2"), n("3")], 3).is_empty());
    }
    // A list that leaves 3 out and a later one that brings it back: not news.
    assert!(inbox.apply_remote(&[n("1")], 1).is_empty());
    assert!(
        inbox.apply_remote(&[n("1"), n("3")], 2).is_empty(),
        "seen before"
    );
    assert_eq!(inbox.apply_remote(&[n("1"), n("3"), n("4")], 3), ["4"]);
}

#[test]
fn a_daemon_row_changes_read_state_only_after_confirmation() {
    let now = t0();
    let mut inbox = Inbox::new();
    let item = RemoteNotification {
        id: "19".into(),
        kind: "info".into(),
        title: "Build".into(),
        body: String::new(),
        worktree: None,
        url: None,
        created_at: 42,
        at: now,
        read: false,
    };
    inbox.apply_remote(&[item], 1);
    assert_eq!(inbox.unread(), 1);
    assert!(inbox.confirm_remote_read("19"));
    assert_eq!(inbox.unread(), 0);
    assert!(!inbox.confirm_remote_read("19"));
}

#[test]
fn clearing_client_rows_keeps_the_daemon_snapshot() {
    let now = t0();
    let mut inbox = Inbox::new();
    inbox.push(now, Level::Info, "local");
    let item = RemoteNotification {
        id: "20".into(),
        kind: "info".into(),
        title: "daemon".into(),
        body: String::new(),
        worktree: None,
        url: None,
        created_at: 42,
        at: now,
        read: false,
    };
    inbox.apply_remote(&[item], 1);
    assert!(inbox.clear_client());
    assert_eq!(inbox.len(), 1);
    assert_eq!(
        inbox.get(0).and_then(|entry| entry.remote.as_deref()),
        Some("20")
    );
    assert_eq!(inbox.unread(), 1);
}

#[test]
fn ages_read_like_a_person_would() {
    let now = t0();
    let ago = |s: u64| age(now + Duration::from_secs(s), now);
    assert_eq!(ago(0), "just now");
    assert_eq!(ago(9), "just now");
    assert_eq!(ago(10), "10s ago");
    assert_eq!(ago(59), "59s ago");
    assert_eq!(ago(60), "1m ago");
    assert_eq!(ago(3599), "59m ago");
    assert_eq!(ago(3600), "1h ago");
    assert_eq!(ago(86_400 * 3), "3d ago");
    assert_eq!(
        age(now, now + Duration::from_secs(5)),
        "just now",
        "a clock that went backwards is not negative"
    );
}

#[test]
fn keys_move_the_selection_and_ask_for_the_actions() {
    let mut s = InboxState::open(t0());
    let (len, rows) = (20, 6);
    assert_eq!(s.key(&OKey::Down, len, rows), Act::None);
    assert_eq!(s.sel, 1);
    s.key(&OKey::Bottom, len, rows);
    assert_eq!((s.sel, s.top), (19, 14));
    s.key(&OKey::Down, len, rows);
    assert_eq!(s.sel, 19, "clamped");
    s.key(&OKey::PageUp, len, rows);
    assert_eq!(s.sel, 13);
    s.key(&OKey::Top, len, rows);
    assert_eq!((s.sel, s.top), (0, 0));
    assert_eq!(s.key(&OKey::Enter, len, rows), Act::Read(0));
    assert_eq!(s.key(&OKey::Edit(Edit::Delete), len, rows), Act::Remove(0));
    assert_eq!(
        s.key(&OKey::Edit(Edit::Insert("m".into())), len, rows),
        Act::MarkAll
    );
    assert_eq!(
        s.key(&OKey::Edit(Edit::Insert("c".into())), len, rows),
        Act::ClearAll
    );
    assert_eq!(s.key(&OKey::Close, len, rows), Act::Close);
    // An empty inbox has nothing to act on.
    assert_eq!(s.key(&OKey::Enter, 0, rows), Act::None);
    assert_eq!(s.key(&OKey::Edit(Edit::Delete), 0, rows), Act::None);
    assert_eq!(s.key(&OKey::Down, 0, rows), Act::None);
    assert_eq!(s.sel, 0);
}

#[test]
fn the_wheel_scrolls_the_window_only() {
    let mut s = InboxState::open(t0());
    s.scroll(4, 20, 6);
    assert_eq!((s.sel, s.top), (0, 4));
    s.scroll(100, 20, 6);
    assert_eq!(s.top, 14);
    s.scroll(-100, 20, 6);
    assert_eq!(s.top, 0);
}
